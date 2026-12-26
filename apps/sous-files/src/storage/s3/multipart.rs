//! Files that clients send in parts. The provider keeps the parts until they are joined to
//! the file or aborted.

use std::{collections::BTreeMap, fmt::Write, time::Duration};

use jiff::Timestamp;
use reqwest::{
    Method, Response,
    header::{CONTENT_LENGTH, CONTENT_TYPE, IF_NONE_MATCH},
};

use super::{
    super::{
        Parts, PresignedRequest, Refusal, StorageError, connection_error, element, error_code,
        parts::{part_count, part_size},
        send, send_deletion,
    },
    S3,
};
use crate::model::Multipart;

/// Joining a very large file can take minutes, in which AWS only keeps the connection open.
/// When the provider ends its work after this time, the next check finds the file.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Several times the list of [`crate::config::MAX_PARTS`] parts, which needs about 300 KB.
const MAX_ANSWER_BYTES: usize = 2 * 1024 * 1024;

impl S3<'_> {
    pub async fn start_multipart(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> Result<Multipart, StorageError> {
        let request = self
            .request(Method::POST, key, &[("uploads", "")])
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_LENGTH, 0);
        let response = send(request).await?;
        if !response.status().is_success() {
            return Err(Refusal::read(response).await.into());
        }
        let answer = read_answer(response).await?;
        // An escaped character would break the URLs of the parts.
        let id = element(&answer, "UploadId").filter(|id| !id.is_empty() && !id.contains('&'));
        Ok(Multipart {
            id: id.ok_or_else(|| unexpected("start"))?.to_owned(),
            part_size: part_size(size),
        })
    }

    pub fn presign_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> Vec<PresignedRequest> {
        let Multipart { id, part_size } = multipart;
        let signer = self.signer(signed_at);
        let encoded_path = self.encoded_path(key);
        let presign = |number: u64| {
            let bytes = (size - (number - 1) * part_size).min(*part_size);
            let query = [("partNumber", &*number.to_string()), ("uploadId", id)];
            self.presign_bytes(
                &signer,
                &encoded_path,
                &query,
                BTreeMap::new(),
                bytes,
                lifetime,
            )
        };
        (1..=part_count(multipart, size)).map(presign).collect()
    }

    pub async fn join_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
    ) -> Result<Parts, StorageError> {
        let query = [("uploadId", multipart.id.as_str())];
        let response = send(self.request(Method::GET, key, &query)).await?;
        if !response.status().is_success() {
            let refusal = Refusal::read(response).await;
            return if refusal.is_missing_multipart() {
                Ok(Parts::Gone)
            } else {
                Err(refusal.into())
            };
        }
        let list = read_answer(response).await?;
        let parts = listed_parts(&list).ok_or_else(|| unexpected("list"))?;
        if !parts.keys().copied().eq(1..=part_count(multipart, size)) {
            return Ok(Parts::Kept);
        }

        let mut request = self
            .request(Method::POST, key, &query)
            .header(CONTENT_TYPE, "application/xml");
        if self.protocol.joins_create_only {
            request = request.header(IF_NONE_MATCH, "*");
        }
        let request = request.timeout(JOIN_TIMEOUT).body(join_request(&parts));
        let answer = request.send().await;
        let response = answer.map_err(connection_error)?;
        let status = response.status();
        let refusal = if status.is_success() {
            let answer = read_answer(response).await?;
            if answer.contains("CompleteMultipartUploadResult") {
                return Ok(Parts::Gone);
            }
            // AWS sends the status before it starts, and reports a failure in the body.
            Refusal {
                status,
                code: error_code(&answer),
            }
        } else {
            Refusal::read(response).await
        };
        match refusal.code.as_deref() {
            // A part can be too small where its URL does not enforce the size.
            Some("PreconditionFailed" | "EntityTooSmall") => Ok(Parts::Kept),
            // Another check was faster.
            _ if refusal.is_missing_multipart() => Ok(Parts::Gone),
            _ => Err(refusal.into()),
        }
    }

    pub async fn abort_multipart(
        &self,
        key: &str,
        multipart: &Multipart,
    ) -> Result<(), StorageError> {
        let query = [("uploadId", multipart.id.as_str())];
        send_deletion(self.request(Method::DELETE, key, &query)).await
    }
}

/// The ETags by part number, as they are written in the XML of the provider. Returns `None`
/// when this is not the complete list.
fn listed_parts(list: &str) -> Option<BTreeMap<u64, &str>> {
    let is_complete =
        list.contains("ListPartsResult") && element(list, "IsTruncated") != Some("true");
    if !is_complete {
        return None;
    }
    let part = |xml| {
        let number = element(xml, "PartNumber")?.parse().ok()?;
        Some((number, element(xml, "ETag")?))
    };
    list.split("<Part>").skip(1).map(part).collect()
}

fn join_request(parts: &BTreeMap<u64, &str>) -> String {
    let namespace = "http://s3.amazonaws.com/doc/2006-03-01/";
    let mut xml = format!("<CompleteMultipartUpload xmlns=\"{namespace}\">");
    for (number, etag) in parts {
        let part = format_args!("<PartNumber>{number}</PartNumber><ETag>{etag}</ETag>");
        write!(xml, "<Part>{part}</Part>").expect("a string can always grow");
    }
    xml + "</CompleteMultipartUpload>"
}

/// Reads the whole answer to a request about parts.
async fn read_answer(mut response: Response) -> Result<String, StorageError> {
    let mut answer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(connection_error)? {
        answer.extend_from_slice(&chunk);
        if answer.len() > MAX_ANSWER_BYTES {
            let problem = "its answer is too long".to_owned();
            return Err(StorageError::Unavailable(problem));
        }
    }
    Ok(String::from_utf8_lossy(&answer).into_owned())
}

/// `operation` completes "to … a multipart upload".
fn unexpected(operation: &str) -> StorageError {
    let problem = format!("it gave an unexpected answer to the {operation} of a multipart upload");
    StorageError::Unavailable(problem)
}

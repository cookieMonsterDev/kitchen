//! Files that clients send in parts. The provider keeps the parts until they are joined to
//! the file or aborted.

use std::{collections::BTreeMap, fmt::Write, time::Duration};

use jiff::Timestamp;
use reqwest::{Method, Response};

use super::{
    Bucket, Parts, PresignedRequest, Refusal, StorageError, connection_error, element, error_code,
};
use crate::{config::MAX_PARTS, model::Multipart};

const MIB: u64 = 1024 * 1024;

/// Providers demand at least 5 MiB. Larger parts need fewer requests, and are still quick to
/// send again.
const MIN_PART_BYTES: u64 = 16 * MIB;

/// Joining a very large file can take minutes, in which AWS only keeps the connection open.
/// When the provider ends its work after this time, the next check finds the file.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Several times the list of [`MAX_PARTS`] parts, which needs about 300 KB.
const MAX_ANSWER_BYTES: usize = 2 * MIB as usize;

impl Bucket {
    pub async fn start_multipart(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> Result<Multipart, StorageError> {
        let headers = vec![
            ("content-type", content_type.to_owned()),
            ("content-length", "0".to_owned()),
        ];
        let answer = self.send(Method::POST, key, &[("uploads", "")], headers);
        let response = answer.await?;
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

    /// What the client must send to store each part, in the order of the parts. The same
    /// arguments always give the same URLs, like those of [`Bucket::presign_put`].
    pub fn presign_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> Vec<PresignedRequest> {
        let Multipart { id, part_size } = multipart;
        let presign = |number: u64| {
            let bytes = (size - (number - 1) * part_size).min(*part_size);
            let query = [("partNumber", &*number.to_string()), ("uploadId", id)];
            self.presign_bytes(key, &query, BTreeMap::new(), bytes, signed_at, lifetime)
        };
        (1..=part_count(multipart, size)).map(presign).collect()
    }

    /// Joins the parts to the file if all are there.
    ///
    /// Repeating it is safe: once the parts are joined or aborted, it does nothing.
    pub async fn join_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
    ) -> Result<Parts, StorageError> {
        let query = [("uploadId", multipart.id.as_str())];
        let response = self.send(Method::GET, key, &query, Vec::new()).await?;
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

        let body = join_request(&parts);
        let mut headers = vec![
            ("content-type", "application/xml".to_owned()),
            ("content-length", body.len().to_string()),
        ];
        if self.protocol.joins_create_only {
            headers.push(("if-none-match", "*".to_owned()));
        }
        let request = self.request(Method::POST, key, &query, headers);
        let answer = request.timeout(JOIN_TIMEOUT).body(body).send().await;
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
            Some("PreconditionFailed") => Ok(Parts::Kept),
            // Another check was faster.
            _ if refusal.is_missing_multipart() => Ok(Parts::Gone),
            _ => Err(refusal.into()),
        }
    }

    /// Deletes the parts, and refuses further ones. Succeeds when there is nothing to abort.
    pub async fn abort_multipart(
        &self,
        key: &str,
        multipart: &Multipart,
    ) -> Result<(), StorageError> {
        self.delete_at(key, &[("uploadId", &multipart.id)]).await
    }
}

/// R2 demands that all parts but the last have the same size.
fn part_size(file_size: u64) -> u64 {
    let smallest = file_size.div_ceil(MAX_PARTS).next_multiple_of(MIB);
    smallest.max(MIN_PART_BYTES)
}

fn part_count(multipart: &Multipart, file_size: u64) -> u64 {
    file_size.div_ceil(multipart.part_size)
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

/// `operation` is what was asked for, such as `list`.
fn unexpected(operation: &str) -> StorageError {
    let problem = format!("it gave an unexpected answer to the {operation} of a multipart upload");
    StorageError::Unavailable(problem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_SINGLE_PUT_BYTES;

    #[test]
    fn splits_a_file_into_a_limited_number_of_parts() {
        for (size, part_mib, count) in [
            (1, 16, 1),
            (16 * MIB, 16, 1),
            (16 * MIB + 1, 16, 2),
            (16_000 * MIB, 16, 1000),
            (16_000 * MIB + 1, 17, 942),
            (1000 * MAX_SINGLE_PUT_BYTES, 5 * 1024, 1000),
        ] {
            let multipart = Multipart {
                id: String::new(),
                part_size: part_size(size),
            };
            assert_eq!(multipart.part_size, part_mib * MIB, "{size}");
            assert_eq!(part_count(&multipart, size), count, "{size}");
        }
    }
}

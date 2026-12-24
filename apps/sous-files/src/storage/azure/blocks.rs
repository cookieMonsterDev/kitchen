//! Files that clients send in parts. Azure calls the parts blocks, and keeps them with the name
//! of the blob until a list of them makes the file.

use std::time::Duration;

use base64::{Engine, prelude::BASE64_STANDARD};
use jiff::Timestamp;
use reqwest::{Method, StatusCode};
use tracing::debug;

use super::{
    super::{
        Parts, PresignedRequest, Refusal, StorageError, connection_error,
        parts::{part_count, part_size},
    },
    Azure, Permission,
};
use crate::model::{Multipart, new_id};

/// Azure itself gives up after this time.
const JOIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Azure has no request for this, so the ID is only for sous-files. It has a random name for the
/// blocks, so that those of an earlier upload with this key are never joined, and the content
/// type, which Azure wants to know only with the list.
pub fn start_multipart(content_type: &str, size: u64) -> Multipart {
    Multipart {
        id: format!("{}:{content_type}", new_id("mp")),
        part_size: part_size(size),
    }
}

/// The IDs of the blocks in the order of the parts, and the content type.
fn blocks_and_type(multipart: &Multipart, size: u64) -> (Vec<String>, &str) {
    let (name, content_type) = multipart.id.split_once(':').unwrap_or_default();
    // All block IDs of a blob must have the same length.
    let block = |number| BASE64_STANDARD.encode(format!("{name}-{number:05}"));
    let blocks = (1..=part_count(multipart, size)).map(block);
    (blocks.collect(), content_type)
}

impl Azure<'_> {
    pub fn presign_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> Vec<PresignedRequest> {
        let presign = |block: &String| {
            let query = [("comp", "block"), ("blockid", block)];
            PresignedRequest {
                method: "PUT",
                url: self.presign_create(key, &query, signed_at + lifetime),
                headers: Default::default(),
            }
        };
        let (blocks, _) = blocks_and_type(multipart, size);
        blocks.iter().map(presign).collect()
    }

    /// Does not list the blocks first. A client can store so many of its own that the list has
    /// megabytes.
    pub async fn join_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
    ) -> Result<Parts, StorageError> {
        let (blocks, content_type) = blocks_and_type(multipart, size);
        let request = self
            .request(
                Method::PUT,
                Permission::Write,
                key,
                &[("comp", "blocklist")],
            )
            .header("x-ms-blob-content-type", content_type)
            .header("if-none-match", "*")
            .timeout(JOIN_TIMEOUT)
            .body(join_request(&blocks));
        let response = request.send().await.map_err(connection_error)?;
        if response.status().is_success() {
            return Ok(Parts::Gone);
        }
        let refusal = Refusal::read(response).await;
        let code = refusal.code.as_deref();
        let status = refusal.status.as_u16();
        debug!(
            multipart_id = multipart.id,
            status, code, "blocks not joined"
        );
        // Azure has many codes for missing blocks, and for a key at which something else is or
        // was, such as a file of another kind. The check then looks at the key itself, which
        // also fails if the container is the problem.
        match refusal.status {
            StatusCode::BAD_REQUEST | StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => {
                Ok(Parts::Kept)
            }
            _ => Err(refusal.into()),
        }
    }
}

fn join_request(blocks: &[String]) -> String {
    let blocks: String = blocks
        .iter()
        .map(|block| format!("<Uncommitted>{block}</Uncommitted>"))
        .collect();
    format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>{blocks}</BlockList>")
}

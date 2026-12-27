use kitchen_config::Secret;
use reqwest::{StatusCode, header::HeaderMap};

use super::*;
use crate::{
    config::Provider,
    model::Multipart,
    storage::{
        Adapter, Bucket, Parts,
        testing::{Requests, scripted_bucket},
        tests::{
            HOUR,
            live::{azurite, new_key, presign, put, read, store},
        },
    },
};

fn azure(bucket: &Bucket) -> Azure<'_> {
    match bucket.adapter() {
        Adapter::Azure(azure) => azure,
        Adapter::S3(_) => panic!("not at Azure"),
    }
}

/// Like [`scripted_bucket`], with an account key that is one.
async fn scripted_azure(status: u16, answer: &'static str) -> (Bucket, Requests) {
    let script = move |_: &str| (status, answer);
    let (mut bucket, requests) = scripted_bucket(Provider::Azure, script).await;
    bucket.config.secret_access_key = Secret::new("a2V5");
    (bucket, requests)
}

/// Computed with OpenSSL from the documented layout of the signed text. Azurite accepts
/// signatures made that way. Microsoft publishes no example with its key.
#[test]
fn matches_signatures_computed_with_another_program() {
    let azurite = azurite();
    let signer = Signer {
        account: &azurite.config.access_key_id,
        account_key: azurite.config.secret_access_key.expose(),
    };
    let grant = Grant {
        permission: Permission::Create,
        blob: "files/a b/é.txt",
        version_id: None,
        expires_at: "2026-01-02T04:04:05.9Z".parse().unwrap(),
        overrides: ResponseOverrides::default(),
    };
    assert_eq!(
        signer.sign(&grant),
        "sv=2026-04-06&se=2026-01-02T04%3A04%3A05Z&sr=b&sp=c\
         &sig=MYuZqhunXQpqaRhij6%2BFWDXpYGjamhqWQaolmVY3KPQ%3D"
    );
    let grant = Grant {
        permission: Permission::Read,
        version_id: Some("2026-01-01T00:00:00.1234567Z"),
        ..grant
    };
    assert_eq!(
        signer.sign(&grant),
        "sv=2026-04-06&se=2026-01-02T04%3A04%3A05Z&sr=bv&sp=r\
         &sig=jIaNDv0sZFsEYKFdRdW%2BFB0vCgyYK%2BQJ8%2B%2B0WbryzaU%3D"
    );
}

#[test]
fn presigns_a_put_that_cannot_replace_a_file() {
    let mut bucket = azurite();
    bucket.config.public_endpoint = "https://public.example".parse().unwrap();
    let conditions = PutConditions {
        content_type: "text/plain",
        size: 5,
        checksum_sha256: Some("abc="),
    };
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    let presign = || bucket.presign_put("a/b c", conditions, signed_at, HOUR);
    let request = presign();
    assert_eq!(request, presign());
    assert_eq!(request.method, "PUT");
    let headers = [
        ("content-type", "text/plain"),
        ("x-ms-blob-type", "BlockBlob"),
    ];
    assert_eq!(
        request.headers,
        headers.map(|(name, value)| (name, value.to_owned())).into()
    );
    let start = "https://public.example/files/a/b%20c\
                 ?sv=2026-04-06&se=2026-01-02T04%3A04%3A05Z&sr=b&sp=c&sig=";
    assert!(request.url.starts_with(start), "{}", request.url);
}

/// The signatures were computed with another program from the documented layout.
#[test]
fn presigns_a_download_with_the_headers_of_its_answer() {
    let mut bucket = azurite();
    bucket.config.public_endpoint = "https://public.example".parse().unwrap();
    let lifetime = Duration::from_secs(300);
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    let overrides = ResponseOverrides {
        cache_control: Some("private, max-age=60"),
        content_disposition: Some(
            "attachment; filename=\"_ 1.txt\"; filename*=UTF-8''%C3%A9%201.txt",
        ),
        content_type: Some("text/plain; charset=utf-8"),
    };
    let url = bucket.presign_get("a b/é.txt", None, overrides, signed_at, lifetime);
    assert_eq!(
        url,
        "https://public.example/files/a%20b/%C3%A9.txt\
         ?sv=2026-04-06&se=2026-01-02T03%3A09%3A05Z&sr=b&sp=r\
         &rscc=private%2C%20max-age%3D60\
         &rscd=attachment%3B%20filename%3D%22_%201.txt%22%3B%20\
         filename%2A%3DUTF-8%27%27%25C3%25A9%25201.txt\
         &rsct=text%2Fplain%3B%20charset%3Dutf-8\
         &sig=0LZ7tiDQubTA89V%2BUwFvQSMkwtvfOuYQX1J4Nxwf4HI%3D"
    );

    let version = FileVersion {
        etag: "\"1\"".to_owned(),
        version_id: Some("2026-01-01T00:00:00.1234567Z".to_owned()),
    };
    let overrides = ResponseOverrides {
        content_disposition: Some("attachment"),
        ..ResponseOverrides::default()
    };
    let url = bucket.presign_get("a b/é.txt", Some(&version), overrides, signed_at, lifetime);
    assert_eq!(
        url,
        "https://public.example/files/a%20b/%C3%A9.txt\
         ?versionid=2026-01-01T00%3A00%3A00.1234567Z\
         &sv=2026-04-06&se=2026-01-02T03%3A09%3A05Z&sr=bv&sp=r&rscd=attachment\
         &sig=39bPurY2I3xnEnTUbowz%2FN4fu9fXkS91BK7sjP3FzK0%3D"
    );
}

#[test]
fn presigns_each_part_as_a_block() {
    let bucket = azurite();
    let multipart = Multipart {
        id: "mp_1:text/plain".to_owned(),
        part_size: 5,
    };
    let conditions = PutConditions {
        content_type: "text/plain",
        size: 10,
        checksum_sha256: None,
    };
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    let whole_file = bucket.presign_put("a/b c", conditions, signed_at, HOUR);
    let parts = bucket.presign_parts("a/b c", &multipart, 10, signed_at, HOUR);
    // In base64, `mp_1-00001` and `mp_1-00002`.
    let blocks = ["bXBfMS0wMDAwMQ%3D%3D", "bXBfMS0wMDAwMg%3D%3D"];
    let urls = blocks.map(|block| {
        let query = format!("?comp=block&blockid={block}&");
        whole_file.url.replace('?', &query)
    });
    let parts: Vec<_> = parts.into_iter().map(|part| part.url).collect();
    assert_eq!(parts, urls);
}

#[tokio::test]
async fn reads_the_version_by_its_id_if_it_has_one() {
    let (bucket, requests) = scripted_azure(200, "hello").await;
    let mut version = crate::testing::file().version;
    drop(bucket.read("a", &version, None).await.ok().unwrap());
    version.version_id = Some("2026-01-01T00:00:00.1234567Z".to_owned());
    drop(bucket.read("a", &version, None).await.ok().unwrap());

    let [by_etag, by_id] = requests.take().try_into().ok().unwrap();
    assert_eq!(by_etag.headers["if-match"], *version.etag);
    assert!(by_etag.query.contains("&sr=b&"), "{}", by_etag.query);
    assert!(!by_id.headers.contains_key("if-match"));
    let start = "versionid=2026-01-01T00%3A00%3A00.1234567Z&sv=";
    assert!(by_id.query.starts_with(start), "{}", by_id.query);
    assert!(by_id.query.contains("&sr=bv&"), "{}", by_id.query);
}

#[test]
fn believes_no_file_that_changes_by_itself_or_cannot_be_read() {
    for (name, value, is_readable) in [
        ("x-ms-copy-status", "pending", false),
        ("x-ms-copy-status", "success", true),
        ("x-ms-copy-status", "aborted", true),
        ("x-ms-expiry-time", "Thu, 01 Jan 2026 00:00:30 GMT", false),
        ("x-ms-access-tier", "Archive", false),
        ("x-ms-access-tier", "Cool", true),
        ("x-ms-incremental-copy", "true", false),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("etag", "\"1\"".parse().unwrap());
        headers.insert("content-length", "0".parse().unwrap());
        headers.insert(name, value.parse().unwrap());
        match stored_blob(&headers) {
            Ok(file) => assert!(is_readable && file.size == 0, "{value}"),
            Err(error) => assert!(!is_readable && matches!(error, StorageError::Unreadable)),
        }
    }
}

/// Of a file of 10 bytes.
fn multipart() -> Multipart {
    Multipart {
        id: "mp:video/mp4; note=\"a:b\"".to_owned(),
        part_size: 5,
    }
}

#[tokio::test]
async fn joins_its_own_blocks_in_order() {
    let (bucket, requests) = scripted_azure(201, "").await;
    let parts = bucket.join_parts("a", &multipart(), 10).await.unwrap();
    assert_eq!(parts, Parts::Gone);

    let request = requests.take().pop().unwrap();
    assert_eq!(request.operation, "PUT comp");
    assert_eq!(
        request.body,
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>\
         <Uncommitted>bXAtMDAwMDE=</Uncommitted><Uncommitted>bXAtMDAwMDI=</Uncommitted>\
         </BlockList>"
    );
    let content_type = &request.headers["x-ms-blob-content-type"];
    assert_eq!(content_type, "video/mp4; note=\"a:b\"");
    assert_eq!(request.headers["if-none-match"], "*");
}

#[tokio::test]
async fn understands_why_blocks_were_not_joined() {
    for (status, code, expected) in [
        (400, "InvalidBlockList", Some(Parts::Kept)),
        (409, "BlobAlreadyExists", Some(Parts::Kept)),
        (412, "ConditionNotMet", Some(Parts::Kept)),
        // A client can store such a file through the URL of a part. With versioning, a deleted
        // one is enough.
        (409, "InvalidBlobType", Some(Parts::Kept)),
        (404, "ContainerNotFound", None),
        (403, "AuthenticationFailed", None),
        (500, "InternalError", None),
    ] {
        let answer = &*format!("<Error><Code>{code}</Code></Error>").leak();
        let (bucket, _) = scripted_azure(status, answer).await;
        let result = bucket.join_parts("a", &multipart(), 10).await;
        assert_eq!(result.ok(), expected, "{code}");
    }
}

#[tokio::test]
async fn lists_blobs_page_by_page() {
    const PAGE: &str = "<?xml version=\"1.0\"?><EnumerationResults><Prefix>a/</Prefix><Blobs>\
        <Blob><Name>a/&lt;1&gt;</Name><Properties><Etag>1</Etag></Properties></Blob>\
        <Blob><Name Encoded=\"true\">a/%EF%BF%BE%20b</Name></Blob></Blobs>\
        <NextMarker>2!92&amp;</NextMarker></EnumerationResults>";
    let (bucket, requests) = scripted_azure(200, PAGE).await;
    let page = bucket.list("a/", None, 2).await.unwrap();
    assert_eq!(page.keys, ["a/<1>", "a/\u{FFFE} b"]);
    assert_eq!(page.next.as_deref(), Some("2!92&"));
    bucket.list("a/", Some("1"), 2).await.unwrap();
    let [first, second] = requests.take().try_into().ok().unwrap();
    let start = "restype=container&comp=list&prefix=a%2F&maxresults=2&";
    assert!(first.query.starts_with(&format!("{start}sv=")));
    assert!(first.query.contains("&sr=c&sp=l&sig="), "{}", first.query);
    assert!(second.query.starts_with(&format!("{start}marker=1&sv=")));
}

#[tokio::test]
async fn never_takes_an_unclear_answer_for_an_empty_list() {
    for (status, answer, is_clear) in [
        (
            200,
            "<EnumerationResults><Blobs /><NextMarker /></EnumerationResults>",
            true,
        ),
        (
            200,
            "<EnumerationResults><NextMarker></NextMarker></EnumerationResults>",
            true,
        ),
        (
            200,
            "<EnumerationResults><Blobs /></EnumerationResults>",
            false,
        ),
        (200, "<EnumerationResults><NextMarker/>", false),
        (200, "", false),
        (404, "<Error><Code>ContainerNotFound</Code></Error>", false),
    ] {
        let (bucket, _) = scripted_azure(status, answer).await;
        let listed = bucket.list("a/", None, 1000).await;
        assert_eq!(
            listed.is_ok_and(|page| page.next.is_none()),
            is_clear,
            "{answer}"
        );
    }
}

/// Tests against Azurite, in addition to those that all providers share.
mod live {
    use super::*;

    const PART_BYTES: usize = 1024 * 1024;

    async fn start_multipart(bucket: &Bucket, key: &str) -> Multipart {
        let content_type = "text/plain; charset=utf-8";
        let started = bucket.start_multipart(key, content_type, 1).await.unwrap();
        Multipart {
            part_size: PART_BYTES as u64,
            ..started
        }
    }

    /// Sends the parts with these numbers, counted from 0.
    ///
    /// Azurite checks the signature of the presigned URL, but does not know yet that `c` is
    /// enough for a block since version 2026-04-06. So the file goes to the same URL with a
    /// signature for `w`. Once Azurite accepts the presigned URL, this can go.
    async fn send_parts(
        bucket: &Bucket,
        key: &str,
        multipart: &Multipart,
        body: &[u8],
        numbers: &[usize],
    ) {
        let signed_at = Timestamp::now();
        let parts = bucket.presign_parts(key, multipart, body.len() as u64, signed_at, HOUR);
        for &number in numbers {
            let part = &parts[number];
            assert!(part.headers.is_empty());
            let part_body = body.chunks(PART_BYTES).nth(number).unwrap().to_vec();
            let http = reqwest::Client::new();
            let refused = http.put(&part.url).body(part_body.clone()).send().await;
            let code = refused.unwrap().headers()["x-ms-error-code"].clone();
            assert_eq!(code, "AuthorizationPermissionMismatch");

            let (_, query) = part.url.split_once('?').unwrap();
            let (query, _) = query.split_once("&sv=").unwrap();
            let request = azure(bucket).request(Method::PUT, Permission::Write, key, &[]);
            let mut request = request.build().unwrap();
            let url = request.url_mut();
            let signature = url.query().unwrap().to_owned();
            url.set_query(Some(&format!("{query}&{signature}")));
            *request.body_mut() = Some(part_body.into());
            let status = http.execute(request).await.unwrap().status();
            assert_eq!(status, StatusCode::CREATED);
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn joins_blocks_sent_in_any_order() {
        let body: Vec<u8> = (0..=2 * PART_BYTES)
            .map(|byte| (byte % 251) as u8)
            .collect();
        let size = body.len() as u64;
        let bucket = azurite();
        let key = new_key("é cat.txt");
        // Its blocks stay behind, as Azure cannot delete them.
        let expired = start_multipart(&bucket, &key).await;
        send_parts(&bucket, &key, &expired, &vec![0; body.len()], &[0, 1]).await;
        bucket.abort_multipart(&key, &expired).await.unwrap();

        let multipart = start_multipart(&bucket, &key).await;
        for indexes in [[2, 1], [0, 1]] {
            let parts = bucket.join_parts(&key, &multipart, size).await.unwrap();
            assert_eq!(parts, Parts::Kept);
            send_parts(&bucket, &key, &multipart, &body, &indexes).await;
        }
        assert_eq!(bucket.stat(&key).await.unwrap(), None);
        assert!(!bucket.is_taken(&key).await.unwrap());

        let parts = bucket.join_parts(&key, &multipart, size).await.unwrap();
        assert_eq!(parts, Parts::Gone);
        let file = bucket.stat(&key).await.unwrap().unwrap();
        assert_eq!(file.size, size);
        let content_type = file.content_type.as_deref();
        assert_eq!(content_type, Some("text/plain; charset=utf-8"));
        assert!(read(&bucket, &key, &file.version, None).await.unwrap() == body);

        bucket.join_parts(&key, &multipart, size).await.unwrap();
        assert_eq!(bucket.stat(&key).await.unwrap(), Some(file));
        bucket.delete(&key).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn does_not_replace_a_file_that_arrived_before_the_blocks_were_joined() {
        let bucket = azurite();
        let key = new_key("a.txt");
        let multipart = start_multipart(&bucket, &key).await;
        // This order, because a `PUT` of the whole file deletes the blocks.
        let other = store(&bucket, &key, b"other").await;
        send_parts(&bucket, &key, &multipart, b"parts", &[0]).await;
        let parts = bucket.join_parts(&key, &multipart, 5).await.unwrap();
        assert_eq!(parts, Parts::Kept);
        assert_eq!(bucket.stat(&key).await.unwrap(), Some(other));
        bucket.delete(&key).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn deletes_a_file_with_snapshots() {
        let bucket = azurite();
        let key = new_key("a.txt");
        store(&bucket, &key, b"hello").await;
        let mut snapshot = presign(&bucket, &key, b"");
        snapshot.url += "&comp=snapshot";
        snapshot.headers.clear();
        assert_eq!(put(&snapshot, b"").await, StatusCode::CREATED);
        bucket.delete(&key).await.unwrap();
        assert_eq!(bucket.stat(&key).await.unwrap(), None);
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn refuses_a_presigned_url_for_anything_else() {
        let bucket = azurite();
        let key = new_key("a.txt");
        let request = presign(&bucket, &key, b"hello");
        let mut other_key = request.clone();
        other_key.url = request.url.replace("a.txt", "b.txt");
        assert_eq!(put(&other_key, b"hello").await, StatusCode::FORBIDDEN);
        store(&bucket, &key, b"hello").await;
        let http = reqwest::Client::new();
        for method in [Method::GET, Method::DELETE] {
            let answer = http.request(method, &request.url).send().await.unwrap();
            assert_eq!(answer.status(), StatusCode::FORBIDDEN);
        }
        bucket.delete(&key).await.unwrap();
    }
}

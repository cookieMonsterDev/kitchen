use std::collections::BTreeMap;

use super::*;
use crate::{
    model::Multipart,
    storage::{
        Adapter, Bucket, Parts,
        testing::{ReceivedRequest, scripted_bucket},
        tests::{HOUR, bucket},
    },
};

fn conditions(body: &[u8], checksum: &'static str) -> PutConditions<'static> {
    PutConditions {
        content_type: "text/plain",
        size: body.len() as u64,
        checksum_sha256: Some(checksum),
    }
}

#[test]
fn presigns_what_each_provider_enforces() {
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    let create_only = ("if-none-match", "*");
    let checksum = ("x-amz-checksum-sha256", "abc=");
    for (provider, expected_headers) in [
        (Provider::Aws, &[create_only, checksum][..]),
        (Provider::R2, &[create_only, checksum]),
        (Provider::Seaweedfs, &[create_only, checksum]),
        (Provider::Ceph, &[create_only, checksum]),
        (Provider::Spaces, &[checksum]),
        (Provider::Wasabi, &[checksum]),
        (Provider::Garage, &[checksum]),
        (Provider::B2, &[]),
        (
            Provider::Gcs,
            &[
                ("x-goog-if-generation-match", "0"),
                ("x-goog-content-length-range", "5,5"),
            ],
        ),
    ] {
        let mut bucket = bucket(provider, "https://internal.example");
        bucket.config.public_endpoint = "https://public.example".parse().unwrap();
        let presign = || bucket.presign_put("a/b c", conditions(b"hello", "abc="), signed_at, HOUR);
        let request = presign();

        let mut expected: BTreeMap<_, _> = expected_headers
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect();
        expected.insert("content-type", "text/plain".to_owned());
        assert_eq!(request.headers, expected, "{provider:?}");
        assert!(
            request
                .url
                .starts_with("https://public.example/files/a/b%20c?X-"),
            "{}",
            request.url
        );
        let signs_length = request.url.contains("content-length%3B");
        assert_eq!(signs_length, provider != Provider::Gcs, "{provider:?}");
        assert_eq!(request, presign());
    }
}

/// The signatures were computed with another program. The published examples have no such
/// parameters.
#[test]
fn presigns_a_download_with_the_headers_of_its_answer() {
    let version = |id: &str| FileVersion {
        etag: "\"1\"".to_owned(),
        version_id: Some(id.to_owned()),
    };
    let disposition = "attachment; filename=\"_ 1.txt\"; filename*=UTF-8''%C3%A9%201.txt";
    let overrides = ResponseOverrides {
        cache_control: Some("private, max-age=60"),
        content_disposition: Some(disposition),
        content_type: Some("text/plain; charset=utf-8"),
    };
    let without_cache_control = ResponseOverrides {
        cache_control: None,
        ..overrides
    };
    for (provider, version, overrides, expected_query) in [
        (
            Provider::Aws,
            version("v/1+="),
            overrides,
            "X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=test-access%2F20260102%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20260102T030405Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host\
             &response-cache-control=private%2C%20max-age%3D60\
             &response-content-disposition=attachment%3B%20filename%3D%22_%201.txt%22%3B%20\
             filename%2A%3DUTF-8%27%27%25C3%25A9%25201.txt\
             &response-content-type=text%2Fplain%3B%20charset%3Dutf-8\
             &versionId=v%2F1%2B%3D\
             &X-Amz-Signature=\
             fef9cf954021439720c7e4682365bb83d822dc6d5a1832c7d482ad790f8f5a96",
        ),
        (
            Provider::Gcs,
            version("17"),
            without_cache_control,
            "X-Goog-Algorithm=GOOG4-HMAC-SHA256\
             &X-Goog-Credential=test-access%2F20260102%2Fus-east-1%2Fstorage%2Fgoog4_request\
             &X-Goog-Date=20260102T030405Z&X-Goog-Expires=300&X-Goog-SignedHeaders=host\
             &generation=17\
             &response-content-disposition=attachment%3B%20filename%3D%22_%201.txt%22%3B%20\
             filename%2A%3DUTF-8%27%27%25C3%25A9%25201.txt\
             &response-content-type=text%2Fplain%3B%20charset%3Dutf-8\
             &X-Goog-Signature=\
             a2fd2adc165c5001d1b9ea7f8ee78115ec2b478109f4029d4877c1962d43838b",
        ),
    ] {
        let mut bucket = bucket(provider, "https://internal.example");
        bucket.config.public_endpoint = "https://public.example".parse().unwrap();
        let url = bucket.presign_get(
            "a b/é+%/?#'.txt",
            Some(&version),
            overrides,
            "2026-01-02T03:04:05Z".parse().unwrap(),
            Duration::from_secs(300),
        );
        let path = "/files/a%20b/%C3%A9%2B%25/%3F%23%27.txt";
        let expected = format!("https://public.example{path}?{expected_query}");
        assert_eq!(url, expected, "{provider:?}");
    }
}

#[test]
fn names_a_version_in_a_download_only_by_its_id() {
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    let presign = |provider, id: Option<&str>| {
        let version = FileVersion {
            etag: "\"1\"".to_owned(),
            version_id: id.map(str::to_owned),
        };
        let bucket = bucket(provider, "https://public.example");
        let overrides = ResponseOverrides::default();
        bucket.presign_get("a", Some(&version), overrides, signed_at, HOUR)
    };
    // The browser of a user cannot send the condition for an ETag.
    for url in [
        presign(Provider::Aws, None),
        presign(Provider::Garage, Some("7")),
    ] {
        assert!(url.contains("X-Amz-SignedHeaders=host&X-Amz-Signature="));
    }
}

#[test]
fn presigns_each_part_with_its_size() {
    const PART: u64 = 16 * 1024 * 1024;
    let multipart = Multipart {
        id: "id+/=".to_owned(),
        part_size: PART,
    };
    let signed_at = "2026-01-02T03:04:05Z".parse().unwrap();
    for provider in [Provider::Aws, Provider::Gcs] {
        let bucket = bucket(provider, "https://public.example");
        let presign = |size| bucket.presign_parts("a/b c", &multipart, size, signed_at, HOUR);
        let parts = presign(2 * PART + 1);
        assert_eq!(parts, presign(2 * PART + 1));
        assert_eq!(parts.len(), 3);
        for (number, (part, size)) in (1..).zip(parts.iter().zip([PART, PART, 1])) {
            assert_eq!(part.method, "PUT");
            let url = &part.url;
            assert!(
                url.starts_with("https://public.example/files/a/b%20c?X-"),
                "{url}"
            );
            let query = format!("&partNumber={number}&uploadId=id%2B%2F%3D&");
            assert!(url.contains(&query), "{url}");
            let mut headers = BTreeMap::new();
            if provider == Provider::Gcs {
                headers.insert("x-goog-content-length-range", format!("{size},{size}"));
            }
            assert_eq!(part.headers, headers);
            let signs_length = url.contains("SignedHeaders=content-length%3Bhost");
            assert_eq!(signs_length, provider != Provider::Gcs, "{url}");
        }
        // The signature covers the size.
        assert_ne!(parts[2], presign(2 * PART + 2)[2]);
    }
}

/// Of a file of 10 bytes in parts of 5.
const PARTS: &str = "<?xml version=\"1.0\"?><ListPartsResult><IsTruncated>false</IsTruncated>\
    <Part><ETag>&#34;b&#34;</ETag><PartNumber>2</PartNumber></Part>\
    <Part><PartNumber>1</PartNumber><ETag>&quot;a&quot;</ETag></Part></ListPartsResult>";

fn multipart() -> Multipart {
    Multipart {
        id: "id".to_owned(),
        part_size: 5,
    }
}

/// Joins a file of 10 bytes at a provider that gives these answers.
async fn join(
    list: (u16, &'static str),
    joined: (u16, &'static str),
) -> (Result<Parts, StorageError>, Vec<String>) {
    let script = move |operation: &str| match operation {
        "GET uploadId" => list,
        "POST uploadId" => joined,
        other => panic!("{other}"),
    };
    let (bucket, requests) = scripted_bucket(Provider::Aws, script).await;
    let result = bucket.join_parts("a", &multipart(), 10).await;
    (result, requests.take_operations())
}

#[tokio::test]
async fn joins_all_parts_in_order() {
    const JOINED: &str = "  <CompleteMultipartUploadResult></CompleteMultipartUploadResult>";
    for (provider, condition) in [(Provider::Aws, Some("*")), (Provider::B2, None)] {
        let script = |operation: &str| match operation {
            "GET uploadId" => (200, PARTS),
            _ => (200, JOINED),
        };
        let (bucket, requests) = scripted_bucket(provider, script).await;
        let parts = bucket.join_parts("a", &multipart(), 10).await.unwrap();
        assert_eq!(parts, Parts::Gone);

        let request = requests.take().pop().unwrap();
        assert_eq!(request.operation, "POST uploadId");
        assert_eq!(
            request.body,
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Part><PartNumber>1</PartNumber><ETag>&quot;a&quot;</ETag></Part>\
             <Part><PartNumber>2</PartNumber><ETag>&#34;b&#34;</ETag></Part>\
             </CompleteMultipartUpload>"
        );
        let sent = request.headers.get("if-none-match");
        assert_eq!(sent.map(|value| value.to_str().unwrap()), condition);
    }
}

#[tokio::test]
async fn joins_nothing_while_parts_are_missing() {
    for list in [
        "<ListPartsResult></ListPartsResult>",
        "<ListPartsResult><Part><PartNumber>2</PartNumber><ETag>b</ETag></Part></ListPartsResult>",
    ] {
        let (parts, operations) = join((200, list), (500, "")).await;
        assert_eq!(parts.unwrap(), Parts::Kept);
        assert_eq!(operations, ["GET uploadId"]);
    }
}

#[tokio::test]
async fn never_takes_an_unclear_answer_for_missing_parts() {
    for (status, list) in [
        (200, ""),
        (200, "<html></html>"),
        (
            200,
            "<ListPartsResult><Part><ETag>b</ETag></Part></ListPartsResult>",
        ),
        (
            200,
            "<ListPartsResult><IsTruncated>true</IsTruncated></ListPartsResult>",
        ),
        (403, "<Error><Code>AccessDenied</Code></Error>"),
        (404, "<Error><Code>NoSuchBucket</Code></Error>"),
        (404, ""),
    ] {
        let (result, operations) = join((status, list), (500, "")).await;
        assert!(result.is_err(), "{status} {list}");
        assert_eq!(operations, ["GET uploadId"]);
    }
}

#[tokio::test]
async fn understands_why_parts_were_not_joined() {
    const NOT_THERE: &str = "<Error><Code>NoSuchUpload</Code></Error>";
    const TAKEN: &str = "<Error><Code>PreconditionFailed</Code></Error>";
    let (parts, operations) = join((404, NOT_THERE), (500, "")).await;
    assert_eq!(parts.unwrap(), Parts::Gone);
    assert_eq!(operations, ["GET uploadId"]);

    for (status, answer, expected) in [
        (412, TAKEN, Some(Parts::Kept)),
        (200, TAKEN, Some(Parts::Kept)),
        (404, NOT_THERE, Some(Parts::Gone)),
        (
            400,
            "<Error><Code>EntityTooSmall</Code></Error>",
            Some(Parts::Kept),
        ),
        (200, "<Error><Code>InternalError</Code></Error>", None),
        (200, "", None),
        (
            409,
            "<Error><Code>ConditionalRequestConflict</Code></Error>",
            None,
        ),
        (400, "<Error><Code>InvalidPart</Code></Error>", None),
    ] {
        let (result, _) = join((200, PARTS), (status, answer)).await;
        assert_eq!(result.ok(), expected, "{status} {answer}");
    }
}

#[tokio::test]
async fn starts_a_multipart_upload_only_with_a_usable_id() {
    for (answer, id) in [
        ("<UploadId>2~a_b.c-d</UploadId>", Some("2~a_b.c-d")),
        ("<UploadId></UploadId>", None),
        ("<UploadId>a&amp;b</UploadId>", None),
        ("<html></html>", None),
    ] {
        let (bucket, _) = scripted_bucket(Provider::Aws, move |_| (200, answer)).await;
        let result = bucket.start_multipart("a", "video/mp4", 1).await;
        assert_eq!(result.ok().map(|multipart| multipart.id).as_deref(), id);
    }
}

#[tokio::test]
async fn lists_keys_page_by_page() {
    const FIRST: &str = "<?xml version=\"1.0\"?><ListBucketResult><Name>files</Name>\
        <IsTruncated>true</IsTruncated><NextContinuationToken>1/a+b&amp;c=</NextContinuationToken>\
        <Contents><Key>a &amp; b/1</Key><Size>1</Size></Contents>\
        <Contents><ETag>&quot;1&quot;</ETag><Key>a &amp; b/2</Key></Contents></ListBucketResult>";
    const LAST: &str = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
    let (bucket, requests) = scripted_bucket(Provider::Aws, |_| (200, FIRST)).await;
    let page = bucket.list("a & b/", None, 2).await.unwrap();
    assert_eq!(page.keys, ["a & b/1", "a & b/2"]);
    let next = page.next.as_deref();
    assert_eq!(next, Some("1/a+b&c="));
    let query = requests.take().pop().unwrap().query;
    assert!(query.contains("&list-type=2&max-keys=2&prefix=a%20%26%20b%2F"));
    // It would never end.
    assert!(bucket.list("a & b/", next, 2).await.is_err());

    let (bucket, requests) = scripted_bucket(Provider::Aws, |_| (200, LAST)).await;
    let page = bucket.list("a & b/", next, 2).await.unwrap();
    assert_eq!((page.keys.len(), page.next), (0, None));
    let query = requests.take().pop().unwrap().query;
    assert!(query.contains("&continuation-token=1%2Fa%2Bb%26c%3D&list-type=2&"));
}

#[tokio::test]
async fn leaves_out_keys_that_no_request_can_name() {
    const PAGE: &str = "<ListBucketResult><IsTruncated>false</IsTruncated>\
        <Contents><Key>a/../b</Key></Contents><Contents><Key>a/1</Key></Contents>\
        </ListBucketResult>";
    let (bucket, _) = scripted_bucket(Provider::Aws, |_| (200, PAGE)).await;
    let page = bucket.list("a/", None, 2).await.unwrap();
    assert_eq!(page.keys, ["a/1"]);
    assert_eq!(page.unusable, 1);
}

#[tokio::test]
async fn never_takes_an_unclear_answer_for_an_empty_list() {
    for (status, answer) in [
        (200, ""),
        (200, "<html></html>"),
        (200, "<ListBucketResult></ListBucketResult>"),
        (200, "<ListBucketResult><IsTruncated>false</IsTruncated>"),
        (
            200,
            "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
        ),
        (
            200,
            "<ListBucketResult><IsTruncated>false</IsTruncated><Contents></Contents>\
             </ListBucketResult>",
        ),
        (
            200,
            "<ListBucketResult><IsTruncated>false</IsTruncated>\
             <Contents><Key>b</Key></Contents></ListBucketResult>",
        ),
        (404, "<Error><Code>NoSuchBucket</Code></Error>"),
        (403, "<Error><Code>AccessDenied</Code></Error>"),
    ] {
        let (bucket, _) = scripted_bucket(Provider::Aws, move |_| (status, answer)).await;
        let listed = bucket.list("a/", None, 1000).await;
        assert!(listed.is_err(), "{answer}");
    }
}

/// Google documents that it accepts a presigned `POST` only for resumable uploads.
#[tokio::test]
async fn presigns_no_post_for_google() {
    for provider in [Provider::Gcs, Provider::Aws] {
        let script = |_: &str| (200, "<UploadId>id</UploadId>");
        let (bucket, requests) = scripted_bucket(provider, script).await;
        bucket.start_multipart("a", "video/mp4", 1).await.unwrap();
        bucket.abort_multipart("a", &multipart()).await.unwrap();

        let [start, abort] = requests.take().try_into().ok().unwrap();
        let is_presigned = |request: &ReceivedRequest| request.query.contains("Signature=");
        assert_eq!(is_presigned(&start), provider != Provider::Gcs);
        let is_signed_by_header = start.headers.contains_key("authorization");
        assert_eq!(is_signed_by_header, provider == Provider::Gcs);
        assert!(is_presigned(&abort));
    }
}

/// Tests against the servers of `compose.test.yaml`.
mod live {
    use reqwest::header::CONTENT_LENGTH;

    use super::*;
    use crate::storage::tests::live::{garage, new_key, presign, put, read, seaweedfs, store};

    fn s3(bucket: &Bucket) -> S3<'_> {
        match bucket.adapter() {
            Adapter::S3(s3) => s3,
            Adapter::Azure(_) => panic!("not at Azure"),
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn refuses_a_put_that_breaks_the_promise() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("a.txt");
            let request = presign(&bucket, &key, b"hello");
            for body in [&b"hell"[..], b"hello!", b"", b"HELLO"] {
                let status = put(&request, body).await;
                assert!(status.is_client_error(), "{body:?}: {status}");
            }
            let mut other_type = request.clone();
            other_type
                .headers
                .insert("content-type", "text/html".to_owned());
            assert_eq!(put(&other_type, b"hello").await, StatusCode::FORBIDDEN);
            assert_eq!(bucket.stat(&key).await.unwrap(), None);
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn reads_a_replaced_version_from_a_versioned_bucket() {
        let mut bucket = seaweedfs();
        // This one speaks the same protocol, but lets a file be replaced.
        bucket.config.provider = Provider::Wasabi;
        bucket.config.name = crate::model::new_id("versioned").replace('_', "-");
        call_bucket(&bucket, Method::PUT, &[], "").await;
        let versioning =
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
        call_bucket(&bucket, Method::PUT, &[("versioning", "")], versioning).await;

        let old = store(&bucket, "a.txt", b"old").await.version;
        let new = store(&bucket, "a.txt", b"new").await.version;
        assert_eq!(read(&bucket, "a.txt", &old, None).await.unwrap(), b"old");

        for version in [&old, &new] {
            let query = [("versionId", version.version_id.as_deref().unwrap())];
            send(s3(&bucket).request(Method::DELETE, "a.txt", &query))
                .await
                .unwrap();
        }
        let result = read(&bucket, "a.txt", &old, None).await;
        assert!(matches!(result, Err(StorageError::Changed)), "{result:?}");
        call_bucket(&bucket, Method::DELETE, &[], "").await;
    }

    /// Calls an operation of the bucket itself, which the app never needs.
    async fn call_bucket(
        bucket: &Bucket,
        method: Method,
        query: &[(&str, &str)],
        body: &'static str,
    ) {
        let url = s3(bucket).signer(Timestamp::now()).presign(
            &signer::Request {
                method: method.as_str(),
                endpoint: &bucket.config.endpoint,
                encoded_path: &encode_path(&format!("/{}", bucket.config.name)),
                query,
                headers: &BTreeMap::new(),
            },
            HOUR,
        );
        let request = bucket.http.request(method, url).body(body);
        let status = request.send().await.unwrap().status();
        assert!(status.is_success(), "{status}");
    }

    /// Smaller parts than those of an upload. The last one has a single byte.
    const PART_BYTES: u64 = 5 * 1024 * 1024;

    async fn start_multipart(bucket: &Bucket, key: &str) -> Multipart {
        let content_type = "text/plain; charset=utf-8";
        let started = bucket.start_multipart(key, content_type, 1).await.unwrap();
        Multipart {
            part_size: PART_BYTES,
            ..started
        }
    }

    fn presign_parts(
        bucket: &Bucket,
        key: &str,
        multipart: &Multipart,
        body: &[u8],
    ) -> Vec<PresignedRequest> {
        bucket.presign_parts(key, multipart, body.len() as u64, Timestamp::now(), HOUR)
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn joins_parts_sent_in_any_order() {
        let body: Vec<u8> = (0..=2 * PART_BYTES)
            .map(|byte| (byte % 251) as u8)
            .collect();
        let size = body.len() as u64;
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("é cat.txt");
            let multipart = start_multipart(&bucket, &key).await;
            let requests = presign_parts(&bucket, &key, &multipart, &body);
            let slices: Vec<_> = body.chunks(PART_BYTES as usize).collect();
            assert!(put(&requests[2], b"xx").await.is_client_error());
            let parts = bucket.join_parts(&key, &multipart, size).await.unwrap();
            assert_eq!(parts, Parts::Kept);
            for index in [2, 1, 0, 1] {
                let status = put(&requests[index], slices[index]).await;
                assert_eq!(status, StatusCode::OK);
            }
            assert_eq!(bucket.stat(&key).await.unwrap(), None);

            for _ in 0..2 {
                let parts = bucket.join_parts(&key, &multipart, size).await.unwrap();
                assert_eq!(parts, Parts::Gone);
                bucket.abort_multipart(&key, &multipart).await.unwrap();
            }
            let file = bucket.stat(&key).await.unwrap().unwrap();
            assert_eq!(file.size, size);
            assert_eq!(file.content_type.unwrap(), "text/plain; charset=utf-8");
            assert_eq!(file.checksum_sha256, None);
            assert!(read(&bucket, &key, &file.version, None).await.unwrap() == body);
            let status = put(&requests[2], slices[2]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "the parts are joined");
            bucket.delete(&key).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn deletes_the_parts_of_an_aborted_upload() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("a.txt");
            let multipart = start_multipart(&bucket, &key).await;
            let requests = presign_parts(&bucket, &key, &multipart, b"hello");
            assert_eq!(put(&requests[0], b"hello").await, StatusCode::OK);
            for _ in 0..2 {
                bucket.abort_multipart(&key, &multipart).await.unwrap();
            }
            let parts = bucket.join_parts(&key, &multipart, 5).await.unwrap();
            assert_eq!(parts, Parts::Gone);
            assert_eq!(bucket.stat(&key).await.unwrap(), None);
            assert_eq!(put(&requests[0], b"hello").await, StatusCode::NOT_FOUND);
        }
    }

    /// SeaweedFS refuses to join them, and Garage has ended the multipart upload.
    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn does_not_replace_a_file_that_arrived_before_the_parts_were_joined() {
        for (bucket, expected) in [(seaweedfs(), Parts::Kept), (garage(), Parts::Gone)] {
            let key = new_key("a.txt");
            let multipart = start_multipart(&bucket, &key).await;
            let requests = presign_parts(&bucket, &key, &multipart, b"parts");
            assert_eq!(put(&requests[0], b"parts").await, StatusCode::OK);
            let other = store(&bucket, &key, b"other").await;
            let parts = bucket.join_parts(&key, &multipart, 5).await.unwrap();
            assert_eq!(parts, expected);
            assert_eq!(bucket.stat(&key).await.unwrap(), Some(other));
            bucket.abort_multipart(&key, &multipart).await.unwrap();
            bucket.delete(&key).await.unwrap();
        }
    }

    /// Only Google needs this signature, and it cannot be tested here.
    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn accepts_a_signature_by_header() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("a+b c.txt");
            let request = signer::Request {
                method: "POST",
                endpoint: &bucket.config.endpoint,
                encoded_path: &s3(&bucket).encoded_path(&key),
                query: &[("uploads", "")],
                headers: &BTreeMap::new(),
            };
            let (url, headers) = s3(&bucket).signer(Timestamp::now()).sign(&request);
            let mut request = bucket.http.post(url).header(CONTENT_LENGTH, 0);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            assert_eq!(request.send().await.unwrap().status(), StatusCode::OK);
        }
    }
}

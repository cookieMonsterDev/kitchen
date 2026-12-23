use reqwest::header::CONTENT_LENGTH;
use sha2::{Digest, Sha256};

use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
    time::Instant,
};

use super::*;
use crate::{
    config::Secret,
    testing::{self, bucket_config},
};

const HOUR: Duration = Duration::from_hours(1);

fn bucket(provider: Provider, endpoint: &str) -> Bucket {
    Bucket::new(bucket_config(provider, endpoint), reqwest::Client::new())
}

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

#[test]
fn ignores_checksums_that_do_not_cover_the_file() {
    let whole = BASE64_STANDARD.encode([0; 32]);
    assert!(is_sha256(&whole));
    assert!(!is_sha256(&format!("{whole}-2")));
}

#[test]
fn reads_only_a_plain_error_code() {
    let code = |code: &str| error_code(&format!("<Error><Code>{code}</Code><Key>k</Key></Error>"));
    assert_eq!(code("NoSuchKey").unwrap(), "NoSuchKey");
    assert_eq!(code("a\nb"), None);
    assert_eq!(error_code("<html>404</html>"), None);
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_a_provider_that_does_not_answer() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", silent.local_addr().unwrap());
    let bucket = bucket(Provider::Seaweedfs, &endpoint);
    let version = FileVersion {
        etag: "\"1\"".to_owned(),
        version_id: None,
    };
    let started_at = Instant::now();
    assert!(bucket.stat("a").await.is_err());
    assert!(bucket.read("a", &version, Some(1)).await.is_err());
    assert_eq!(started_at.elapsed().as_secs(), 10);
}

#[tokio::test]
async fn reports_an_unreachable_provider_without_the_url() {
    // Nothing listens on the discard port.
    let bucket = bucket(Provider::Aws, "http://127.0.0.1:9");
    let error = bucket.stat("secret-key").await.unwrap_err();
    assert!(matches!(error, StorageError::Unavailable(_)));
    let message = error.to_string();
    assert!(message.contains("refused"), "{message}");
    for part in ["127.0.0.1", "secret-key", "X-Amz", "test-access"] {
        assert!(!message.contains(part), "{message}");
    }
}

/// Accepts one connection, reads `body_bytes` after the head of the request, answers with
/// `answer` and keeps the connection open. Returns the endpoint and the head.
async fn serve_once(body_bytes: u64, answer: &'static str) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let head = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let mut body = (&mut stream).take(body_bytes);
        tokio::io::copy(&mut body, &mut tokio::io::sink())
            .await
            .unwrap();
        stream.write_all(answer.as_bytes()).await.unwrap();
        // Waits for the client to leave.
        let _ = stream.read_to_end(&mut Vec::new()).await;
        String::from_utf8(head).unwrap()
    });
    (endpoint, head)
}

/// Downloads a file of 5 bytes.
async fn download(answer: &'static str) -> Result<Vec<u8>, StorageError> {
    let (endpoint, _) = serve_once(0, answer).await;
    let directory = tempdir().unwrap();
    let path = directory.path().join("input");
    let file = File {
        size: 5,
        ..testing::file()
    };
    let bucket = bucket(Provider::Garage, &endpoint);
    bucket.download("a", &file, &path).await?;
    Ok(std::fs::read(path).unwrap())
}

#[tokio::test]
async fn downloads_a_file_only_as_a_whole() {
    let whole = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";
    assert_eq!(download(whole).await.unwrap(), b"hello");
    for (other, problem) in [
        ("content-length: 3\r\n\r\nhel", "sent 3 of 5"),
        ("content-length: 6\r\n\r\nhello!", "sent 6 of 5"),
        ("content-length: 0\r\n\r\n", "sent 0 of 5"),
        (
            "transfer-encoding: chunked\r\n\r\n3\r\nhel\r\n0\r\n\r\n",
            "sent 3 of 5",
        ),
    ] {
        let answer = format!("HTTP/1.1 200 OK\r\n{other}").leak();
        let error = download(answer).await.unwrap_err();
        assert!(matches!(error, StorageError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains(problem), "{error}");
    }
}

#[tokio::test]
async fn reports_a_file_that_cannot_be_saved_locally() {
    let answer = "HTTP/1.1 200 OK\r\ncontent-length: 42\r\n\r\n";
    let (endpoint, _) = serve_once(0, answer).await;
    let path = Path::new("/missing/input");
    let bucket = bucket(Provider::Garage, &endpoint);
    let result = bucket.download("a", &testing::file(), path).await;
    assert!(
        matches!(result, Err(StorageError::LocalFile(_))),
        "{result:?}"
    );
}

/// More than the buffers of a connection hold.
const LARGE: u64 = 32 * 1024 * 1024;

async fn store_large_file(endpoint: &str) -> Result<u64, StorageError> {
    let file = tempfile::tempfile().unwrap();
    file.set_len(LARGE).unwrap();
    bucket(Provider::Seaweedfs, endpoint)
        .store("a.outputs/web/file.webp", "image/webp", file.into())
        .await
}

#[tokio::test]
async fn stores_a_file_with_its_type_and_without_conditions() {
    let answer = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
    let (endpoint, head) = serve_once(LARGE, answer).await;
    assert_eq!(store_large_file(&endpoint).await.unwrap(), LARGE);

    let head = head.await.unwrap().to_lowercase();
    assert!(head.starts_with("put /files/a.outputs/web/file.webp?"));
    for header in ["content-type: image/webp", "content-length: 33554432"] {
        assert!(head.contains(header), "{head}");
    }
    assert!(!head.contains("if-none-match"), "{head}");
}

#[tokio::test]
async fn stops_sending_a_file_that_nobody_waits_for() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let storing = tokio::spawn(async move { store_large_file(&endpoint).await });
    let (mut stream, _) = listener.accept().await.unwrap();
    stream.read_u8().await.unwrap();
    storing.abort();
    assert!(storing.await.unwrap_err().is_cancelled());

    let mut received = Vec::new();
    let _ = stream.read_to_end(&mut received).await;
    assert!((received.len() as u64) < LARGE);
}

// The clock of these two can run ahead of the connections, so they do not measure the time.

#[tokio::test(start_paused = true)]
async fn gives_up_on_a_download_that_stalls() {
    for answer in ["", "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhel"] {
        let error = download(answer).await.unwrap_err();
        assert!(error.to_string().contains("stalled"), "{error}");
    }
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_storing_a_file_when_nothing_moves() {
    for read_bytes in [0, LARGE] {
        let (endpoint, _head) = serve_once(read_bytes, "").await;
        let error = store_large_file(&endpoint).await.unwrap_err();
        assert!(error.to_string().contains("stalled"), "{error}");
    }
}

#[tokio::test(start_paused = true)]
async fn ends_a_transfer_only_when_it_stalls() {
    const STEPS: u32 = 5;
    let steps = |pause| {
        stream::iter(0..STEPS).then(move |_| async move {
            sleep(pause).await;
            Ok(Bytes::new())
        })
    };
    let receive = async |pause| {
        let chunks = end_when_stalled(steps(pause).boxed());
        chunks.try_for_each(async |_| Ok(())).await
    };
    let send = async |pause| {
        let progress = Notify::new();
        let transfer = steps(pause).for_each(async |_| progress.notify_one());
        while_moving(transfer, &progress).await
    };
    let steady = STALL_TIMEOUT / 2;
    let started_at = Instant::now();
    receive(steady).await.unwrap();
    send(steady).await.unwrap();
    assert_eq!(started_at.elapsed(), steady * STEPS * 2);

    let started_at = Instant::now();
    assert!(receive(STALL_TIMEOUT * 2).await.is_err());
    assert!(send(STALL_TIMEOUT * 2).await.is_err());
    assert_eq!(started_at.elapsed(), STALL_TIMEOUT * 2);
}

/// Tests against the servers of `compose.test.yaml`.
mod live {
    use super::*;

    fn seaweedfs() -> Bucket {
        bucket(Provider::Seaweedfs, "http://127.0.0.1:58333")
    }

    fn garage() -> Bucket {
        let mut bucket = bucket(Provider::Garage, "http://127.0.0.1:53900");
        bucket.config.region = "garage".to_owned();
        bucket.config.access_key_id = "GK000000000000000000000000".to_owned();
        bucket.config.secret_access_key = Secret::new("1".repeat(64));
        bucket
    }

    fn new_key(name: &str) -> String {
        format!("{}/{name}", crate::model::new_id("test"))
    }

    fn sha256(body: &[u8]) -> String {
        BASE64_STANDARD.encode(Sha256::digest(body))
    }

    fn presign(bucket: &Bucket, key: &str, body: &[u8]) -> PresignedRequest {
        let conditions = PutConditions {
            content_type: "text/plain; charset=utf-8",
            size: body.len() as u64,
            checksum_sha256: Some(&sha256(body)),
        };
        bucket.presign_put(key, conditions, Timestamp::now(), HOUR)
    }

    /// Sends a presigned request the way a client does.
    async fn put(request: &PresignedRequest, body: &[u8]) -> StatusCode {
        // Unlike other clients, reqwest leaves the length of an empty body out.
        let mut put = reqwest::Client::new()
            .put(&request.url)
            .header(CONTENT_LENGTH, body.len());
        for (name, value) in &request.headers {
            put = put.header(*name, value);
        }
        put.body(body.to_vec()).send().await.unwrap().status()
    }

    async fn store(bucket: &Bucket, key: &str, body: &[u8]) -> StoredFile {
        let status = put(&presign(bucket, key, body), body).await;
        assert_eq!(status, StatusCode::OK, "{key}");
        bucket.stat(key).await.unwrap().unwrap()
    }

    async fn read(
        bucket: &Bucket,
        key: &str,
        version: &FileVersion,
        limit: Option<u64>,
    ) -> Result<Vec<u8>, StorageError> {
        let chunks: Vec<Bytes> = bucket
            .read(key, version, limit)
            .await?
            .try_collect()
            .await?;
        Ok(chunks.concat())
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn stores_reads_and_deletes_a_file() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("a.txt");
            assert_eq!(bucket.stat(&key).await.unwrap(), None);

            let body = b"hello world";
            let file = store(&bucket, &key, body).await;
            assert_eq!(file.size, 11);
            assert_eq!(file.content_type.unwrap(), "text/plain; charset=utf-8");
            assert_eq!(file.checksum_sha256.unwrap(), sha256(body));
            for (limit, expected) in [(None, &body[..]), (Some(5), b"hello"), (Some(4096), body)] {
                let content = read(&bucket, &key, &file.version, limit).await.unwrap();
                assert_eq!(content, expected, "{limit:?}");
            }

            bucket.delete(&key).await.unwrap();
            assert_eq!(bucket.stat(&key).await.unwrap(), None);
            let result = read(&bucket, &key, &file.version, None).await;
            assert!(matches!(result, Err(StorageError::Changed)), "{result:?}");
            bucket.delete(&key).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn stores_files_in_place_of_older_ones_and_downloads_them() {
        let directory = tempdir().unwrap();
        let [source, target] = ["source", "target"].map(|name| directory.path().join(name));
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("é cat.png.outputs/web/file.webp");
            let mut older = None;
            for size in [3, 20_000_000, 0] {
                let body: Vec<u8> = (0..size).map(|byte: u32| (byte % 251) as u8).collect();
                std::fs::write(&source, &body).unwrap();
                let file = fs::File::open(&source).await.unwrap();
                let stored_bytes = bucket.store(&key, "image/webp", file).await.unwrap();
                assert_eq!(stored_bytes, body.len() as u64);

                let stored = bucket.stat(&key).await.unwrap().unwrap();
                assert_eq!(stored.content_type.as_deref(), Some("image/webp"));
                let file = File {
                    size: stored.size,
                    version: stored.version,
                    ..testing::file()
                };
                bucket.download(&key, &file, &target).await.unwrap();
                assert!(std::fs::read(&target).unwrap() == body);
                if let Some(older) = older.replace(file) {
                    let result = bucket.download(&key, &older, &target).await;
                    assert!(matches!(result, Err(StorageError::Changed)), "{result:?}");
                }
            }
            bucket.delete(&key).await.unwrap();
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
    async fn refuses_a_second_put_where_the_provider_supports_it() {
        for (bucket, second_status) in [
            (seaweedfs(), StatusCode::PRECONDITION_FAILED),
            (garage(), StatusCode::OK),
        ] {
            let key = new_key("a.txt");
            store(&bucket, &key, b"first").await;
            let request = presign(&bucket, &key, b"other");
            assert_eq!(put(&request, b"other").await, second_status);
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn never_reads_other_bytes_than_those_of_the_version() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("a.txt");
            let old = store(&bucket, &key, b"old").await.version;
            for body in [&b"new"[..], b""] {
                bucket.delete(&key).await.unwrap();
                store(&bucket, &key, body).await;
                for limit in [None, Some(2)] {
                    let result = read(&bucket, &key, &old, limit).await;
                    assert!(matches!(result, Err(StorageError::Changed)), "{result:?}");
                }
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn reads_a_replaced_version_from_a_versioned_bucket() {
        let mut bucket = seaweedfs();
        bucket.config.name = crate::model::new_id("versioned").replace('_', "-");
        bucket.protocol.create_only = None;
        call_bucket(&bucket, Method::PUT, &[], "").await;
        let versioning =
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
        call_bucket(&bucket, Method::PUT, &[("versioning", "")], versioning).await;

        let old = store(&bucket, "a.txt", b"old").await.version;
        let new = store(&bucket, "a.txt", b"new").await.version;
        assert_eq!(read(&bucket, "a.txt", &old, None).await.unwrap(), b"old");

        for version in [&old, &new] {
            let query = [("versionId", version.version_id.as_deref().unwrap())];
            bucket
                .send(Method::DELETE, "a.txt", &query, Vec::new())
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
        let url = bucket.signer().presign(
            &signer::Request {
                method: method.as_str(),
                endpoint: &bucket.config.endpoint,
                path: &format!("/{}", bucket.config.name),
                query,
                headers: &BTreeMap::new(),
            },
            Timestamp::now(),
            HOUR,
        );
        let request = bucket.http.request(method, url).body(body);
        let status = request.send().await.unwrap().status();
        assert!(status.is_success(), "{status}");
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn reads_an_empty_file() {
        for bucket in [seaweedfs(), garage()] {
            let key = new_key("empty");
            let file = store(&bucket, &key, b"").await;
            assert_eq!(file.size, 0);
            for limit in [None, Some(10)] {
                let content = read(&bucket, &key, &file.version, limit).await.unwrap();
                assert!(content.is_empty());
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn accepts_awkward_keys() {
        for bucket in [seaweedfs(), garage()] {
            for name in [
                "with space",
                "a+b",
                "100%",
                "a%2Fb%20c",
                "~tilde",
                "é/日本語/🍳",
                "?query#fragment&x=1",
                "[a]{b}|^`\"<>\\'()*!@$,;:=",
                "...",
            ] {
                let key = new_key(name);
                let body = name.as_bytes();
                let file = store(&bucket, &key, body).await;
                let content = read(&bucket, &key, &file.version, None).await.unwrap();
                assert_eq!(content, body);
                bucket.delete(&key).await.unwrap();
                assert_eq!(bucket.stat(&key).await.unwrap(), None);
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs compose.test.yaml"]
    async fn never_calls_a_file_absent_because_of_a_wrong_configuration() {
        for provider in [seaweedfs, garage] {
            let mut wrong_name = provider();
            wrong_name.config.name = "missing".to_owned();
            let mut wrong_secret = provider();
            wrong_secret.config.secret_access_key = Secret::new("wrong");
            for (bucket, reason) in [(wrong_name, "404"), (wrong_secret, "403")] {
                let error = bucket.stat("a").await.unwrap_err();
                assert!(matches!(error, StorageError::Unavailable(_)));
                assert!(error.to_string().contains(reason), "{error}");
            }
        }
    }
}

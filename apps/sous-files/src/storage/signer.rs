//! Signed URLs in the V4 scheme, which S3 and Google Cloud Storage share.

use std::{collections::BTreeMap, time::Duration};

use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::{Digest, Sha256};
use url::{Position, Url};

/// The names in which the two variants of the scheme differ.
#[derive(Clone, Copy)]
pub struct Dialect {
    algorithm: &'static str,
    secret_prefix: &'static str,
    service: &'static str,
    request_type: &'static str,
    parameter_prefix: &'static str,
    date_header: &'static str,
    payload_header: &'static str,
}

pub const AWS4: Dialect = Dialect {
    algorithm: "AWS4-HMAC-SHA256",
    secret_prefix: "AWS4",
    service: "s3",
    request_type: "aws4_request",
    parameter_prefix: "X-Amz-",
    date_header: "x-amz-date",
    payload_header: "x-amz-content-sha256",
};

pub const GOOG4: Dialect = Dialect {
    algorithm: "GOOG4-HMAC-SHA256",
    secret_prefix: "GOOG4",
    service: "storage",
    request_type: "goog4_request",
    parameter_prefix: "X-Goog-",
    date_header: "x-goog-date",
    payload_header: "x-goog-content-sha256",
};

/// Stands for the hash of the payload, which the signature then does not cover.
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

pub struct Signer<'a> {
    pub dialect: Dialect,
    pub region: &'a str,
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
}

pub struct Request<'a> {
    pub method: &'a str,
    /// Scheme, host and port.
    pub endpoint: &'a Url,
    /// Starts with `/`. Not encoded, like `query`.
    pub path: &'a str,
    pub query: &'a [(&'a str, &'a str)],
    /// The headers to sign, with lower-case names. `host` is added.
    pub headers: &'a BTreeMap<&'static str, String>,
}

impl Signer<'_> {
    pub fn presign(&self, request: &Request<'_>, time: Timestamp, lifetime: Duration) -> String {
        let time = format_time(time);
        let query = self.query(request, &time, lifetime);
        let signature = self.signature(&time, &self.string_to_sign(request, &time, &query));
        format!(
            "{}&{}Signature={signature}",
            url(request, &query),
            self.dialect.parameter_prefix,
        )
    }

    /// Signs a request by header, for what a presigned URL cannot do. Returns the URL and
    /// the headers to add.
    pub fn sign(
        &self,
        request: &Request<'_>,
        time: Timestamp,
    ) -> (String, [(&'static str, String); 3]) {
        let time = format_time(time);
        let date = (self.dialect.date_header, time.clone());
        let payload = (self.dialect.payload_header, UNSIGNED_PAYLOAD.to_owned());
        let mut headers = request.headers.clone();
        headers.extend([date.clone(), payload.clone()]);
        let request = Request {
            headers: &headers,
            ..*request
        };
        let query = encode_query(Vec::new(), request.query);
        let signature = self.signature(&time, &self.string_to_sign(&request, &time, &query));
        let authorization = format!(
            "{} Credential={}, SignedHeaders={}, Signature={signature}",
            self.dialect.algorithm,
            self.credential(&time),
            signed_header_names(&request),
        );
        let headers = [date, payload, ("authorization", authorization)];
        (url(&request, &query), headers)
    }

    /// The encoded query, complete except for the signature.
    fn query(&self, request: &Request<'_>, time: &str, lifetime: Duration) -> String {
        let credential = self.credential(time);
        let prefix = self.dialect.parameter_prefix;
        let parameters = vec![
            (format!("{prefix}Algorithm"), encode(self.dialect.algorithm)),
            (format!("{prefix}Credential"), encode(&credential)),
            (format!("{prefix}Date"), time.to_owned()),
            (format!("{prefix}Expires"), lifetime.as_secs().to_string()),
            (
                format!("{prefix}SignedHeaders"),
                encode(&signed_header_names(request)),
            ),
        ];
        encode_query(parameters, request.query)
    }

    fn credential(&self, time: &str) -> String {
        format!("{}/{}", self.access_key_id, self.scope(time).join("/"))
    }

    fn string_to_sign(&self, request: &Request<'_>, time: &str, query: &str) -> String {
        let headers: String = signed_headers(request)
            .into_iter()
            .map(|(name, value)| {
                let words: Vec<_> = value.split_ascii_whitespace().collect();
                format!("{name}:{}\n", words.join(" "))
            })
            .collect();
        let canonical_request = format!(
            "{}\n{}\n{query}\n{headers}\n{}\n{UNSIGNED_PAYLOAD}",
            request.method,
            encode_path(request.path),
            signed_header_names(request),
        );
        format!(
            "{}\n{time}\n{}\n{}",
            self.dialect.algorithm,
            self.scope(time).join("/"),
            hex::encode(Sha256::digest(canonical_request)),
        )
    }

    fn signature(&self, time: &str, string_to_sign: &str) -> String {
        let secret = format!("{}{}", self.dialect.secret_prefix, self.secret_access_key);
        let signing_key = self
            .scope(time)
            .into_iter()
            .fold(secret.into_bytes(), |key, part| hmac_sha256(&key, part));
        hex::encode(hmac_sha256(&signing_key, string_to_sign))
    }

    /// What a signature is limited to.
    fn scope<'a>(&'a self, time: &'a str) -> [&'a str; 4] {
        let date = &time[.."yyyymmdd".len()];
        let Dialect {
            service,
            request_type,
            ..
        } = self.dialect;
        [date, self.region, service, request_type]
    }
}

fn format_time(time: Timestamp) -> String {
    time.strftime("%Y%m%dT%H%M%SZ").to_string()
}

fn url(request: &Request<'_>, query: &str) -> String {
    let origin = &request.endpoint[..Position::AfterPort];
    format!("{origin}{}?{query}", encode_path(request.path))
}

/// Adds the parameters of the request to the `encoded` ones, in the order that is signed.
fn encode_query(mut encoded: Vec<(String, String)>, query: &[(&str, &str)]) -> String {
    for (name, value) in query {
        encoded.push((encode(name), encode(value)));
    }
    encoded.sort();
    let parameters: Vec<_> = encoded
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    parameters.join("&")
}

fn signed_headers<'a>(request: &'a Request<'_>) -> BTreeMap<&'a str, &'a str> {
    let mut headers: BTreeMap<_, _> = request
        .headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let host = &request.endpoint[Position::BeforeHost..Position::AfterPort];
    headers.insert("host", host);
    headers
}

fn signed_header_names(request: &Request<'_>) -> String {
    signed_headers(request)
        .into_keys()
        .collect::<Vec<_>>()
        .join(";")
}

fn hmac_sha256(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts every key length");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn encode_path(path: &str) -> String {
    path.split('/').map(encode).collect::<Vec<_>>().join("/")
}

/// Everything but the characters that the scheme leaves as they are.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode(text: &str) -> String {
    utf8_percent_encode(text, ENCODED).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sigv4-query-string-auth.html
    /// and sig-v4-header-based-auth.html beside it.
    const AWS_EXAMPLE: Signer<'_> = Signer {
        dialect: AWS4,
        region: "us-east-1",
        access_key_id: "AKIAIOSFODNN7EXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    };

    #[test]
    fn matches_the_aws_example_of_a_presigned_url() {
        let url = AWS_EXAMPLE.presign(
            &Request {
                method: "GET",
                endpoint: &"https://examplebucket.s3.amazonaws.com".parse().unwrap(),
                path: "/test.txt",
                query: &[],
                headers: &BTreeMap::new(),
            },
            "2013-05-24T00:00:00Z".parse().unwrap(),
            Duration::from_hours(24),
        );
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=\
             aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    /// AWS documents a `PUT` only with a signed payload, which this signer never makes.
    /// What both share is the encoding of the key and the signature.
    #[test]
    fn matches_the_aws_example_of_a_put() {
        assert_eq!(encode_path("/test$file.text"), "/test%24file.text");
        let string_to_sign = "AWS4-HMAC-SHA256\n\
            20130524T000000Z\n\
            20130524/us-east-1/s3/aws4_request\n\
            9e0e90d9c76de8fa5b200d8c849cd5b8dc7a3be3951ddb7f6a76b4158342019d";
        assert_eq!(
            AWS_EXAMPLE.signature("20130524T000000Z", string_to_sign),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    /// From https://github.com/googleapis/conformance-tests/blob/main/storage/v1/v4_signatures.json.
    /// Google signs these with an RSA key, so only the signed text can be compared.
    #[test]
    fn matches_the_google_conformance_tests() {
        let signer = Signer {
            dialect: Dialect {
                algorithm: "GOOG4-RSA-SHA256",
                ..GOOG4
            },
            region: "auto",
            access_key_id: "test-iam-credentials@dummy-project-id.iam.gserviceaccount.com",
            secret_access_key: "",
        };
        let spaced_headers = BTreeMap::from([
            ("collapsed", "abc    def".to_owned()),
            ("leading", "    xyz".to_owned()),
            ("tabs", "\tabc\t\t\t\tdef\t".to_owned()),
            ("trailing", "abc    ".to_owned()),
        ]);
        for (path, query, headers, expected_hash) in [
            (
                "/test-bucket/path/with/slashes/under_score/amper&sand/file.ext",
                &[][..],
                &BTreeMap::from([("header/name/with/slash", "should-be-encoded".to_owned())]),
                "f1d206dd8cbe1b892d4081ccddae0927d9f5fee5653fb2a2f43e7c20ed455cad",
            ),
            (
                "/test-bucket/test-object",
                &[("aA0é/=%-_.~", "~ ._-%=/é0Aa")],
                &BTreeMap::new(),
                "448f96c23dafa8210900554e138b2b5fd55bc53ef53b8637cecc3edec45a8fcf",
            ),
            (
                "/test-bucket/test-object",
                &[],
                &spaced_headers,
                "19153e83555808dbfeb8969043cc8ce8d5db0cce91dc11fb9df58b8130f09d42",
            ),
        ] {
            let request = Request {
                method: "GET",
                endpoint: &"https://storage.googleapis.com".parse().unwrap(),
                path,
                query,
                headers,
            };
            let time = "20190201T090000Z";
            let query = signer.query(&request, time, Duration::from_secs(10));
            assert_eq!(
                signer.string_to_sign(&request, time, &query),
                format!(
                    "GOOG4-RSA-SHA256\n{time}\n20190201/auto/storage/goog4_request\n{expected_hash}"
                )
            );
        }
    }

    #[test]
    fn keeps_the_signed_url_unchanged_when_it_is_parsed() {
        let url = AWS_EXAMPLE.presign(
            &Request {
                method: "GET",
                endpoint: &"http://[::1]:9000".parse().unwrap(),
                path: "/files//a b+c%2F%/~é日本/?#[]@!$&'()*,;=:\"<>^`{|}\\/...",
                query: &[("versionId", "a b+/=&?~é")],
                headers: &BTreeMap::new(),
            },
            Timestamp::UNIX_EPOCH,
            Duration::from_secs(1),
        );
        assert_eq!(Url::parse(&url).unwrap().as_str(), url);
    }
}

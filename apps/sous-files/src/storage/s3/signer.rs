//! Signed URLs in the V4 scheme, which S3 and Google Cloud Storage share.

use std::{borrow::Cow, collections::BTreeMap, time::Duration};

use jiff::Timestamp;
use sha2::{Digest, Sha256};
use url::{Position, Url};

use crate::storage::signing::{encode, hmac_sha256};

/// The names in which the two variants of the scheme differ.
pub struct Dialect {
    algorithm: &'static str,
    secret_prefix: &'static str,
    service: &'static str,
    request_type: &'static str,
    /// For the algorithm, the credential, the date, the lifetime and the signed headers.
    parameters: [&'static str; 5],
    signature_parameter: &'static str,
    date_header: &'static str,
    payload_header: &'static str,
}

pub static AWS4: Dialect = Dialect {
    algorithm: "AWS4-HMAC-SHA256",
    secret_prefix: "AWS4",
    service: "s3",
    request_type: "aws4_request",
    parameters: [
        "X-Amz-Algorithm",
        "X-Amz-Credential",
        "X-Amz-Date",
        "X-Amz-Expires",
        "X-Amz-SignedHeaders",
    ],
    signature_parameter: "X-Amz-Signature",
    date_header: "x-amz-date",
    payload_header: "x-amz-content-sha256",
};

pub static GOOG4: Dialect = Dialect {
    algorithm: "GOOG4-HMAC-SHA256",
    secret_prefix: "GOOG4",
    service: "storage",
    request_type: "goog4_request",
    parameters: [
        "X-Goog-Algorithm",
        "X-Goog-Credential",
        "X-Goog-Date",
        "X-Goog-Expires",
        "X-Goog-SignedHeaders",
    ],
    signature_parameter: "X-Goog-Signature",
    date_header: "x-goog-date",
    payload_header: "x-goog-content-sha256",
};

/// Stands for the hash of the payload, which the signature then does not cover.
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

pub struct Credentials<'a> {
    pub dialect: &'static Dialect,
    pub region: &'a str,
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
}

/// Signs the requests of one moment.
pub struct Signer {
    dialect: &'static Dialect,
    time: String,
    /// What the signatures are limited to.
    scope: String,
    credential: String,
    key: [u8; 32],
}

pub struct Request<'a> {
    pub method: &'a str,
    /// Scheme, host and port.
    pub endpoint: &'a Url,
    /// Starts with `/`, and is encoded with [`encode_path`](crate::storage::signing::encode_path).
    pub encoded_path: &'a str,
    /// Not encoded.
    pub query: &'a [(&'a str, &'a str)],
    /// The headers to sign, with lower-case names. `host` is added.
    pub headers: &'a BTreeMap<&'static str, String>,
}

impl Signer {
    pub fn new(credentials: &Credentials<'_>, time: Timestamp) -> Self {
        let &Credentials {
            dialect,
            region,
            access_key_id,
            secret_access_key,
        } = credentials;
        let time = time.strftime("%Y%m%dT%H%M%SZ").to_string();
        let date = &time[.."yyyymmdd".len()];
        let scope = [date, region, dialect.service, dialect.request_type];
        let secret = format!("{}{secret_access_key}", dialect.secret_prefix);
        let key = hmac_sha256(secret.as_bytes(), date);
        let key = scope[1..]
            .iter()
            .fold(key, |key, part| hmac_sha256(&key, part));
        let scope = scope.join("/");
        Self {
            dialect,
            credential: format!("{access_key_id}/{scope}"),
            scope,
            time,
            key,
        }
    }

    pub fn presign(&self, request: &Request<'_>, lifetime: Duration) -> String {
        let headers = SignedHeaders::of(request);
        let query = self.query(request, &headers, lifetime);
        let signature = self.signature(&self.string_to_sign(request, &headers, &query));
        let parameter = self.dialect.signature_parameter;
        let query = [&query, "&", parameter, "=", &signature].concat();
        url(request, &query)
    }

    /// Signs a request by header, for what a presigned URL cannot do. Returns the URL and
    /// the headers to add.
    pub fn sign(&self, request: &Request<'_>) -> (String, [(&'static str, String); 3]) {
        let date = (self.dialect.date_header, self.time.clone());
        let payload = (self.dialect.payload_header, UNSIGNED_PAYLOAD.to_owned());
        let mut headers = request.headers.clone();
        headers.extend([date.clone(), payload.clone()]);
        let request = Request {
            headers: &headers,
            ..*request
        };
        let headers = SignedHeaders::of(&request);
        let query = encode_query(Vec::new(), request.query);
        let signature = self.signature(&self.string_to_sign(&request, &headers, &query));
        let authorization = format!(
            "{} Credential={}, SignedHeaders={}, Signature={signature}",
            self.dialect.algorithm, self.credential, headers.names,
        );
        let headers = [date, payload, ("authorization", authorization)];
        (url(&request, &query), headers)
    }

    /// The encoded query, complete except for the signature.
    fn query(&self, request: &Request<'_>, headers: &SignedHeaders, lifetime: Duration) -> String {
        let lifetime = lifetime.as_secs().to_string();
        let values = [
            self.dialect.algorithm,
            &self.credential,
            &self.time,
            &lifetime,
            &headers.names,
        ];
        let names = self.dialect.parameters.map(Cow::Borrowed);
        let parameters = names.into_iter().zip(values.map(encode));
        encode_query(parameters.collect(), request.query)
    }

    fn string_to_sign(
        &self,
        request: &Request<'_>,
        headers: &SignedHeaders,
        query: &str,
    ) -> String {
        let canonical_request = [
            request.method,
            request.encoded_path,
            query,
            &headers.lines,
            &headers.names,
            UNSIGNED_PAYLOAD,
        ];
        let hash = hex::encode(Sha256::digest(canonical_request.join("\n")));
        [self.dialect.algorithm, &self.time, &self.scope, &hash].join("\n")
    }

    fn signature(&self, string_to_sign: &str) -> String {
        hex::encode(hmac_sha256(&self.key, string_to_sign))
    }
}

/// The headers of a request as they are signed.
struct SignedHeaders {
    names: String,
    /// One for each header, with its name and value.
    lines: String,
}

impl SignedHeaders {
    fn of(request: &Request<'_>) -> Self {
        let host = &request.endpoint[Position::BeforeHost..Position::AfterPort];
        let headers = request.headers.iter();
        let mut headers: BTreeMap<_, _> = headers.map(|(name, value)| (*name, &**value)).collect();
        headers.insert("host", host);

        let names: Vec<_> = headers.keys().copied().collect();
        let names = names.join(";");
        let mut lines = String::new();
        for (name, value) in headers {
            lines.extend([name, ":"]);
            for (index, word) in value.split_ascii_whitespace().enumerate() {
                if index > 0 {
                    lines.push(' ');
                }
                lines.push_str(word);
            }
            lines.push('\n');
        }
        Self { names, lines }
    }
}

fn url(request: &Request<'_>, query: &str) -> String {
    let origin = &request.endpoint[..Position::AfterPort];
    [origin, request.encoded_path, "?", query].concat()
}

/// Adds the parameters of the request to the `encoded` ones, in the order that is signed.
fn encode_query<'a>(
    mut encoded: Vec<(Cow<'a, str>, Cow<'a, str>)>,
    query: &[(&'a str, &'a str)],
) -> String {
    for (name, value) in query {
        encoded.push((encode(name), encode(value)));
    }
    encoded.sort();
    let parts: Vec<_> = encoded
        .iter()
        .flat_map(|(name, value)| ["&", name, "=", value])
        .skip(1)
        .collect();
    parts.concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::signing::encode_path;

    /// From https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sigv4-query-string-auth.html
    /// and sig-v4-header-based-auth.html beside it.
    const AWS_EXAMPLE: Credentials<'_> = Credentials {
        dialect: &AWS4,
        region: "us-east-1",
        access_key_id: "AKIAIOSFODNN7EXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    };

    #[test]
    fn matches_the_aws_example_of_a_presigned_url() {
        let signer = Signer::new(&AWS_EXAMPLE, "2013-05-24T00:00:00Z".parse().unwrap());
        let url = signer.presign(
            &Request {
                method: "GET",
                endpoint: &"https://examplebucket.s3.amazonaws.com".parse().unwrap(),
                encoded_path: "/test.txt",
                query: &[],
                headers: &BTreeMap::new(),
            },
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
        let signer = Signer::new(&AWS_EXAMPLE, "2013-05-24T00:00:00Z".parse().unwrap());
        assert_eq!(
            signer.signature(string_to_sign),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    /// From https://github.com/googleapis/conformance-tests/blob/main/storage/v1/v4_signatures.json.
    /// Google signs these with an RSA key, so only the signed text can be compared.
    #[test]
    fn matches_the_google_conformance_tests() {
        static DIALECT: Dialect = Dialect {
            algorithm: "GOOG4-RSA-SHA256",
            ..GOOG4
        };
        let credentials = Credentials {
            dialect: &DIALECT,
            region: "auto",
            access_key_id: "test-iam-credentials@dummy-project-id.iam.gserviceaccount.com",
            secret_access_key: "",
        };
        let signer = Signer::new(&credentials, "2019-02-01T09:00:00Z".parse().unwrap());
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
                encoded_path: &encode_path(path),
                query,
                headers,
            };
            let headers = SignedHeaders::of(&request);
            let query = signer.query(&request, &headers, Duration::from_secs(10));
            assert_eq!(
                signer.string_to_sign(&request, &headers, &query),
                format!(
                    "GOOG4-RSA-SHA256\n20190201T090000Z\n20190201/auto/storage/goog4_request\n\
                     {expected_hash}"
                )
            );
        }
    }

    #[test]
    fn signs_a_header_without_a_value() {
        let request = Request {
            method: "GET",
            endpoint: &"https://files.example.com:9000".parse().unwrap(),
            encoded_path: "/",
            query: &[],
            headers: &BTreeMap::from([("empty", " ".to_owned())]),
        };
        let headers = SignedHeaders::of(&request);
        assert_eq!(headers.names, "empty;host");
        assert_eq!(headers.lines, "empty:\nhost:files.example.com:9000\n");
    }

    #[test]
    fn keeps_the_signed_url_unchanged_when_it_is_parsed() {
        let url = Signer::new(&AWS_EXAMPLE, Timestamp::UNIX_EPOCH).presign(
            &Request {
                method: "GET",
                endpoint: &"http://[::1]:9000".parse().unwrap(),
                encoded_path: &encode_path(
                    "/files//a b+c%2F%/~é日本/?#[]@!$&'()*,;=:\"<>^`{|}\\/...",
                ),
                query: &[("versionId", "a b+/=&?~é")],
                headers: &BTreeMap::new(),
            },
            Duration::from_secs(1),
        );
        assert_eq!(Url::parse(&url).unwrap().as_str(), url);
    }
}

//! A small client that can also do what a good one never does.

use std::sync::Arc;

use aws_lc_rs::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use h2::{Error, client::SendRequest};
use http::{Request, Response, Uri};
use rcgen::KeyPair;
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use serde_json::Value;
use tokio::{net::TcpStream, task::JoinHandle};
use tokio_rustls::TlsConnector;

use super::CREDENTIALS;

pub struct Client {
    http: SendRequest<Bytes>,
    connection: JoinHandle<Result<(), Error>>,
}

impl Client {
    pub async fn connect(url: &str) -> Self {
        let address = url.strip_prefix("https://").unwrap();
        Self::connect_to(address, "127.0.0.1").await
    }

    /// Asks for this name, wherever the address is.
    pub async fn connect_to(address: &str, name: &'static str) -> Self {
        let certificate = CertificateDer::from_pem_slice(CREDENTIALS.ca_pem.as_bytes()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certificate).unwrap();
        let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from(name).unwrap();
        let connector = TlsConnector::from(Arc::new(config));
        let stream = connector.connect(name, stream).await.unwrap();
        let (http, connection) = h2::client::Builder::new()
            .initial_max_send_streams(1)
            .handshake(stream)
            .await
            .unwrap();
        Self {
            http,
            connection: tokio::spawn(connection),
        }
    }

    /// Waits for a free stream.
    pub async fn send(&self, request: Request<Bytes>) -> Result<Response<Bytes>, Error> {
        self.start(request).await.await.unwrap()
    }

    /// Returns when the request is on its way.
    pub async fn start(
        &self,
        request: Request<Bytes>,
    ) -> JoinHandle<Result<Response<Bytes>, Error>> {
        let mut http = self.http.clone().ready().await.unwrap();
        let (head, body) = request.into_parts();
        let request = Request::from_parts(head, ());
        let (response, mut stream) = http.send_request(request, body.is_empty()).unwrap();
        if !body.is_empty() {
            stream.send_data(body, true).unwrap();
        }
        tokio::spawn(async move {
            let (head, mut body) = response.await?.into_parts();
            let mut bytes = Vec::new();
            while let Some(chunk) = body.data().await {
                bytes.extend_from_slice(&chunk?);
            }
            Ok(Response::from_parts(head, bytes.into()))
        })
    }

    pub fn streams(&self) -> usize {
        self.http.current_max_send_streams()
    }

    /// Waits until the server ended the connection.
    pub async fn closed(self) -> Result<(), Error> {
        drop(self.http);
        self.connection.await.unwrap()
    }
}

pub fn request(url: &str, path: &str) -> http::request::Builder {
    Request::post(format!("{url}{path}").parse::<Uri>().unwrap())
}

pub fn json(response: &Response<Bytes>) -> Value {
    serde_json::from_slice(response.body()).unwrap()
}

pub fn header<'a>(response: &'a Response<Bytes>, name: &str) -> &'a str {
    response.headers()[name].to_str().unwrap()
}

pub fn es256(key: &KeyPair, header: &Value, claims: &Value) -> String {
    let key =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key.serialize_der()).unwrap();
    jwt(header, claims, |text| {
        key.sign(&SystemRandom::new(), text)
            .unwrap()
            .as_ref()
            .to_vec()
    })
}

pub fn rs256(key: &KeyPair, header: &Value, claims: &Value) -> String {
    let key = RsaKeyPair::from_pkcs8(&key.serialize_der()).unwrap();
    jwt(header, claims, |text| {
        let mut signature = vec![0; key.public_modulus_len()];
        let random = SystemRandom::new();
        key.sign(&RSA_PKCS1_SHA256, &random, text, &mut signature)
            .unwrap();
        signature
    })
}

fn jwt(header: &Value, claims: &Value, sign: impl Fn(&[u8]) -> Vec<u8>) -> String {
    let encode = |part: &[u8]| BASE64_URL_SAFE_NO_PAD.encode(part);
    let text = [header, claims].map(|part| encode(part.to_string().as_bytes()));
    let text = text.join(".");
    let signature = encode(&sign(text.as_bytes()));
    format!("{text}.{signature}")
}

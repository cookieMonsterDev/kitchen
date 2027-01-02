use std::net::IpAddr;

use kitchen_config::EnvReader;
use reqwest::Url;
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};

use super::PREFIX;
use crate::transport::AddressPolicy;

const POLICY: &str = "ALLOWED_PRIVATE_ADDRESSES";

pub fn read_policy(env: &mut EnvReader) -> AddressPolicy {
    let text = env.optional(POLICY).unwrap_or_default();
    env.resolved(POLICY, AddressPolicy::parse(&text))
        .unwrap_or_default()
}

/// The certificates of `EXTRA_CA` or `EXTRA_CA_FILE`, in PEM.
pub fn read_roots(env: &mut EnvReader) -> Vec<CertificateDer<'static>> {
    let Some(pem) = env.optional("EXTRA_CA") else {
        return Vec::new();
    };
    let roots: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem.as_bytes()).collect();
    let roots = roots.unwrap_or_default();
    let are_usable = roots
        .iter()
        .all(|root| RootCertStore::empty().add(root.clone()).is_ok());
    if roots.is_empty() || !are_usable {
        env.problem(
            "EXTRA_CA",
            "must have certificates in PEM, each with the lines BEGIN CERTIFICATE and END \
             CERTIFICATE",
        );
    }
    roots
}

/// Reads the URL of a server that gets requests with secrets. Without TLS, that is only for a private
/// network which the configuration allows.
pub fn read_url(field: &str, text: &str, addresses: &AddressPolicy) -> Result<Url, String> {
    let url = Url::parse(text).ok().filter(Url::has_host);
    match url {
        Some(url) if url.scheme() == "https" => Ok(url),
        Some(url) if url.scheme() == "http" => {
            let is_private = url
                .host_str()
                .is_some_and(|host| is_allowed_private(host, addresses));
            is_private.then_some(url).ok_or_else(|| {
                format!("{field} must use https, or name a host of {PREFIX}{POLICY}")
            })
        }
        _ => Err(format!("{field} must be a URL such as https://host/path")),
    }
}

fn is_allowed_private(host: &str, addresses: &AddressPolicy) -> bool {
    let address = host.trim_matches(['[', ']']).parse::<IpAddr>();
    addresses.names(host)
        || address.is_ok_and(|address| {
            // Without the second check, all public addresses would be on the list.
            addresses.check(host, address).is_ok()
                && AddressPolicy::default().check(host, address).is_err()
        })
}

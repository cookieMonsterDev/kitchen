use std::sync::Arc;

use anyhow::Context;
use rustls::{ClientConfig, crypto::aws_lc_rs};
use rustls_pki_types::CertificateDer;
use rustls_platform_verifier::Verifier;

use super::Alpn;

pub(super) const H2: &[u8] = b"h2";
pub(super) const HTTP1: &[u8] = b"http/1.1";

/// The roots that all connections trust: those of the system and the ones of the configuration.
#[derive(Clone)]
pub struct TlsConfig {
    h2: Arc<ClientConfig>,
    h2_or_http1: Arc<ClientConfig>,
    http1: Arc<ClientConfig>,
}

impl TlsConfig {
    pub fn new(extra_roots: &[CertificateDer<'static>]) -> anyhow::Result<Self> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier =
            Verifier::new_with_extra_roots(extra_roots.iter().cloned(), Arc::clone(&provider))
                .context("cannot read the certificates that connections trust")?;
        let mut h2 = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        h2.alpn_protocols = vec![H2.to_vec()];
        let mut h2_or_http1 = h2.clone();
        h2_or_http1.alpn_protocols.push(HTTP1.to_vec());
        let mut http1 = h2.clone();
        http1.alpn_protocols = vec![HTTP1.to_vec()];
        Ok(Self {
            h2: Arc::new(h2),
            h2_or_http1: Arc::new(h2_or_http1),
            http1: Arc::new(http1),
        })
    }

    pub(super) fn client(&self, alpn: Alpn) -> Arc<ClientConfig> {
        Arc::clone(match alpn {
            Alpn::H2 => &self.h2,
            Alpn::H2OrHttp1 => &self.h2_or_http1,
            Alpn::Http1 => &self.http1,
        })
    }
}

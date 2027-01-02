//! The accounts that an app has with the simulated providers, and the certificates of these.

use std::sync::Arc;

use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PKCS_RSA_SHA256, date_time_ymd,
};
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use serde_json::json;
use tokio_rustls::TlsAcceptor;

pub const TEAM_ID: &str = "TEAM123456";
pub const PRODUCTION_KEY_ID: &str = "KEY1234567";
pub const SANDBOX_KEY_ID: &str = "KEY7654321";

/// The bundle IDs that the keys may send to.
pub const TOPICS: [&str; 2] = ["com.example.shop", "com.example.shop.mac"];

pub const PROJECT_ID: &str = "shop-example";
pub const CLIENT_EMAIL: &str = "push@shop-example.iam.gserviceaccount.com";
pub const SERVICE_ACCOUNT_KEY_ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// The audience of every assertion, also when the simulated login has another address.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

pub const HMS_CLIENT_ID: &str = "100200300";
pub const HMS_CLIENT_SECRET: &str = "hms-sim-secret-0123456789abcdef";

pub const HARMONYOS_PROJECT_ID: &str = "harmony-shop-example";
pub const HARMONYOS_KEY_ID: &str = "harmony-key-01";
pub const HARMONYOS_SUB_ACCOUNT: &str = "100200300400";
pub const HARMONYOS_RECEIPT_USER: &str = "harmony-receipt-user";

/// Base64-encoded test key used to sign simulated Huawei delivery receipts.
pub fn harmonyos_receipt_key() -> String {
    BASE64_STANDARD.encode("sim-huawei-receipt-signing-key-01")
}

pub const UBUNTU_TOUCH_APP_ID: &str = "shop.example_shop";

pub const WNS_TENANT_ID: &str = "00000000-0000-0000-0000-000000000001";
pub const WNS_CLIENT_ID: &str = "00000000-0000-0000-0000-000000000002";
pub const WNS_CLIENT_SECRET: &str = "wns-sim-secret-0123456789abcdef";

/// The names of the real services, which a private network can point to the simulated ones, and names
/// of this machine.
const HOSTS: [&str; 19] = [
    "api.push.apple.com",
    "api.sandbox.push.apple.com",
    "api-manage-broadcast.push.apple.com",
    "api-manage-broadcast.sandbox.push.apple.com",
    "fcm.googleapis.com",
    "oauth2.googleapis.com",
    "push-api.cloud.huawei.com",
    "oauth-login.cloud.huawei.com",
    "push.ubports.com",
    "login.microsoftonline.com",
    "updates.push.services.mozilla.com",
    "web.push.apple.com",
    "wns2-db5p.notify.windows.com",
    "wns2-par02p.notify.windows.com",
    "push.example",
    "simulator",
    "host.docker.internal",
    "localhost",
    "127.0.0.1",
];

const VALID_DAYS: i64 = 90;

pub struct Credentials {
    pub production_key: KeyPair,
    pub sandbox_key: KeyPair,
    pub service_account_key: KeyPair,
    pub harmonyos_key: KeyPair,
    pub vapid_key: KeyPair,
    /// The one that the site used before.
    pub old_vapid_key: KeyPair,
    /// Signed the certificate of the simulated services.
    pub ca_pem: String,
    chain: Vec<CertificateDer<'static>>,
    tls_key: KeyPair,
}

/// The `applicationServerKey` with which browsers subscribe to get pushes with this key.
pub fn application_server_key(key: &KeyPair) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(key.public_key_raw())
}

impl Credentials {
    pub fn generate() -> Self {
        let p256 =
            || KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("a P-256 key can be made");
        let ca_key = p256();
        let mut ca = certificate("sous-push simulator CA", &[]);
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_certificate = ca.self_signed(&ca_key).expect("the CA is valid");

        let tls_key = p256();
        let mut own = certificate("sous-push simulator", &HOSTS);
        own.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        own.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        own.use_authority_key_identifier_extension = true;
        let own = own
            .signed_by(&tls_key, &Issuer::new(ca, ca_key))
            .expect("the certificate is valid");
        Self {
            production_key: p256(),
            sandbox_key: p256(),
            service_account_key: KeyPair::generate_for(&PKCS_RSA_SHA256)
                .expect("an RSA key can be made"),
            harmonyos_key: KeyPair::generate_for(&PKCS_RSA_SHA256).expect("an RSA key can be made"),
            vapid_key: p256(),
            old_vapid_key: p256(),
            ca_pem: ca_certificate.pem(),
            chain: vec![own.der().clone()],
            tls_key,
        }
    }

    /// The key file that Google makes for a service account.
    pub fn service_account_file(&self) -> String {
        let file = json!({
            "type": "service_account",
            "project_id": PROJECT_ID,
            "private_key_id": SERVICE_ACCOUNT_KEY_ID,
            "private_key": self.service_account_key.serialize_pem(),
            "client_email": CLIENT_EMAIL,
            "client_id": "100000000000000000001",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": TOKEN_URL,
        });
        format!("{file:#}")
    }

    /// The service account JSON key for Huawei HarmonyOS Push Kit v3.
    pub fn harmonyos_service_account_file(&self) -> String {
        let file = json!({
            "project_id": HARMONYOS_PROJECT_ID,
            "key_id": HARMONYOS_KEY_ID,
            "private_key": self.harmonyos_key.serialize_pem(),
            "sub_account": HARMONYOS_SUB_ACCOUNT,
        });
        format!("{file:#}")
    }

    /// Accepts TLS with these protocols, the best one first.
    pub(super) fn acceptor(&self, protocols: &[&[u8]]) -> TlsAcceptor {
        let key = PrivateKeyDer::Pkcs8(self.tls_key.serialize_der().into());
        let provider = Arc::new(aws_lc_rs::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the provider has the default versions")
            .with_no_client_auth()
            .with_single_cert(self.chain.clone(), key)
            .expect("the key belongs to the certificate");
        config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
        TlsAcceptor::from(Arc::new(config))
    }
}

/// Valid for a short time, because macOS refuses certificates that are valid for years.
fn certificate(name: &str, hosts: &[&str]) -> CertificateParams {
    let hosts: Vec<_> = hosts.iter().map(|&host| host.to_owned()).collect();
    let mut certificate = CertificateParams::new(hosts).expect("the names are valid");
    certificate
        .distinguished_name
        .push(DnType::CommonName, name);
    let today = TimeZone::UTC.to_datetime(Timestamp::now()).date();
    let at = |date: Date| date_time_ymd(date.year().into(), date.month() as u8, date.day() as u8);
    certificate.not_before = at(today.saturating_sub(1.day()));
    certificate.not_after = at(today.saturating_add(VALID_DAYS.days()));
    certificate
}

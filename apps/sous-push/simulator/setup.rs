//! What a server needs to use the simulated providers.

use std::{
    fs,
    io::{self, ErrorKind},
    path::Path,
};

use rcgen::KeyPair;

use crate::sim::{
    credentials::{
        Credentials, HMS_CLIENT_ID, HMS_CLIENT_SECRET, PRODUCTION_KEY_ID, SANDBOX_KEY_ID, TEAM_ID,
        TOPICS, UBUNTU_TOUCH_APP_ID, WNS_CLIENT_ID, WNS_CLIENT_SECRET, WNS_TENANT_ID,
        application_server_key,
    },
    local::Local,
};

const VAPID_KEY: &str = "vapid.pem";

/// Uses the VAPID key that an earlier start has written, if there is one. Browsers stay subscribed with
/// it, and a server has it with their devices.
pub fn keep_vapid_key(credentials: &mut Credentials, directory: &Path) -> anyhow::Result<()> {
    match fs::read_to_string(directory.join(VAPID_KEY)) {
        Ok(pem) => credentials.vapid_key = KeyPair::from_pem(&pem)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Writes the keys of the simulated accounts and the CA.
pub fn write_credentials(credentials: &Credentials, directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let files = [
        ("ca.pem", credentials.ca_pem.clone()),
        ("apns.p8", credentials.production_key.serialize_pem()),
        ("apns-sandbox.p8", credentials.sandbox_key.serialize_pem()),
        ("firebase.json", credentials.service_account_file()),
        (VAPID_KEY, credentials.vapid_key.serialize_pem()),
        ("vapid.pub", application_server_key(&credentials.vapid_key)),
        ("hms-secret.txt", HMS_CLIENT_SECRET.to_owned()),
        (
            "harmonyos.json",
            credentials.harmonyos_service_account_file(),
        ),
        ("wns-secret.txt", WNS_CLIENT_SECRET.to_owned()),
    ];
    for (name, content) in files {
        fs::write(directory.join(name), content)?;
    }
    Ok(())
}

/// Writes `apps.toml`, with one app that uses the services and the keys, and returns the variables for the
/// server.
pub fn write_app(local: &Local, directory: &Path) -> io::Result<String> {
    // The server can run in another directory.
    let directory = directory.canonicalize()?;
    let file = |name: &str| directory.join(name).display().to_string();
    let [topic, macos_topic] = TOPICS;
    let app = format!(
        r#"[shop.apns]
team_id = "{TEAM_ID}"
topic = "{topic}"
macos_topic = "{macos_topic}"
key_id = "{PRODUCTION_KEY_ID}"
key_file = {:?}
sandbox_key_id = "{SANDBOX_KEY_ID}"
sandbox_key_file = {:?}
url = "{}"
sandbox_url = "{}"
channels_url = "{}"
sandbox_channels_url = "{}"

[shop.fcm]
service_account_file = {:?}
url = "{}"
token_url = "{}/token"

[shop.web_push]
subject = "mailto:push@shop.example"
private_key_file = {:?}
default_link = "https://shop.example"

[shop.hms]
client_id = "{HMS_CLIENT_ID}"
client_secret_file = {:?}
url = "{}"
token_url = "{}/oauth2/v3/token"

[shop.harmonyos]
service_account_file = {:?}
url = "{}"

[shop.ubuntu_touch]
app_id = "{UBUNTU_TOUCH_APP_ID}"
url = "{}"

[shop.wns]
tenant_id = "{WNS_TENANT_ID}"
client_id = "{WNS_CLIENT_ID}"
client_secret_file = {:?}
url = "{}"
token_url = "{}/{WNS_TENANT_ID}/oauth2/v2.0/token"
"#,
        file("apns.p8"),
        file("apns-sandbox.p8"),
        local.apns,
        local.apns_sandbox,
        local.apns_channels,
        local.apns_channels,
        file("firebase.json"),
        local.fcm,
        local.fcm,
        file(VAPID_KEY),
        file("hms-secret.txt"),
        local.hms,
        local.hms_login,
        file("harmonyos.json"),
        local.harmonyos,
        local.ubuntu_touch,
        file("wns-secret.txt"),
        local.wns,
        local.wns_login,
    );
    fs::write(directory.join("apps.toml"), app)?;
    Ok(format!(
        "SOUS_PUSH_APPS_FILE={}\nSOUS_PUSH_EXTRA_CA_FILE={}\nSOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES=127.0.0.1",
        file("apps.toml"),
        file("ca.pem"),
    ))
}

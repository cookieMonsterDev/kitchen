//! Apps that register themselves, with a token of their backend.

use jiff::Timestamp;
use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256};
use reqwest::Method;
use serde_json::json;

use crate::support::{
    ANN, Database, Providers, ServerConfig, WebhookReceiver, client_token, es256_client_token,
    ipad, list, start_server, text,
};

const DEVICES: &str = "/v1/client/devices";
const DEVICE: &str = "/v1/client/devices/phone-1";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_registers_its_own_device() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let app = server.api_with(&client_token(ANN, json!({})));

    let created = app.put(DEVICE, &ipad(1)).await.expect(201);
    assert_eq!(
        (&created["user"], &created["id"]),
        (&json!(ANN), &json!("phone-1"))
    );
    app.put(DEVICE, &ipad(1)).await.expect(200);
    let other = app.post(DEVICES, &ipad(2)).await.expect(201);
    let devices = server.api().user(ANN).await;
    assert_eq!(list(&devices["devices"]).len(), 2);

    let path = format!("{DEVICES}/{}", text(&other["id"]));
    let removed = app.delete(&path).await;
    assert!([200, 204].contains(&removed.status), "{removed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_must_be_right_in_every_part() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let now = Timestamp::now().as_second();
    let cases = [
        json!({ "aud": null }),
        json!({ "aud": "shop" }),
        json!({ "aud": "sous-push/unknown" }),
        json!({ "sub": null }),
        json!({ "sub": "" }),
        json!({ "exp": null }),
        json!({ "iat": null }),
        json!({ "exp": now - 60 }),
        json!({ "iat": now + 3600, "exp": now + 7200 }),
        json!({ "iat": now, "exp": now + 25 * 3600 }),
    ];
    for claims in cases {
        let app = server.api_with(&client_token(ANN, claims.clone()));
        let answer = app.put(DEVICE, &ipad(1)).await;
        assert_eq!(answer.status, 401, "{claims}: {}", answer.body);
    }

    let token = client_token(ANN, json!({}));
    let (signed, signature) = token.rsplit_once('.').unwrap();
    let (header, claims) = signed.split_once('.').unwrap();
    // `{"typ":"JWT","alg":"none"}`
    let none = "eyJ0eXAiOiJKV1QiLCJhbGciOiJub25lIn0";
    let forged = [
        format!("{none}.{claims}."),
        format!("{none}.{claims}.{signature}"),
        format!("{header}.{claims}.{}", signature.to_lowercase()),
        String::new(),
    ];
    for token in forged {
        let answer = server.api_with(&token).put(DEVICE, &ipad(1)).await;
        answer.refused(401, "unauthorized");
    }
    // The key of the backend is no token, and the token is no key of the backend.
    let answer = server.api().put(DEVICE, &ipad(1)).await;
    answer.refused(401, "unauthorized");
    let app = server.api_with(&client_token(ANN, json!({})));
    let answer = app.get("/v1/apps/shop/messages").await;
    answer.refused(401, "unauthorized");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_can_be_for_one_device_or_for_nothing_here() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let app = server.api_with(&client_token(ANN, json!({ "device": "phone-1" })));
    app.put(DEVICE, &ipad(1)).await.expect(201);
    let other = app.put("/v1/client/devices/phone-2", &ipad(2)).await;
    other.refused(403, "forbidden");

    let app = server.api_with(&client_token(ANN, json!({ "can": ["topics"] })));
    let answer = app.put(DEVICE, &ipad(1)).await;
    answer.refused(403, "forbidden");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_key_checks_only_its_own_algorithm() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let public_key = key.public_key_pem();
    let app = providers
        .app()
        .set("", "client_public_keys", json!([public_key]));
    let server = ServerConfig::new(&database, &providers, &receiver)
        .app("shop", app)
        .start()
        .await;

    let app = server.api_with(&es256_client_token(ANN, &key));
    app.put(DEVICE, &ipad(1)).await.expect(201);
    let app = server.api_with(&client_token(ANN, json!({})));
    let answer = app.put(DEVICE, &ipad(1)).await;
    answer.refused(401, "unauthorized");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_pages_of_the_app_may_use_it_in_a_browser() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let app = server.api_with(&client_token(ANN, json!({})));
    let ask = async |origin: &str| {
        let headers = [
            ("origin", origin),
            ("access-control-request-method", "PUT"),
            (
                "access-control-request-headers",
                "authorization,content-type",
            ),
        ];
        let answer = app.call(Method::OPTIONS, DEVICE, &headers, None).await;
        let allowed = answer.headers.get("access-control-allow-origin").cloned();
        allowed.map(|allowed| allowed.to_str().unwrap().to_owned())
    };

    let own = "https://shop.example";
    assert_eq!(ask(own).await.as_deref(), Some(own));
    assert_eq!(ask("https://other.example").await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_that_registers_all_the_time_is_slowed_down() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let app = server.api_with(&client_token(ANN, json!({})));

    // After the first 60, one more is allowed each second.
    let mut refused = None;
    for _ in 0..200 {
        let answer = app.put(DEVICE, &ipad(1)).await;
        if answer.status == 429 {
            refused = Some(answer);
            break;
        }
    }
    let refused = refused.expect("200 requests in some seconds are too many");
    assert!(refused.header("retry-after").parse::<u32>().unwrap() >= 1);
}

use aws_lc_rs::{
    aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    agreement::{ECDH_P256, PrivateKey, UnparsedPublicKey, agree},
    hmac::{HMAC_SHA256, Key, sign},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use http::Request;
use jiff::Timestamp;
use rcgen::KeyPair;
use serde_json::{Value, json};

use super::{
    CREDENTIALS,
    client::{Client, es256, header, json as body_of},
    notes, simulator,
};
use crate::sim::{
    behaviour::Behaviour,
    credentials::application_server_key,
    subscription::{Keys, Subscription},
    web_push::{decrypt, decrypt_aesgcm},
};

const SUBSCRIPTION: Subscription = Subscription(300);

fn decode(text: &str) -> Vec<u8> {
    BASE64_URL_SAFE_NO_PAD.decode(text).unwrap()
}

/// The encryption of RFC 8291 with a new key and salt.
fn encrypt(subscription: Subscription, text: &[u8]) -> Bytes {
    let salt: [u8; 16] = std::array::from_fn(|_| fastrand::u8(..));
    let private = PrivateKey::generate(&ECDH_P256).unwrap();
    let public = private.compute_public_key().unwrap();
    let theirs = &subscription.keys().public;
    let peer = UnparsedPublicKey::new(&ECDH_P256, theirs);
    let shared = agree(&private, peer, (), |secret| Ok(secret.to_vec())).unwrap();
    let mac = |key: &[u8], text: &[u8]| sign(&Key::new(HMAC_SHA256, key), text);
    let secret = mac(&subscription.auth(), &shared);
    let info = [b"WebPush: info\0", &theirs[..], public.as_ref(), &[1]].concat();
    let secret = mac(&salt, mac(secret.as_ref(), &info).as_ref());
    let key = mac(secret.as_ref(), b"Content-Encoding: aes128gcm\0\x01");
    let nonce = mac(secret.as_ref(), b"Content-Encoding: nonce\0\x01");
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key.as_ref()[..16]).unwrap());
    let nonce = Nonce::try_assume_unique_for_key(&nonce.as_ref()[..12]).unwrap();
    let mut sealed = [text, &[2]].concat();
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed)
        .unwrap();
    let head = [&salt[..], &4096_u32.to_be_bytes(), &[65], public.as_ref()].concat();
    [head, sealed].concat().into()
}

fn vapid(audience: &str, changes: &Value) -> String {
    vapid_with(&CREDENTIALS.vapid_key, audience, changes)
}

fn vapid_with(key: &KeyPair, audience: &str, changes: &Value) -> String {
    let mut claims = json!({
        "aud": audience,
        "exp": Timestamp::now().as_second() + 12 * 3600,
        "sub": "mailto:push@shop.example",
    });
    let changes = changes.as_object().unwrap().clone();
    claims.as_object_mut().unwrap().extend(changes);
    let header = json!({ "typ": "JWT", "alg": "ES256" });
    let token = es256(key, &header, &claims);
    format!("vapid t={token}, k={}", application_server_key(key))
}

fn notification() -> Vec<u8> {
    let content = json!({
        "web_push": 8030,
        "notification": {
            "title": "Hello",
            "navigate": "https://shop.example",
            "data": { "sous_push": { "id": "msg_1" } },
        },
        "mutable": true,
    });
    content.to_string().into_bytes()
}

/// A correct push, except for these headers. An empty value takes a header away.
fn push(origin: &str, changes: &[(&str, &str)], body: Bytes) -> Request<Bytes> {
    let authorization = vapid(origin, &json!({}));
    let length = body.len().to_string();
    let mut headers = vec![
        ("authorization", authorization.as_str()),
        ("ttl", "3600"),
        ("urgency", "normal"),
        ("content-encoding", "aes128gcm"),
        ("content-type", "application/octet-stream"),
        ("content-length", length.as_str()),
    ];
    headers.retain(|(name, _)| changes.iter().all(|(changed, _)| name != changed));
    headers.extend(changes.iter().filter(|(_, value)| !value.is_empty()));
    let mut builder = Request::post(SUBSCRIPTION.endpoint(origin));
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder.body(body).unwrap()
}

#[test]
fn decrypts_the_example_of_the_standard() {
    let keys = Keys::new(&decode("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94"));
    let auth = decode("BTBZMqHH6r4Tts7J_aSIgg");
    let mut body = decode(
        "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
    );

    let (text, _) = decrypt(&keys, &auth, &body).unwrap();
    assert_eq!(text, b"When I grow up, I want to be a watermelon");

    let last = body.len() - 1;
    body[last] ^= 1;
    assert!(decrypt(&keys, &auth, &body).is_none());
}

#[tokio::test]
async fn accepts_and_decrypts_a_correct_push() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.web_push).await;

    let body = encrypt(SUBSCRIPTION, &notification());
    let answer = client
        .send(push(&local.web_push, &[("topic", "news")], body))
        .await;

    let answer = answer.unwrap();
    assert_eq!(answer.status(), 201);
    assert_eq!(header(&answer, "ttl"), "3600");
    let [recorded] = &simulator.records().requests()[..] else {
        panic!("one request was sent");
    };
    assert_eq!(recorded.device, SUBSCRIPTION.device());
    assert_eq!(recorded.content["notification"]["title"], "Hello");
    assert_eq!(recorded.message_id.as_deref(), Some("msg_1"));
    assert_eq!(notes(&simulator), [""; 0]);
}

#[tokio::test]
async fn refuses_wrong_requests() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let origin = local.web_push.as_str();
    let client = Client::connect(origin).await;
    let now = Timestamp::now().as_second();
    let with = |changes: Value| vapid(origin, &changes);
    let old = with(json!({ "exp": now - 10 }));
    let far = with(json!({ "exp": now + 25 * 3600 }));
    let text = with(json!({ "exp": format!("{}", now + 3600) }));
    let other_origin = with(json!({ "aud": "https://push.example" }));
    let path = with(json!({ "aud": format!("{origin}/") }));
    let subject = with(json!({ "sub": "push@shop.example" }));
    let correct = with(json!({}));
    let (token, _) = correct.split_once(", ").unwrap();
    let other_key = format!("{token}, k={}", "B".repeat(87));
    let bad_key = format!("{token}, k=abc");
    let long_topic = "a".repeat(33);

    let cases: [(&str, &str, u16, &str); 19] = [
        ("ttl", "", 400, "BadTtl"),
        ("ttl", "1h", 400, "BadTtl"),
        ("urgency", "urgent", 400, "BadUrgency"),
        ("urgency", "Normal", 400, "BadUrgency"),
        ("topic", &long_topic, 400, "BadWebPushTopic"),
        ("topic", "a b", 400, "BadWebPushTopic"),
        ("content-encoding", "", 400, "BadWebPushRequest"),
        ("content-encoding", "aesgcm", 400, "BadWebPushRequest"),
        ("authorization", "", 400, "BadAuthorizationHeader"),
        (
            "authorization",
            "WebPush a.b.c",
            400,
            "BadAuthorizationHeader",
        ),
        ("authorization", token, 400, "BadAuthorizationHeader"),
        ("authorization", &old, 403, "BadJwtToken"),
        ("authorization", &far, 403, "BadJwtToken"),
        ("authorization", &text, 403, "BadJwtToken"),
        ("authorization", &other_origin, 403, "BadJwtToken"),
        ("authorization", &path, 403, "BadJwtToken"),
        ("authorization", &subject, 403, "BadJwtToken"),
        ("authorization", &other_key, 403, "VapidPkHashMismatch"),
        ("authorization", &bad_key, 403, "BadVapidPublicKey"),
    ];
    for (name, value, status, reason) in cases {
        let body = encrypt(SUBSCRIPTION, &notification());
        let answer = client.send(push(origin, &[(name, value)], body)).await;
        let answer = answer.unwrap();
        assert_eq!(answer.status(), status, "{name}: {value}");
        assert_eq!(answer.body(), reason, "{name}: {value}");
        assert_eq!(notes(&simulator), [format!("answered with {reason}")]);
    }
}

#[tokio::test]
async fn a_browser_takes_only_the_key_that_it_subscribed_with() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let origin = local.web_push.as_str();
    let client = Client::connect(origin).await;
    let (new, old) = (&CREDENTIALS.vapid_key, &CREDENTIALS.old_vapid_key);
    let [with_new, with_old] = [new, old].map(|key| vapid_with(key, origin, &json!({})));
    let (token, _) = with_new.split_once(", ").unwrap();
    let mixed = format!("{token}, k={}", application_server_key(old));
    let old_browser = Subscription::with_old_vapid_key(300);

    for (browser, authorization, status, reason) in [
        (SUBSCRIPTION, &with_new, 201, ""),
        (SUBSCRIPTION, &with_old, 403, "VapidPkHashMismatch"),
        (old_browser, &with_old, 201, ""),
        (old_browser, &with_new, 403, "VapidPkHashMismatch"),
        (old_browser, &mixed, 403, "BadJwtToken"),
    ] {
        let body = encrypt(browser, &notification());
        let mut request = push(origin, &[("authorization", authorization)], body);
        *request.uri_mut() = browser.endpoint(origin).parse().unwrap();
        let answer = client.send(request).await.unwrap();
        assert_eq!(answer.status(), status, "{authorization}");
        assert_eq!(answer.body(), reason);
    }
    notes(&simulator);
}

#[tokio::test]
async fn checks_the_encryption_and_its_size() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let origin = local.web_push.as_str();
    let client = Client::connect(origin).await;
    let send = async |body: Bytes| {
        let answer = client.send(push(origin, &[], body)).await.unwrap();
        answer.status().as_u16()
    };
    let mut longest = notification();
    longest.resize(3993, b' ');
    let mut too_long = longest.clone();
    too_long.push(b' ');

    assert_eq!(send(encrypt(SUBSCRIPTION, &longest)).await, 201);
    assert_eq!(notes(&simulator), [""; 0]);
    assert_eq!(send(encrypt(SUBSCRIPTION, &too_long)).await, 413);
    assert_eq!(send(encrypt(Subscription(301), &longest)).await, 400);
    assert_eq!(send(Bytes::from_static(b"plain text")).await, 400);
    notes(&simulator);

    let body = encrypt(SUBSCRIPTION, &notification());
    assert_eq!(send(body.clone()).await, 201);
    assert_eq!(send(body).await, 201);
    assert_eq!(notes(&simulator), ["a salt or a key that was used before"]);

    assert_eq!(send(encrypt(SUBSCRIPTION, b"{}")).await, 201);
    let note = "a content that is no declarative notification";
    assert_eq!(notes(&simulator), [note]);
}

#[tokio::test]
async fn each_company_has_its_own_answers() {
    let behaviour = Behaviour {
        gone_share: 1.0,
        ..Behaviour::default()
    };
    let (simulator, local) = simulator(behaviour).await;
    let client = Client::connect(&local.web_push).await;
    let send = async |origin: &str| {
        let body = encrypt(SUBSCRIPTION, &notification());
        client.send(push(origin, &[], body)).await.unwrap()
    };

    let mozilla = send("https://updates.push.services.mozilla.com").await;
    assert_eq!(body_of(&mozilla)["errno"], 103);
    let apple = send("https://web.push.apple.com").await;
    assert_eq!(body_of(&apple)["reason"], "Unregistered");
    let microsoft = send("https://wns2-par02p.notify.windows.com").await;
    let words = header(&microsoft, "x-wns-error-description");
    assert_eq!(words, "Channel URI expired.");
    let google = send("https://fcm.googleapis.com").await;
    for answer in [&mozilla, &apple, &microsoft, &google] {
        assert_eq!(answer.status(), 410);
    }
    assert_eq!(notes(&simulator), [""; 0]);
}

#[tokio::test]
async fn small_push_servers_have_only_http1() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let certificate = reqwest::Certificate::from_pem(CREDENTIALS.ca_pem.as_bytes()).unwrap();
    let client = reqwest::Client::builder()
        .tls_certs_only([certificate])
        .build()
        .unwrap();
    let origin = local.small_push_server.as_str();

    let body = encrypt(SUBSCRIPTION, &notification());
    let push = push(origin, &[], body).map(reqwest::Body::from);
    let answer = client.execute(push.try_into().unwrap()).await.unwrap();

    assert_eq!(answer.status(), 201);
    assert_eq!(answer.version(), http::Version::HTTP_11);
    assert_eq!(notes(&simulator), [""; 0]);
}

#[test]
fn decrypts_the_aesgcm_draft04_vector() {
    let keys = Keys::new(&decode(concat!(
        "9FWl15_QUQAWDaD3k3l50Z",
        "BZQJ4au27F1V4F0uLSD_M",
    )));
    let auth = decode("R29vIGdvbyBnJyBqb29iIQ");
    let salt: [u8; 16] = decode("lngarbyKfMoi9Z75xYXmkg").try_into().unwrap();
    let dh: [u8; 65] = decode(concat!(
        "BNoRDbb84JGm8g5Z5CFxurSqsXWJ11ItfXEWYVLE85Y7",
        "CYkDjXsIEc4aqxYaQ1G8BqkXCJ6DPpDrWtdWj_mugHU",
    ))
    .try_into()
    .unwrap();
    let mut body = decode("6nqAQUME8hNqw5J3kl8cpVVJylXKYqZOeseZG8UueKpA");

    let text = decrypt_aesgcm(&keys, &auth, &salt, &dh, &body).unwrap();
    assert_eq!(text, b"I am the walrus");

    let last = body.len() - 1;
    body[last] ^= 1;
    assert!(decrypt_aesgcm(&keys, &auth, &salt, &dh, &body).is_none());
}

#[tokio::test]
async fn accepts_and_decrypts_an_aesgcm_push() {
    let (simulator, local) = simulator(Behaviour::default()).await;
    let origin = local.web_push.as_str();
    let client = Client::connect(origin).await;

    let salt: [u8; 16] = std::array::from_fn(|_| fastrand::u8(..));
    let private = PrivateKey::generate(&ECDH_P256).unwrap();
    let public = private.compute_public_key().unwrap();
    let theirs = &SUBSCRIPTION.keys().public;
    let peer = UnparsedPublicKey::new(&ECDH_P256, theirs);
    let shared = agree(&private, peer, (), |secret| Ok(secret.to_vec())).unwrap();
    let mac = |key: &[u8], text: &[u8]| sign(&Key::new(HMAC_SHA256, key), text);
    let prk_combine = mac(&SUBSCRIPTION.auth(), &shared);
    let ikm = mac(prk_combine.as_ref(), b"Content-Encoding: auth\0\x01");
    let context = [
        b"P-256\0\x00\x41".as_slice(),
        &theirs[..],
        b"\x00\x41",
        public.as_ref(),
    ]
    .concat();
    let prk = mac(&salt, ikm.as_ref());
    let cek = mac(
        prk.as_ref(),
        &[b"Content-Encoding: aesgcm\0".as_slice(), &context, &[1]].concat(),
    );
    let nonce = mac(
        prk.as_ref(),
        &[b"Content-Encoding: nonce\0".as_slice(), &context, &[1]].concat(),
    );
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek.as_ref()[..16]).unwrap());
    let nonce = Nonce::try_assume_unique_for_key(&nonce.as_ref()[..12]).unwrap();
    let mut sealed = [0_u16.to_be_bytes().as_slice(), &notification()].concat();
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed)
        .unwrap();

    let enc_hdr = format!("salt={}", BASE64_URL_SAFE_NO_PAD.encode(salt));
    let ck_hdr = format!("dh={}", BASE64_URL_SAFE_NO_PAD.encode(public.as_ref()));
    let request = push(
        origin,
        &[
            ("content-encoding", "aesgcm"),
            ("encryption", &enc_hdr),
            ("crypto-key", &ck_hdr),
        ],
        Bytes::from(sealed),
    );
    let answer = client.send(request).await.unwrap();
    assert_eq!(answer.status(), 201);
    let [recorded] = &simulator.records().requests()[..] else {
        panic!("one request was sent");
    };
    assert_eq!(recorded.content["notification"]["title"], "Hello");
    assert_eq!(notes(&simulator), [""; 0]);
}

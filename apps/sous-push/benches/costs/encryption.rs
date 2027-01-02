//! Statement and CPU/allocation cost checks for `encryption` (Phase 5F).
//!
//! Turning on `[<app>.encryption]` (server-encrypted RFC 8291 or backend-encrypted passthrough)
//! adds ZERO extra database statements to the sending path compared to plain sending.

use std::time::Instant;

use allocation_counter::measure;
use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of, cost_of_request,
    sim::subscription::Subscription,
    support::{
        ALL_EVENTS, ANN, Database, Feature, Providers, ServerConfig, WebhookReceiver, ipad,
        message_to, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encryption_adds_zero_extra_db_statements() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Encryption)
        .start()
        .await;
    let api = server.api();
    let keyed_device = with(
        ipad(1),
        json!({ "encryption": Subscription(1).encryption_json() }),
    );
    api.register(ANN, "phone", &keyed_device).await;
    // Warm up caches and connections.
    cost_of(1, &server, &receiver).await;

    let stmts = cost_of(1, &server, &receiver).await;
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "server-side encryption must add 0 DB statements, got {}:\n{stmts:#?}",
        stmts.len()
    );

    // Backend-encrypted passthrough also executes at most STATEMENTS_OF_ONE_MESSAGE statements.
    let api = server.api();
    let passthrough_stmts = cost_of_request(
        async move {
            api.post(
                "/v1/apps/shop/messages",
                &json!({
                    "to": { "user": ANN },
                    "sealed": { "phone": "opaque-backend-envelope-payload" },
                }),
            )
            .await
            .expect(202);
        },
        1,
        &server,
        &receiver,
    )
    .await;
    assert!(
        passthrough_stmts.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "backend-sealed passthrough must add 0 DB statements, got {}:\n{passthrough_stmts:#?}",
        passthrough_stmts.len()
    );
}

#[test]
fn simulator_envelope_unseal_allocation_and_cpu_measurement() {
    use aws_lc_rs::{
        aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
        agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral},
        hmac::{HMAC_SHA256, Key, sign},
        rand::SystemRandom,
    };
    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

    let sub = Subscription(42);
    let keys = sub.keys();
    let auth = sub.auth();
    let plain = br#"{"title":"Order shipped","text":"Parcel arrives tomorrow"}"#;
    let rng = SystemRandom::new();

    // Build one RFC 8291 record and verify round-trip decryption, measuring CPU and allocations.
    let seal_once = || -> String {
        let ephemeral = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let pub_key = ephemeral.compute_public_key().unwrap();
        let salt = [7u8; 16];
        let shared = agree_ephemeral(
            ephemeral,
            UnparsedPublicKey::new(&ECDH_P256, &keys.public),
            (),
            |s| Ok(s.to_vec()),
        )
        .unwrap();
        let mac = |k: &[u8], parts: &[&[u8]]| sign(&Key::new(HMAC_SHA256, k), &parts.concat());
        let prk_key = mac(&auth, &[&shared]);
        let ikm = mac(
            prk_key.as_ref(),
            &[b"WebPush: info\0", &keys.public, pub_key.as_ref(), &[1]],
        );
        let prk = mac(&salt, &[ikm.as_ref()]);
        let cek = mac(prk.as_ref(), &[b"Content-Encoding: aes128gcm\0\x01"]);
        let nonce_raw = mac(prk.as_ref(), &[b"Content-Encoding: nonce\0\x01"]);

        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek.as_ref()[..16]).unwrap());
        let nonce = Nonce::try_assume_unique_for_key(&nonce_raw.as_ref()[..12]).unwrap();
        let mut buf = Vec::with_capacity(86 + plain.len() + 17);
        buf.extend_from_slice(&salt);
        buf.extend_from_slice(&4096u32.to_be_bytes());
        buf.push(65);
        buf.extend_from_slice(pub_key.as_ref());
        let start = buf.len();
        buf.extend_from_slice(plain);
        buf.push(2);
        let tag = key
            .seal_in_place_separate_tag(nonce, Aad::empty(), &mut buf[start..])
            .unwrap();
        buf.extend_from_slice(tag.as_ref());
        BASE64_URL_SAFE_NO_PAD.encode(&buf)
    };

    let sample = seal_once();
    assert_eq!(sub.unseal(&sample).as_deref(), Some(plain.as_slice()));

    const RUNS: usize = 100;
    let started = Instant::now();
    let info = measure(|| {
        for _ in 0..RUNS {
            let sealed = seal_once();
            assert!(!sealed.is_empty());
        }
    });
    let us = started.elapsed().as_secs_f64() * 1_000_000.0 / RUNS as f64;
    let allocs = info.count_total as f64 / RUNS as f64;
    println!("RFC 8291 seal benchmark: {us:.1} us/op, {allocs:.2} allocs/op");
}

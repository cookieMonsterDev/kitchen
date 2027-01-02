//! Feature tour hook for `encryption` (Phase 5F).

use serde_json::json;

use super::TourContext;
use crate::{
    sim::{behaviour::Service, subscription::Subscription},
    support::{ANN, CONTENT_MARKER, ipad, with},
};

pub async fn when_on(ctx: &TourContext<'_>) {
    let sub = Subscription(7001);
    let device = with(ipad(7001), json!({ "encryption": sub.encryption_json() }));
    ctx.api.register(ANN, "tour-encrypted", &device).await;

    let secret_body = format!("Tour encrypted text {CONTENT_MARKER}");
    let before = ctx.providers.accepted(Service::Apns).len();
    let id = ctx
        .api
        .send(&json!({
            "to": { "user": ANN, "device": "tour-encrypted" },
            "title": "Tour secret title",
            "text": secret_body,
        }))
        .await;
    ctx.providers.wait_for(Service::Apns, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = ctx.providers.accepted(Service::Apns);
    let pushed = accepted
        .iter()
        .rev()
        .find(|req| req.content["sous_push"]["id"] == id)
        .expect("encrypted APNs request");
    assert!(!pushed.contains_raw_bytes(secret_body.as_bytes()));
    assert!(!pushed.contains_raw_bytes(b"Tour secret title"));
    assert_eq!(pushed.content["aps"]["mutable-content"], 1);

    let plain = pushed
        .decrypt_envelope(sub)
        .expect("simulator decrypts RFC 8291 envelope");
    assert_eq!(plain["title"], "Tour secret title");
    assert_eq!(plain["text"], secret_body);

    // Backend-encrypted passthrough arrives byte-for-byte unchanged.
    let opaque = "backend-opaque-tour-ciphertext-v1";
    let before_pass = ctx.providers.accepted(Service::Apns).len();
    let pass_id = ctx
        .api
        .send(&json!({
            "to": { "user": ANN, "device": "tour-encrypted" },
            "sealed": { "tour-encrypted": opaque },
        }))
        .await;
    ctx.providers.wait_for(Service::Apns, before_pass + 1).await;
    let finished = ctx.api.finished(&pass_id).await;
    assert_eq!(finished["status"], "accepted");
    let accepted = ctx.providers.accepted(Service::Apns);
    let pass_pushed = accepted
        .iter()
        .rev()
        .find(|req| req.content["sous_push"]["id"] == pass_id)
        .expect("backend-sealed APNs request");
    assert_eq!(pass_pushed.sealed_envelope().as_deref(), Some(opaque));
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let sub = Subscription(7002);
    let keyed = with(ipad(7002), json!({ "encryption": sub.encryption_json() }));
    let reg = ctx
        .api
        .put(&crate::support::device_path(ANN, "tour-enc-off"), &keyed)
        .await;
    let msg = reg.refused(409, "feature_off");
    assert!(msg.contains("encryption"), "{msg}");

    let send = ctx
        .api
        .post(
            "/v1/apps/shop/messages",
            &json!({
                "to": { "user": ANN },
                "sealed": { "tour-ipad": "opaque" },
            }),
        )
        .await;
    let msg = send.refused(409, "feature_off");
    assert!(msg.contains("encryption"), "{msg}");
}

//! Simulator checks for Apple APNs Broadcast Channel management and broadcast Live Activity pushes.

use bytes::Bytes;
use jiff::Timestamp;
use serde_json::json;

use super::{
    CREDENTIALS,
    client::{Client, es256, header, json as body_of, request},
    notes, simulator,
};
use crate::sim::{
    behaviour::Behaviour,
    credentials::{PRODUCTION_KEY_ID, TEAM_ID, TOPICS},
};

fn auth_header() -> String {
    let issued_at = Timestamp::now().as_second() - 30;
    let jwt = es256(
        &CREDENTIALS.production_key,
        &json!({ "alg": "ES256", "kid": PRODUCTION_KEY_ID }),
        &json!({ "iss": TEAM_ID, "iat": issued_at }),
    );
    format!("bearer {jwt}")
}

#[tokio::test]
async fn creates_lists_pushes_and_deletes_broadcast_channels() {
    let (sim, local) = simulator(Behaviour::default()).await;
    let channels = Client::connect(&local.apns_channels).await;
    let push = Client::connect(&local.apns).await;
    let auth = auth_header();
    let topic = TOPICS[0];

    // Missing auth is rejected with 403 MissingProviderToken.
    let unauth = request(&local.apns_channels, &format!("/1/apps/{topic}/channels"))
        .method("POST")
        .body(Bytes::from(
            json!({ "message-storage-policy": 0, "push-type": "LiveActivity" }).to_string(),
        ))
        .unwrap();
    let unauth_resp = channels.send(unauth).await.unwrap();
    assert_eq!(unauth_resp.status().as_u16(), 403);
    assert_eq!(body_of(&unauth_resp)["reason"], "MissingProviderToken");

    // Create a channel with message-storage-policy = 0.
    let create = request(&local.apns_channels, &format!("/1/apps/{topic}/channels"))
        .method("POST")
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(Bytes::from(
            json!({ "message-storage-policy": 0, "push-type": "LiveActivity" }).to_string(),
        ))
        .unwrap();
    let created = channels.send(create).await.unwrap();
    assert_eq!(created.status().as_u16(), 201);
    let channel_id = header(&created, "apns-channel-id").to_owned();
    assert!(!channel_id.is_empty());

    // Read channel metadata and list all channels.
    let get_one = request(&local.apns_channels, &format!("/1/apps/{topic}/channels"))
        .method("GET")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .body(Bytes::new())
        .unwrap();
    let info = channels.send(get_one).await.unwrap();
    assert_eq!(info.status().as_u16(), 200);
    assert_eq!(
        body_of(&info),
        json!({ "message-storage-policy": 0, "push-type": "LiveActivity" })
    );

    let list_req = request(
        &local.apns_channels,
        &format!("/1/apps/{topic}/all-channels"),
    )
    .method("GET")
    .header("authorization", &auth)
    .body(Bytes::new())
    .unwrap();
    let listed = channels.send(list_req).await.unwrap();
    assert_eq!(listed.status().as_u16(), 200);
    assert_eq!(body_of(&listed)["channels"], json!([channel_id]));

    // Broadcast push with nonzero expiration on stores: 0 is rejected with 400 BadExpirationDate.
    let update_body = json!({
        "aps": {
            "timestamp": 1_798_761_600,
            "event": "update",
            "content-state": { "score": "1-0" }
        }
    })
    .to_string();
    let bad_exp = request(&local.apns, &format!("/4/broadcasts/apps/{topic}"))
        .method("POST")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .header("apns-push-type", "liveactivity")
        .header("apns-priority", "10")
        .header("apns-expiration", "1900000000")
        .body(Bytes::from(update_body.clone()))
        .unwrap();
    let bad_exp_resp = push.send(bad_exp).await.unwrap();
    assert_eq!(bad_exp_resp.status().as_u16(), 400);
    assert_eq!(body_of(&bad_exp_resp)["reason"], "BadExpirationDate");

    // Broadcast push with apns-expiration: 0 and > 4096 bytes (up to 5120 bytes) succeeds!
    let large_pad = "x".repeat(4500);
    let large_body = json!({
        "aps": {
            "timestamp": 1_798_761_601,
            "event": "update",
            "content-state": { "pad": large_pad }
        }
    })
    .to_string();
    assert!(large_body.len() > 4096 && large_body.len() <= 5120);
    let ok_push = request(&local.apns, &format!("/4/broadcasts/apps/{topic}"))
        .method("POST")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .header("apns-push-type", "liveactivity")
        .header("apns-priority", "10")
        .header("apns-expiration", "0")
        .body(Bytes::from(large_body))
        .unwrap();
    let ok_resp = push.send(ok_push).await.unwrap();
    assert_eq!(ok_resp.status().as_u16(), 200);
    assert!(!header(&ok_resp, "apns-request-id").is_empty());
    assert!(!header(&ok_resp, "apns-unique-id").is_empty());

    // Over 5120 bytes is rejected with 413 PayloadTooLarge.
    let too_big = json!({
        "aps": {
            "timestamp": 1_798_761_602,
            "event": "update",
            "content-state": { "pad": "x".repeat(5200) }
        }
    })
    .to_string();
    let big_req = request(&local.apns, &format!("/4/broadcasts/apps/{topic}"))
        .method("POST")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .header("apns-push-type", "liveactivity")
        .header("apns-priority", "10")
        .header("apns-expiration", "0")
        .body(Bytes::from(too_big))
        .unwrap();
    let big_resp = push.send(big_req).await.unwrap();
    assert_eq!(big_resp.status().as_u16(), 413);
    assert_eq!(body_of(&big_resp)["reason"], "PayloadTooLarge");

    // Delete channel -> 204, and subsequent push fails with 400 ChannelNotRegistered.
    let del = request(&local.apns_channels, &format!("/1/apps/{topic}/channels"))
        .method("DELETE")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .body(Bytes::new())
        .unwrap();
    let deleted = channels.send(del).await.unwrap();
    assert_eq!(deleted.status().as_u16(), 204);

    let after_del = request(&local.apns, &format!("/4/broadcasts/apps/{topic}"))
        .method("POST")
        .header("authorization", &auth)
        .header("apns-channel-id", &channel_id)
        .header("apns-push-type", "liveactivity")
        .header("apns-priority", "10")
        .header("apns-expiration", "0")
        .body(Bytes::from(update_body))
        .unwrap();
    let gone_resp = push.send(after_del).await.unwrap();
    assert_eq!(gone_resp.status().as_u16(), 400);
    assert_eq!(body_of(&gone_resp)["reason"], "ChannelNotRegistered");

    let _ = notes(&sim);
}

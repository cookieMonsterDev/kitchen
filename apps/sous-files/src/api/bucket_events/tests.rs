//! The events are the examples in the documentation of the senders, with other names and
//! without most of the fields that this server ignores.

use axum::{Router, http::StatusCode, response::Redirect, routing::get};
use tokio::net::TcpListener;

use super::*;

/// The keys that an event can mean, or `None` when its form is unknown.
fn keys(body: &Value) -> Option<Vec<String>> {
    match message::read(body.to_string().as_bytes())? {
        Message::Stored(files) => {
            let keys: BTreeSet<_> = files.iter().flat_map(|file| possible_keys(file)).collect();
            Some(keys.into_iter().collect())
        }
        _ => panic!("not an event: {body}"),
    }
}

fn s3(event_name: &str, key: &str) -> Value {
    json!({ "Records": [{
        "eventVersion": "2.7",
        "eventSource": "aws:s3",
        "awsRegion": "eu-central-1",
        "eventTime": "1970-01-01T00:00:00.000Z",
        "eventName": event_name,
        "s3": {
            "s3SchemaVersion": "1.0",
            "configurationId": "uploads",
            "bucket": { "name": "files", "arn": "arn:aws:s3:::files" },
            "object": { "key": key, "size": 1024, "eTag": "d41d8cd9", "sequencer": "0055AED6" },
        },
    }] })
}

fn sns(message: &Value) -> Value {
    json!({
        "Type": "Notification",
        "MessageId": "22b80b92",
        "TopicArn": "arn:aws:sns:eu-central-1:123456789012:uploads",
        "Subject": "Amazon S3 Notification",
        "Message": message.to_string(),
        "Timestamp": "2012-05-02T00:54:06.655Z",
    })
}

fn event_bridge(kind: &str, key: &str) -> Value {
    json!({
        "version": "0",
        "detail-type": kind,
        "source": "aws.s3",
        "resources": ["arn:aws:s3:::files"],
        "detail": {
            "version": "0",
            "bucket": { "name": "files" },
            "object": { "key": key, "size": 5, "sequencer": "617f08299329d189" },
            "reason": "PutObject",
        },
    })
}

fn r2(action: &str, key: &str) -> Value {
    json!({
        "account": "3f4b7e3dcab231cbfdaa90a6a28bd548",
        "action": action,
        "bucket": "files",
        "object": { "key": key, "size": 65536, "eTag": "c846ff7a18f28c2e262116d6e8719ef0" },
        "eventTime": "2024-05-24T19:36:44.379Z",
    })
}

fn b2(kind: &str, key: &str) -> Value {
    json!({ "events": [{
        "bucketName": "files",
        "eventTimestamp": 1_684_793_309_123_u64,
        "eventType": kind,
        "eventVersion": 1,
        "matchedRuleName": "uploads",
        "objectName": key,
        "objectSize": 10_495_842,
    }] })
}

fn pub_sub(kind: &str, key: &str) -> Value {
    json!({
        "message": {
            "attributes": {
                "bucketId": "files",
                "eventType": kind,
                "objectId": key,
                "payloadFormat": "JSON_API_V1",
            },
            "data": "e30=",
            "messageId": "2070443601311540",
        },
        "subscription": "projects/example/subscriptions/uploads",
    })
}

fn event_grid(kind: &str, path: &str) -> Value {
    json!([{
        "topic": "/subscriptions/1/resourceGroups/Storage",
        "subject": "/blobServices/default/containers/files/blobs/a.txt",
        "eventType": kind,
        "id": "831e1650-001e-001b-66ab-eeb76e069631",
        "data": {
            "api": "PutBlob",
            "contentLength": 524_288,
            "url": format!("https://example.blob.core.windows.net/files/{path}"),
        },
    }])
}

/// Recorded from SeaweedFS 4.59.
fn seaweedfs(kind: &str, path: &str) -> Value {
    json!({
        "event_type": kind,
        "key": format!("/buckets/files/{path}"),
        "message": { "new_entry": {}, "new_parent_path": "/buckets/files/ann" },
    })
}

#[test]
fn reads_the_key_from_the_events_of_each_sender() {
    const KEY: &str = "ann/red flower+50% für/a.txt";
    const AS_FORM: &str = "ann/red+flower%2B50%25+f%C3%BCr/a.txt";
    const IN_URL: &str = "ann/red%20flower+50%25%20f%C3%BCr/a.txt";
    for event in [
        s3("ObjectCreated:Put", AS_FORM),
        s3("ObjectCreated:CompleteMultipartUpload", AS_FORM),
        s3("s3:ObjectCreated:Post", AS_FORM),
        s3("ObjectCreated:Put", KEY), // Ceph
        sns(&s3("ObjectCreated:Put", AS_FORM)),
        event_bridge("Object Created", KEY),
        r2("PutObject", KEY),
        r2("CompleteMultipartUpload", KEY),
        json!([r2("DeleteObject", "b.txt"), r2("CopyObject", KEY)]),
        b2("b2:ObjectCreated:Upload", KEY),
        pub_sub("OBJECT_FINALIZE", KEY),
        event_grid("Microsoft.Storage.BlobCreated", IN_URL),
        seaweedfs("create", KEY),
        seaweedfs("update", KEY),
        seaweedfs("create", &format!("{KEY}.versions/v_00068c1d")),
    ] {
        let keys = keys(&event).unwrap();
        assert!(keys.iter().any(|key| key == KEY), "{keys:?} in {event}");
    }
}

#[test]
fn reads_a_key_as_it_is_and_decoded() {
    for (sent, expected) in [
        ("a.txt", vec!["a.txt"]),
        ("a+b", vec!["a b", "a+b"]),
        ("a%2Bb+c", vec!["a%2Bb+c", "a+b c", "a+b+c"]),
        ("50%", vec!["50%"]),
        ("%ff", vec!["%ff"]),
    ] {
        assert_eq!(keys(&r2("PutObject", sent)).unwrap(), expected, "{sent}");
    }
}

#[test]
fn ignores_events_that_store_no_file() {
    let test_event = json!({
        "Service": "Amazon S3",
        "Event": "s3:TestEvent",
        "Time": "2014-10-13T15:57:02.089Z",
        "Bucket": "files",
    });
    let unsubscribed = json!({
        "Type": "UnsubscribeConfirmation",
        "SubscribeURL": "https://sns.eu-central-1.amazonaws.com/?Action=ConfirmSubscription",
    });
    for event in [
        json!([]),
        json!({ "Records": [] }),
        sns(&test_event),
        test_event,
        unsubscribed,
        s3("ObjectRemoved:Delete", "a.txt"),
        s3("s3:MultipartUpload:PartUploaded", "a.txt"),
        event_bridge("Object Deleted", "a.txt"),
        r2("LifecycleDeletion", "a.txt"),
        b2("b2:TestEvent", "a.txt"),
        pub_sub("OBJECT_DELETE", "a.txt"),
        event_grid("Microsoft.Storage.BlobDeleted", "a.txt"),
        seaweedfs("delete", "a.txt"),
        // Nothing is stored below a bucket here.
        json!({ "event_type": "create", "key": "/buckets/files" }),
    ] {
        assert_eq!(keys(&event), Some(vec![]), "{event}");
    }
}

#[test]
fn refuses_other_bodies() {
    for body in ["", "a.txt", "{", "\u{0}"] {
        assert!(message::read(body.as_bytes()).is_none(), "{body}");
    }
    for body in [
        json!(null),
        json!({}),
        json!([[]]),
        json!({ "key": "a.txt" }),
        json!({ "Records": [{}] }),
        json!([r2("PutObject", "a.txt"), {}]),
        json!({ "Type": "Notification", "Message": "hello" }),
        sns(&sns(&json!({}))["Message"]),
        json!([{ "eventType": "Microsoft.EventGrid.SubscriptionValidationEvent" }]),
        json!([{
            "eventType": "Microsoft.EventGrid.SubscriptionValidationEvent",
            "data": { "validationCode": "1".repeat(101) },
        }]),
    ] {
        assert_eq!(keys(&body), None, "{body}");
    }
}

#[test]
fn opens_only_urls_of_sns() {
    let read = |url: &str| {
        let body = json!({ "Type": "SubscriptionConfirmation", "SubscribeURL": url });
        message::read(body.to_string().as_bytes())
    };
    for host in [
        "sns.eu-central-1.amazonaws.com",
        "sns.cn-north-1.amazonaws.com.cn",
    ] {
        let url = format!("https://{host}/?Action=ConfirmSubscription&Token=2336412f37");
        let message = read(&url);
        assert!(matches!(message, Some(Message::Subscription(read)) if read.as_str() == url));
    }
    for url in [
        "",
        "/",
        "http://sns.eu-central-1.amazonaws.com/",
        "https://sns.eu-central-1.amazonaws.com:8443/",
        "https://ann@sns.eu-central-1.amazonaws.com/",
        "https://:secret@sns.eu-central-1.amazonaws.com/",
        "https://sns.eu-central-1.amazonaws.com.example.com/",
        "https://sns.eu-central-1.amazonaws.com.cn.cn/",
        "https://sns.eu-central-1.amazonaws.com./",
        "https://sns.eu-central-1.amazonaws.org/",
        "https://sns.a.b.amazonaws.com/",
        "https://sns..amazonaws.com/",
        "https://sns.amazonaws.com/",
        "https://example.com/sns.eu-central-1.amazonaws.com",
        "https://example.com#sns.eu-central-1.amazonaws.com",
        "https://sqs.eu-central-1.amazonaws.com/",
        "https://169.254.169.254/",
        "https://localhost/",
    ] {
        assert!(read(url).is_none(), "{url}");
    }
}

#[tokio::test]
async fn confirms_a_subscription_without_following_redirects() {
    let routes = Router::new()
        .route("/confirm", get(async || "<ConfirmSubscriptionResponse/>"))
        .route("/refuse", get(async || StatusCode::FORBIDDEN))
        .route("/redirect", get(async || Redirect::temporary("/confirm")));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async { axum::serve(listener, routes).await });

    let client = crate::http_client::new().unwrap();
    for (path, is_confirmed) in [("confirm", true), ("refuse", false), ("redirect", false)] {
        let url = format!("http://{address}/{path}").parse().unwrap();
        assert_eq!(confirm(&client, url).await.is_ok(), is_confirmed, "{path}");
    }
}

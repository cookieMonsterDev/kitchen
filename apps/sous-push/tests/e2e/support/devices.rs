//! Registrations of devices, as an app sends them.

use serde_json::{Value, json};

/// Starts each address, so that one in a log is noticed.
pub const TOKEN_MARKER: &str = "facade";

pub fn apns_token(number: u32) -> String {
    format!("{TOKEN_MARKER}{number:058x}")
}

pub fn fcm_token(number: u32) -> String {
    format!("{TOKEN_MARKER}{number}:APA91b")
}

pub fn iphone(number: u32) -> Value {
    json!({
        "platform": "ios",
        "address": { "apns": { "token": apns_token(number), "environment": "production" } },
        "language": "de-CH",
        "time_zone": "Europe/Zurich",
        "app_version": "3.2.1",
        "attributes": { "plan": "pro", "beta": true },
    })
}

/// An iPad with nothing that is optional.
pub fn ipad(number: u32) -> Value {
    json!({
        "platform": "ios",
        "address": { "apns": { "token": apns_token(number), "environment": "production" } },
    })
}

/// With an app from Xcode.
pub fn sandbox(number: u32) -> Value {
    json!({
        "platform": "ios",
        "address": { "apns": { "token": apns_token(number), "environment": "sandbox" } },
    })
}

pub fn android(number: u32) -> Value {
    json!({ "platform": "android", "address": { "fcm": { "token": fcm_token(number) } } })
}

pub fn on_apple_through_fcm(number: u32) -> Value {
    json!({ "platform": "ios", "address": { "fcm": { "token": fcm_token(number) } } })
}

pub fn hms_token(number: u32) -> String {
    format!("{TOKEN_MARKER}-hms-{number}")
}

pub fn hms_device(number: u32) -> Value {
    json!({ "platform": "android", "address": { "hms": { "token": hms_token(number) } } })
}

pub fn harmonyos_token(number: u32) -> String {
    format!("{TOKEN_MARKER}-harmony-{number}")
}

pub fn harmonyos_device(number: u32) -> Value {
    json!({
        "platform": "harmonyos",
        "address": { "harmonyos": { "token": harmonyos_token(number) } },
    })
}

pub fn ubuntu_touch_token(number: u32) -> String {
    format!("{TOKEN_MARKER}-ut-{number}==")
}

pub fn ubuntu_touch_device(number: u32) -> Value {
    json!({
        "platform": "ubuntu_touch",
        "address": { "ubuntu_touch": { "token": ubuntu_touch_token(number) } },
    })
}

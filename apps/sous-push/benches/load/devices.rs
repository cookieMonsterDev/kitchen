//! The devices of a benchmark. A number gives all about one, so there is nothing to keep.

use std::str::FromStr;

use anyhow::bail;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    Apns,
    Fcm,
    WebPush,
}

impl FromStr for Provider {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        Ok(match name {
            "apns" => Self::Apns,
            "fcm" => Self::Fcm,
            "web-push" => Self::WebPush,
            _ => bail!("the providers are apns, fcm and web-push, not {name:?}"),
        })
    }
}

pub fn user(number: u64) -> String {
    format!("user-{number}")
}

/// 64 hexadecimal digits in a random order, as those of Apple.
pub fn apns_token(number: u64) -> String {
    hexadecimal(number, 4)
}

/// As long as the ones that apps get.
pub fn fcm_token(number: u64) -> String {
    let digits = hexadecimal(number, 10);
    let (first, rest) = digits.split_at(22);
    format!("{first}:APA91b{}", &rest[..134])
}

/// What an app sends to register. `subscription` is that of a browser.
pub fn registration(provider: Provider, number: u64, subscription: Option<&Value>) -> Value {
    let (platform, address) = match provider {
        Provider::Apns => {
            let token = apns_token(number);
            let apns = json!({ "token": token, "environment": "production" });
            ("ios", json!({ "apns": apns }))
        }
        Provider::Fcm => ("android", json!({ "fcm": { "token": fcm_token(number) } })),
        Provider::WebPush => {
            let subscription = subscription.unwrap_or(&Value::Null);
            let (endpoint, keys) = (&subscription["endpoint"], &subscription["keys"]);
            let web_push = json!({ "endpoint": endpoint, "keys": keys });
            ("web", json!({ "web_push": web_push }))
        }
    };
    json!({ "platform": platform, "address": address, "language": "en", "app_version": "3.2.1" })
}

/// 16 digits for each word.
fn hexadecimal(number: u64, words: u64) -> String {
    let words = (0..words).map(|word| format!("{:016x}", mix(number * words + word)));
    words.collect()
}

/// Different numbers give different ones that look random. This is the finalizer of SplitMix64.
fn mix(number: u64) -> u64 {
    let mut mixed = number.wrapping_add(0x9e37_79b9_7f4a_7c15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn each_device_has_a_token_of_its_own() {
        let tokens: HashSet<_> = (0..10_000).map(apns_token).collect();
        assert_eq!(tokens.len(), 10_000);
        assert!(tokens.iter().all(|token| token.len() == 64));
        let tokens: HashSet<_> = (0..10_000).map(fcm_token).collect();
        assert_eq!(tokens.len(), 10_000);
        assert!(tokens.iter().all(|token| token.len() == 163));
        assert_eq!(apns_token(7), apns_token(7));
    }

    #[test]
    fn registers_what_the_browser_gave() {
        let subscription = json!({ "endpoint": "https://push.example/1", "keys": { "auth": "a" } });
        let registration = registration(Provider::WebPush, 1, Some(&subscription));
        let address = &registration["address"]["web_push"];
        assert_eq!(address["endpoint"], "https://push.example/1");
        assert_eq!(address["keys"]["auth"], "a");
    }
}

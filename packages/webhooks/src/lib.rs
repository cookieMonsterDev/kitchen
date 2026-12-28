//! What the apps share to send webhooks as [Standard Webhooks](https://www.standardwebhooks.com)
//! describes them. When they send one, and when they try again, is in the apps, because it differs on
//! purpose.

mod retry_after;
mod signing;

pub use retry_after::parse_retry_after;
pub use signing::SigningKeys;

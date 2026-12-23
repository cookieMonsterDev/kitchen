use std::fmt;

use serde::{Deserialize, Deserializer, de::Error};

/// Text that must not reach logs or error messages.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[secret]")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The original error would quote a secret given as a number.
        match String::deserialize(deserializer) {
            Ok(text) if !text.is_empty() => Ok(Self(text)),
            _ => Err(D::Error::custom("a secret must be a non-empty string")),
        }
    }
}

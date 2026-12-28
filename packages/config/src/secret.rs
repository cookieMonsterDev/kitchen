use std::fmt;

use serde::{Deserialize, Deserializer};

use crate::expected;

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
            _ => Err(expected("a non-empty string")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_not_printed() {
        assert_eq!(format!("{:?}", Secret::new("hunter2")), "[secret]");
    }

    #[test]
    fn is_text_that_is_not_empty() {
        let secret: Secret = serde_json::from_str("\"hunter2\"").unwrap();
        assert_eq!(secret.expose(), "hunter2");
        for json in ["\"\"", "4711", "[\"hunter2\"]"] {
            let problem = serde_json::from_str::<Secret>(json)
                .unwrap_err()
                .to_string();
            assert!(
                problem.starts_with("invalid, expected a non-empty string"),
                "{problem}"
            );
        }
    }
}

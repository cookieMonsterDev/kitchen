//! Content types and the patterns that limits and recipes match them with.

use serde::Deserialize;

const MAX_LENGTH: usize = 255;

/// Returns `type/subtype` in lower case and without parameters, or `None` when `text`
/// is not a content type.
///
/// Browsers read a comma as the start of another content type, and use the last one. A file
/// stored as `image/png;x=y,text/html` would run as a page, so commas are refused.
pub fn essence(text: &str) -> Option<String> {
    let is_header_value = text.len() <= MAX_LENGTH
        && text
            .bytes()
            .all(|byte| byte == b' ' || (byte.is_ascii_graphic() && byte != b','));
    let essence = text.split(';').next()?.trim();
    let (kind, subtype) = essence.split_once('/')?;
    (is_header_value && is_token(kind) && is_token(subtype)).then(|| essence.to_ascii_lowercase())
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&byte))
}

/// `image/png`, or `image/*` for every subtype.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub struct ContentTypePattern(String);

impl ContentTypePattern {
    pub fn matches(&self, content_type: &str) -> bool {
        let Some(essence) = essence(content_type) else {
            return false;
        };
        match self.0.strip_suffix('*') {
            Some(prefix) => essence.starts_with(prefix),
            None => essence == self.0,
        }
    }
}

impl TryFrom<String> for ContentTypePattern {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let checked = text.replace("/*", "/any");
        match essence(&checked) {
            Some(essence) if essence.len() == checked.len() => {
                Ok(Self(essence.replace("/any", "/*")))
            }
            // Configuration shows only what follows `, expected `.
            _ => Err("invalid, expected a content type such as image/png or image/*"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_essence() {
        assert_eq!(
            essence("Text/HTML; charset=utf-8").unwrap(),
            "text/html".to_owned()
        );
        for invalid in [
            "",
            "image",
            "image/",
            "/png",
            "a b/c",
            "image/png\r\nx: y",
            "image/png; x=y, text/html",
        ] {
            assert_eq!(essence(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn matches_exact_types_and_whole_families() {
        let family = ContentTypePattern::try_from("image/*".to_owned()).unwrap();
        assert!(family.matches("image/PNG"));
        assert!(!family.matches("video/mp4"));
        let exact = ContentTypePattern::try_from("text/csv".to_owned()).unwrap();
        assert!(exact.matches("text/csv; charset=utf-8"));
        assert!(!exact.matches("text/csv-schema"));
        for invalid in ["*", "image", "*/*", "image/*; q=1"] {
            assert!(ContentTypePattern::try_from(invalid.to_owned()).is_err());
        }
    }
}

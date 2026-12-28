use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    api::error::ApiError,
    content_type,
    model::{Metadata, NewJob},
    recipes::{NO_RECIPE, Recipe, Recipes},
    storage::is_sha256,
};

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
/// S3 allows 1024. The rest is for the names of job outputs, which start with the key.
const MAX_KEY_BYTES: usize = 900;
/// Of `owner` and `external_id`.
const MAX_NAME_BYTES: usize = 255;
const MAX_METADATA_BYTES: usize = 8 * 1024;

/// Job outputs of the file `<name>` are stored under `<name>.outputs/`.
const RESERVED_SUFFIX: &str = ".outputs";

/// The body of a request to create an upload.
///
/// [`Self::hash`] depends on the names and order of the fields. Keep them, and leave out new
/// optional fields when they are absent, or requests made before an update stop repeating.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub bucket: String,
    pub key: String,
    pub content_type: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum_sha256: Option<String>,
    pub owner: String,
    /// Names the caller's own record of the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Metadata::is_empty")]
    pub metadata: Metadata,
    /// The name of a recipe, or [`NO_RECIPE`]. Without it, the content type decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    /// Whether the client sends the file in parts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub multipart: bool,
}

impl CreateRequest {
    /// Checks everything that does not depend on the configuration.
    pub fn validate(&self) -> Result<(), ApiError> {
        validate_file(&self.key, Some(&self.content_type))?;
        // Not every provider accepts an empty part.
        if self.multipart && self.size == 0 {
            return Err(ApiError::invalid_request(
                "size must be at least 1 for a multipart upload",
            ));
        }
        if !self.checksum_sha256.as_deref().is_none_or(is_sha256) {
            return Err(ApiError::invalid_request(
                "checksum_sha256 must be the 32 bytes of a SHA-256 in base64",
            ));
        }
        validate_record(&self.owner, self.external_id.as_deref(), &self.metadata)
    }

    /// Returns the name of the recipe to run, or `None` for no processing.
    pub fn resolve_recipe(&self, recipes: &Recipes) -> Result<Option<String>, ApiError> {
        let recipe = resolve_recipe(self.recipe.as_deref(), &self.content_type, recipes)?;
        if recipe.is_some_and(|recipe| !recipe.supports(&self.content_type)) {
            return Err(recipe_not_applicable());
        }
        Ok(recipe.map(|recipe| recipe.name.clone()))
    }

    pub fn hash(&self) -> String {
        hash(self)
    }
}

/// The recipe that a request names, or without a name the one that matches the content type.
pub fn resolve_recipe<'a>(
    name: Option<&str>,
    content_type: &str,
    recipes: &'a Recipes,
) -> Result<Option<&'a Recipe>, ApiError> {
    match name {
        None => Ok(recipes.matching(content_type)),
        Some(NO_RECIPE) => Ok(None),
        Some(name) => named_recipe(name, recipes).map(Some),
    }
}

pub fn named_recipe<'a>(name: &str, recipes: &'a Recipes) -> Result<&'a Recipe, ApiError> {
    recipes
        .named(name)
        .ok_or_else(|| ApiError::unprocessable("unknown_recipe", "no recipe has this name"))
}

/// The jobs of the recipe for a file that is there already.
pub fn new_jobs(recipe: &Recipe, content_type: &str) -> Result<Vec<NewJob>, ApiError> {
    recipe
        .new_jobs(content_type)
        .ok_or_else(recipe_not_applicable)
}

fn recipe_not_applicable() -> ApiError {
    ApiError::unprocessable(
        "recipe_not_applicable",
        "the recipe does not support the content_type",
    )
}

/// Identifies a request, whatever the order and spacing of its JSON.
pub fn hash(request: &impl Serialize) -> String {
    hex::encode(Sha256::digest(to_json(request)))
}

/// Checks the fields that say where a file is and what it holds.
pub fn validate_file(key: &str, content_type: Option<&str>) -> Result<(), ApiError> {
    if !is_valid_key(key) {
        return Err(ApiError::invalid_request(format!(
            "key must have 1 to {MAX_KEY_BYTES} bytes, no control characters, no \\, and \
             no segment that is empty, . or .., or ends in .outputs",
        )));
    }
    if !content_type.is_none_or(is_content_type) {
        return Err(ApiError::invalid_request(
            "content_type must look like image/png",
        ));
    }
    Ok(())
}

/// Checks the fields that describe the file for the caller. Limits count uploads by `owner`.
pub fn validate_record(
    owner: &str,
    external_id: Option<&str>,
    metadata: &Metadata,
) -> Result<(), ApiError> {
    check_name("owner", Some(owner))?;
    check_name("external_id", external_id)?;
    if to_json(metadata).len() > MAX_METADATA_BYTES {
        return Err(ApiError::invalid_request(
            "metadata must have at most 8192 bytes as JSON",
        ));
    }
    Ok(())
}

pub fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|key| (1..=MAX_IDEMPOTENCY_KEY_BYTES).contains(&key.len()))
        .filter(|key| key.bytes().all(|byte| byte.is_ascii_graphic()))
        .map(str::to_owned)
        .ok_or_else(|| {
            ApiError::invalid_request(
                "the Idempotency-Key header must have 1 to 255 visible ASCII characters",
            )
        })
}

/// The trace of the caller. An invalid one is ignored, as W3C Trace Context asks.
pub fn traceparent(headers: &HeaderMap) -> Option<String> {
    let text = headers.get("traceparent")?.to_str().ok()?;
    let is_zero = |id: &str| id.bytes().all(|byte| byte == b'0');
    let mut parts = text.split('-');
    let is_valid = parts.clone().map(str::len).eq([2, 32, 16, 2])
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        && parts.next() != Some("ff")
        && !parts.take(2).any(is_zero);
    is_valid.then(|| text.to_owned())
}

fn is_valid_key(key: &str) -> bool {
    key.len() <= MAX_KEY_BYTES
        // Azure turns it into a `/`.
        && !key.contains('\\')
        && !key.contains(char::is_control)
        && key.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..") && !segment.ends_with(RESERVED_SUFFIX)
        })
}

/// HTTP clients trim header values, and a signature of more than that would not match.
pub fn is_content_type(text: &str) -> bool {
    text.trim() == text && content_type::essence(text).is_some()
}

/// Checks the text of a field or parameter with this name, if there is one.
pub fn check_name(name: &str, text: Option<&str>) -> Result<(), ApiError> {
    let is_valid =
        |text: &str| (1..=MAX_NAME_BYTES).contains(&text.len()) && !text.contains(char::is_control);
    if !text.is_none_or(is_valid) {
        return Err(ApiError::invalid_request(format!(
            "{name} must have 1 to {MAX_NAME_BYTES} bytes and no control characters"
        )));
    }
    Ok(())
}

fn is_false(value: &bool) -> bool {
    !value
}

fn to_json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("requests serialize to JSON")
}

#[cfg(test)]
mod tests {
    use axum::{http::HeaderValue, response::IntoResponse};
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::recipe;

    const SHA256: &str = "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

    /// A valid request with `field` replaced.
    fn request(field: &str, value: Value) -> CreateRequest {
        let mut body = json!({
            "bucket": "photos",
            "key": "ann/cat.png",
            "content_type": "image/png",
            "size": 42,
            "owner": "ann",
        });
        body[field] = value;
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn accepts_valid_fields() {
        for (field, value) in [
            ("key", json!("a")),
            ("key", json!("Größe/..a/b.outputs.png")),
            ("key", json!("k".repeat(900))),
            ("content_type", json!("text/plain; charset=utf-8")),
            ("size", json!(0)),
            ("multipart", json!(true)),
            ("multipart", json!(false)),
            ("checksum_sha256", json!(SHA256)),
            ("checksum_sha256", json!(null)),
            ("owner", json!("o".repeat(255))),
            ("external_id", json!("file 7")),
            ("external_id", json!(null)),
            (
                "metadata",
                json!({ "note": "two\nlines", "tags": [1, null] }),
            ),
            // 8192 bytes as JSON, but far fewer characters
            ("metadata", json!({ "note": "é".repeat(4090) + "n" })),
        ] {
            let result = request(field, value.clone()).validate();
            assert!(result.is_ok(), "{field} {value}: {result:?}");
        }
    }

    #[test]
    fn names_the_invalid_field() {
        for (field, value) in [
            ("key", json!("")),
            ("key", json!("/a")),
            ("key", json!("a//b")),
            ("key", json!("a/")),
            ("key", json!("a/./b")),
            ("key", json!("../a")),
            ("key", json!("a\0b")),
            ("key", json!("a\u{85}b")),
            ("key", json!("cat.png.outputs/thumbnail.webp")),
            ("key", json!("ann\\cat.png")),
            ("key", json!("k".repeat(901))),
            ("content_type", json!("png")),
            ("content_type", json!("image/png ")),
            ("content_type", json!("image/png\r\nx: y")),
            ("checksum_sha256", json!("abc")),
            ("checksum_sha256", json!(SHA256.trim_end_matches('='))),
            ("checksum_sha256", json!("e3b0c44298fc1c149afbf4c8996fb924")),
            ("owner", json!("")),
            ("owner", json!("ann\0")),
            ("owner", json!("o".repeat(256))),
            ("external_id", json!("")),
            ("external_id", json!("7\n")),
            // 8193 bytes as JSON
            ("metadata", json!({ "note": "é".repeat(4091) })),
        ] {
            let error = request(field, value.clone()).validate().unwrap_err();
            let message = format!("{error:?}");
            assert!(message.contains(&format!("\"{field} must")), "{message}");
            assert_eq!(error.into_response().status(), 422, "{field} {value}");
        }
    }

    #[test]
    fn refuses_an_empty_file_in_parts() {
        let mut request = request("multipart", json!(true));
        request.size = 0;
        let message = format!("{:?}", request.validate().unwrap_err());
        assert!(message.contains("\"size must"), "{message}");
    }

    #[test]
    fn resolves_the_recipe() {
        let recipes = Recipes(vec![
            recipe("avatar", &[], &["web"]),
            recipe("photo", &["image/jpeg", "image/png"], &["web"]),
            recipe("picture", &["image/*"], &["web"]),
        ]);
        for (name, content_type, expected) in [
            (None, "image/png", Ok(Some("photo"))),
            (None, "Image/JPEG; q=1", Ok(Some("photo"))),
            (None, "image/heic", Ok(Some("picture"))),
            (None, "image/svg+xml", Ok(None)),
            (None, "text/plain", Ok(None)),
            (Some("none"), "image/png", Ok(None)),
            (Some("avatar"), "image/png", Ok(Some("avatar"))),
            (Some("photo"), "image/heic", Ok(Some("photo"))),
            (Some("photo"), "image/svg+xml", Err("recipe_not_applicable")),
            (Some("Photo"), "image/png", Err("unknown_recipe")),
        ] {
            let mut request = request("recipe", json!(name));
            request.content_type = content_type.to_owned();
            match (request.resolve_recipe(&recipes), expected) {
                (Ok(resolved), Ok(expected)) => assert_eq!(resolved.as_deref(), expected),
                (Err(error), Err(code)) => assert!(format!("{error:?}").contains(code)),
                (resolved, _) => panic!("{name:?} for {content_type}: {resolved:?}"),
            }
        }
    }

    /// Stored hashes are compared with those of later versions.
    #[test]
    fn keeps_hashes_stable() {
        let plain = request("owner", json!("ann"));
        assert_eq!(
            to_json(&plain),
            r#"{"bucket":"photos","key":"ann/cat.png","content_type":"image/png","size":42,"owner":"ann"}"#
        );
        assert_eq!(
            plain.hash(),
            "2056b16d01555670dfaf4f0fbea5934e518fb0b3b0bbcd7086a5a91b9300779b"
        );
        assert_eq!(request("metadata", json!({})).hash(), plain.hash());
        assert_eq!(request("external_id", json!(null)).hash(), plain.hash());
        assert_eq!(request("recipe", json!(null)).hash(), plain.hash());
        assert_eq!(request("multipart", json!(false)).hash(), plain.hash());
        assert_ne!(request("external_id", json!("7")).hash(), plain.hash());
        assert_ne!(request("recipe", json!("none")).hash(), plain.hash());
        assert_ne!(request("multipart", json!(true)).hash(), plain.hash());
        assert_ne!(request("size", json!(43)).hash(), plain.hash());
    }

    #[test]
    fn hashes_metadata_in_any_order() {
        let hash = |metadata| request("metadata", serde_json::from_str(metadata).unwrap()).hash();
        assert_eq!(
            hash(r#"{"a":{"x":1,"y":2},"b":3}"#),
            hash(r#"{"b": 3, "a": {"y": 2, "x": 1}}"#)
        );
    }

    #[test]
    fn reads_only_usable_idempotency_keys() {
        let read = |value: &str| {
            let value = HeaderValue::from_bytes(value.as_bytes()).unwrap();
            idempotency_key(&HeaderMap::from_iter([(
                "idempotency-key".parse().unwrap(),
                value,
            )]))
        };
        assert_eq!(read("order-7").unwrap(), "order-7");
        assert!(read(&"k".repeat(255)).is_ok());
        for invalid in ["", "a b", "é", &"k".repeat(256)] {
            assert!(read(invalid).is_err(), "{invalid:?}");
        }
        assert!(idempotency_key(&HeaderMap::new()).is_err());
    }

    #[test]
    fn ignores_an_invalid_traceparent() {
        let read = |value: &'static str| {
            let value = HeaderValue::from_static(value);
            traceparent(&HeaderMap::from_iter([(
                "traceparent".parse().unwrap(),
                value,
            )]))
        };
        let valid = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        assert_eq!(read(valid).as_deref(), Some(valid));
        for invalid in [
            "",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
            "00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01",
            "ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
        ] {
            assert_eq!(read(invalid), None, "{invalid:?}");
        }
    }
}

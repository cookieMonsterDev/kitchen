use std::str::FromStr;

use axum::{
    extract::{FromRequestParts, Path},
    http::request::Parts,
};
use serde::de::DeserializeOwned;

use super::error::ApiError;

/// The names in a path, such as `{app}` and `{user}`, with errors in the form of this API.
pub struct Names<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Names<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        // The databases refuse it even in a read, which would look like an outage.
        if parts.uri.path().contains("%00") {
            return Err(ApiError::invalid_request("the path must not have U+0000"));
        }
        let names = Path::<T>::from_request_parts(parts, state).await;
        names
            .map(|Path(names)| Self(names))
            .map_err(|_| ApiError::not_found("the path is not valid UTF-8"))
    }
}

/// Reads an ID of a path. Text that is no ID is not found, like an ID that nobody has.
pub fn parse<T: FromStr>(text: &str, message: &'static str) -> Result<T, ApiError> {
    text.parse().map_err(|_| ApiError::not_found(message))
}

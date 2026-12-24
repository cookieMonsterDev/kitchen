use axum::{
    extract::{FromRequestParts, Path},
    http::request::Parts,
};

use super::error::ApiError;

/// The `{id}` or `{alias}` of a path, with errors in the form of this API.
pub struct Id(pub String);

impl<S: Send + Sync> FromRequestParts<S> for Id {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        match Path::<String>::from_request_parts(parts, state).await {
            // Nothing has such an ID, and PostgreSQL refuses to look for it.
            Ok(Path(id)) if id.contains('\0') => Err(ApiError::not_found("the path has a NUL")),
            Ok(Path(id)) => Ok(Self(id)),
            Err(_) => Err(ApiError::not_found("the path is not valid UTF-8")),
        }
    }
}

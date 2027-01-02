//! Lets web apps use `/v1/client`. A browser asks for each request which origins may read the answer.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::Api;
use crate::model::AppName;

/// The longest time that browsers keep the answer.
const MAX_AGE_SECONDS: HeaderValue = HeaderValue::from_static("7200");

/// Answers the question before a request. It has no token, so any app can be meant.
pub async fn preflight(State(api): State<Arc<Api>>, headers: HeaderMap) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let answer = response.headers_mut();
    allow(&api, headers.get(header::ORIGIN), None, answer);
    if answer.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        for (name, value) in [
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                "GET, POST, PUT, PATCH, DELETE",
            ),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "authorization, content-type",
            ),
        ] {
            answer.insert(name, HeaderValue::from_static(value));
        }
        answer.insert(header::ACCESS_CONTROL_MAX_AGE, MAX_AGE_SECONDS);
    }
    response
}

/// Allows an origin of the app to read the answer. Without an app, those of all apps.
pub fn allow(
    api: &Api,
    origin: Option<&HeaderValue>,
    app: Option<&AppName>,
    answer: &mut HeaderMap,
) {
    answer.append(header::VARY, HeaderValue::from_static("Origin"));
    let Some(origin) = origin else {
        return;
    };
    let is_allowed = origin.to_str().is_ok_and(|origin| {
        let mut apps = api
            .apps
            .iter()
            .filter(|(name, _)| app.is_none_or(|app| app == *name));
        apps.any(|(_, app)| app.client_origins.contains(origin))
    });
    if is_allowed {
        answer.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        let retry_after = HeaderValue::from_static("retry-after");
        answer.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, retry_after);
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, extract::Request};

    use super::*;
    use crate::{
        api::{
            client_tokens::Client,
            testing::{TestAnswer, TestApi},
        },
        config::App,
        testing::APP,
    };

    const PATH: &str = "/v1/client/devices/phone";

    async fn ask(api: &TestApi, method: &str, origin: &str) -> TestAnswer {
        let request = Request::builder().method(method).uri(PATH);
        let request = request.header(header::ORIGIN, origin).body(Body::empty());
        api.send(request.unwrap()).await
    }

    fn allowed(answer: &TestAnswer) -> Option<&HeaderValue> {
        assert_eq!(answer.headers[header::VARY], "Origin");
        answer.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    }

    /// The app `bare` has an origin of its own.
    async fn api() -> TestApi {
        TestApi::with(|config| {
            let mut app = App::bare("bare");
            app.client_origins = ["https://bare.example".into()].into();
            config.apps.insert("bare".into(), app.into());
        })
        .await
    }

    #[tokio::test]
    async fn answers_the_question_of_a_browser_for_origins_of_all_apps() {
        let api = api().await;
        for origin in ["https://shop.example", "https://bare.example"] {
            let answer = ask(&api, "OPTIONS", origin).await;
            assert_eq!(answer.status, StatusCode::NO_CONTENT);
            assert_eq!(allowed(&answer).unwrap(), origin);
            let methods = &answer.headers[header::ACCESS_CONTROL_ALLOW_METHODS];
            assert_eq!(methods, "GET, POST, PUT, PATCH, DELETE");
            let names = &answer.headers[header::ACCESS_CONTROL_ALLOW_HEADERS];
            assert_eq!(names, "authorization, content-type");
        }
        for origin in ["https://evil.example", "http://shop.example", "null"] {
            let answer = ask(&api, "OPTIONS", origin).await;
            assert_eq!(allowed(&answer), None);
            let methods = answer.headers.get(header::ACCESS_CONTROL_ALLOW_METHODS);
            assert_eq!(methods, None);
        }
    }

    #[tokio::test]
    async fn an_app_can_read_why_its_token_is_missing() {
        let api = api().await;
        let answer = ask(&api, "DELETE", "https://shop.example").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert_eq!(allowed(&answer).unwrap(), "https://shop.example");
        let answer = ask(&api, "DELETE", "https://evil.example").await;
        assert_eq!(allowed(&answer), None);
    }

    #[tokio::test]
    async fn only_the_origins_of_the_app_of_the_token_get_an_answer() {
        for (app, is_allowed) in [(APP, true), ("bare", false)] {
            let api = TestApi::for_client(Client {
                app: app.into(),
                user: "ann".into(),
                device: None,
                can_register: true,
                scopes: [super::super::client_tokens::ClientScope::Devices].into(),
            })
            .await;
            let answer = ask(&api, "DELETE", "https://shop.example").await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND);
            assert_eq!(allowed(&answer).is_some(), is_allowed);
        }
    }

    #[tokio::test]
    async fn backends_get_no_such_answer() {
        let api = api().await;
        let request = Request::get("/v1/apps/shop/messages").header(header::ORIGIN, "https://a");
        let answer = api.send(request.body(Body::empty()).unwrap()).await;
        assert!(!answer.headers.contains_key(header::VARY));
    }
}

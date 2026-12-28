use reqwest::{Client, ClientBuilder, redirect::Policy};

/// Starts to build a client that follows no redirects: the headers and the contents of a request are
/// only meant for the host that the app has chosen.
///
/// The app adds its own timeouts, limits of connections and user agent.
pub fn client() -> ClientBuilder {
    Client::builder().redirect(Policy::none())
}

/// Names all causes of an error, but not the URL, which can contain a secret.
pub fn describe(error: reqwest::Error) -> String {
    format!("{:#}", anyhow::Error::new(error.without_url()))
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use tokio::net::TcpListener;

    use super::*;
    use crate::testing::answer_once;

    #[tokio::test]
    async fn follows_no_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // A second request would find nobody there, and fail.
        let head = format!("307 Temporary Redirect\r\nLocation: http://{address}/elsewhere");
        let request = client().build().unwrap().get(format!("http://{address}"));
        let (response, ()) = tokio::join!(request.send(), answer_once(listener, &head));
        assert_eq!(response.unwrap().status(), StatusCode::TEMPORARY_REDIRECT);
    }

    #[tokio::test]
    async fn describes_an_error_without_the_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let request = client().build().unwrap();
        let request = request.get(format!("http://user:hunter2@{address}/path?token=hunter2"));
        let error = request.send().await.unwrap_err();
        assert!(error.to_string().contains("token=hunter2"), "{error}");

        let description = describe(error);
        assert!(description.contains("refused"), "{description}");
        for part in ["hunter2", "http://", "/path"] {
            assert!(!description.contains(part), "{description}");
        }
    }
}

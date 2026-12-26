use axum::http::{HeaderMap, HeaderValue, header::ORIGIN};
use kitchen_config::EnvReader;
use regex::Regex;

const SITE: &str = "sec-fetch-site";

/// The web pages from which browsers may connect.
#[derive(Clone, Debug, Default)]
pub struct AllowedOrigins {
    patterns: Vec<Regex>,
    allows_all: bool,
}

pub fn read(env: &mut EnvReader) -> AllowedOrigins {
    let text = env.optional("ALLOWED_ORIGINS").unwrap_or_default();
    let mut origins = AllowedOrigins::default();
    for pattern in text.split_ascii_whitespace() {
        if pattern == "*" {
            origins.allows_all = true;
            continue;
        }
        let has_only_an_origin = pattern.split_once("://").is_some_and(|(scheme, host)| {
            !scheme.is_empty() && !host.is_empty() && !host.contains(['/', ','])
        });
        let regex = regex::escape(pattern).replace("\\*", "[^/]*");
        match Regex::new(&format!("(?i)^{regex}$")) {
            Ok(regex) if has_only_an_origin => origins.patterns.push(regex),
            _ => env.problem(
                "ALLOWED_ORIGINS",
                "must contain origins such as https://example.com or https://*.example.com, \
                 with spaces between them",
            ),
        }
    }
    origins
}

impl AllowedOrigins {
    /// Whether a browser that sent these headers may connect. Browsers send the cookies of the
    /// user even when the page belongs to somebody else. Other clients have no origin.
    pub fn allow(&self, headers: &HeaderMap) -> bool {
        let site = headers.get(SITE).map(HeaderValue::as_bytes);
        if self.allows_all || site == Some(b"same-origin") {
            return true;
        }
        let Some(origin) = headers.get(ORIGIN) else {
            // A link or an image on the page of somebody else.
            return !matches!(site, Some(b"cross-site" | b"same-site"));
        };
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        self.patterns.iter().any(|pattern| pattern.is_match(origin))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::env_of;

    fn load(text: &str) -> (AllowedOrigins, Vec<String>) {
        let mut env = env_of(&[("ALLOWED_ORIGINS", text)]);
        let origins = read(&mut env);
        (origins, env.finish().0)
    }

    fn allows(origins: &str, headers: &[(&'static str, &'static str)]) -> bool {
        let headers = headers.iter().map(|(name, value)| {
            let name = name.parse().unwrap();
            (name, HeaderValue::from_static(value))
        });
        load(origins).0.allow(&headers.collect())
    }

    #[test]
    fn allows_the_listed_origins() {
        let origins = "https://example.com  https://*.example.org http://localhost:3000";
        for (origin, is_allowed) in [
            ("https://example.com", true),
            ("HTTPS://Example.com", true),
            ("https://app.example.org", true),
            ("https://a.b.example.org", true),
            ("http://localhost:3000", true),
            ("http://localhost:3001", false),
            ("http://example.com", false),
            ("https://example.com.evil.net", false),
            ("https://exampleXcom", false),
            ("https://app.example.com", false),
            ("https://evil.net/.example.org", false),
            ("null", false),
            ("", false),
        ] {
            assert_eq!(
                allows(origins, &[("origin", origin)]),
                is_allowed,
                "{origin}"
            );
            assert!(!allows("", &[("origin", origin)]), "{origin}");
            assert!(allows("*", &[("origin", origin)]), "{origin}");
        }
    }

    #[test]
    fn allows_the_page_of_the_server_itself() {
        let origin = ("origin", "https://example.com");
        assert!(allows("", &[origin, ("sec-fetch-site", "same-origin")]));
        assert!(!allows("", &[origin, ("sec-fetch-site", "same-site")]));
    }

    #[test]
    fn without_an_origin_only_requests_from_other_sites_are_refused() {
        for (site, is_allowed) in [
            ("none", true),
            ("same-origin", true),
            ("same-site", false),
            ("cross-site", false),
        ] {
            assert_eq!(
                allows("", &[("sec-fetch-site", site)]),
                is_allowed,
                "{site}"
            );
            assert!(allows("*", &[("sec-fetch-site", site)]), "{site}");
        }
        assert!(allows("", &[]));
    }

    #[test]
    fn refuses_what_is_not_an_origin() {
        for text in [
            "example.com",
            "https://",
            "https://example.com/",
            "://a",
            "https://a.com, https://b.com",
        ] {
            assert_eq!(load(text).1.len(), 1, "{text}");
        }
        assert!(load("https://a.com https://*.b.com:8443 *").1.is_empty());
    }
}

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use axum::http::{HeaderMap, HeaderName, HeaderValue};

use crate::config::EndpointSettings;

/// Shared, because every question gets a clone.
type Headers = Arc<[(HeaderName, HeaderValue)]>;

/// The most that the headers of a client may take together. Some HTTP servers refuse a request with
/// 8 KB of headers or 100 of them, and this server needs some for its own. The backend could then
/// answer nothing about the client.
const MAX_BYTES: usize = 6 * 1024;
const MAX_COUNT: usize = 50;

/// The headers of a client that the backend needs. The two kinds are never mixed up: a proxy in
/// front of the server can vouch for a header of the request, but not for one in `connect`.
///
/// It cannot be printed, because cookies and tokens are secrets.
#[derive(Clone, Default)]
pub struct ClientHeaders {
    /// Those of the HTTP request with which the client came.
    of_request: Headers,
    /// Those in `connect`, where the client can claim anything.
    claimed: Headers,
}

impl ClientHeaders {
    /// Takes the headers with one of the names from the request with which a client comes.
    pub fn of_request(request: &HeaderMap, names: &HashSet<HeaderName>) -> Self {
        let headers = names.iter().flat_map(|name| {
            let values = request.get_all(name).iter();
            values.filter_map(move |value| Some((name.clone(), copy(value.as_bytes())?)))
        });
        Self {
            of_request: share(headers),
            claimed: Headers::default(),
        }
    }

    /// Whether the client may add these headers in `connect`.
    pub fn have_room_for(&self, headers: &BTreeMap<String, String>) -> bool {
        let of_request = self.of_request.iter();
        let of_request = of_request.map(|(name, value)| name.as_str().len() + value.len());
        let claimed = headers.iter().map(|(name, value)| name.len() + value.len());
        self.of_request.len() + headers.len() <= MAX_COUNT
            && of_request.chain(claimed).sum::<usize>() <= MAX_BYTES
    }

    /// Takes one header with each of the names from `connect`. Those that HTTP does not allow, for
    /// example because of a line break, are left out.
    pub fn claim(&mut self, headers: &BTreeMap<String, String>, names: &HashSet<HeaderName>) {
        let headers = names.iter().filter_map(|name| {
            let mut headers = headers.iter();
            let (_, value) = headers.find(|(key, _)| key.eq_ignore_ascii_case(name.as_str()))?;
            Some((name.clone(), copy(value.as_bytes())?))
        });
        self.claimed = share(headers);
    }

    /// Drops the headers of the request without one of the names.
    pub fn retain_of_request(&mut self, names: &HashSet<HeaderName>) {
        let headers = self.of_request.iter();
        let headers = headers.filter(|(name, _)| names.contains(name));
        self.of_request = share(headers.cloned());
    }

    /// Adds what the endpoint may see to the headers of a request to it. A claimed header
    /// replaces what is there, and one of the request replaces both.
    pub fn pass_on(&self, settings: &EndpointSettings, headers: &mut HeaderMap) {
        for (source, names) in [
            (&self.claimed, &settings.forward_claimed_headers),
            (&self.of_request, &settings.forward_headers),
        ] {
            let allowed = source.iter().filter(|(name, _)| names.contains(name));
            for (name, _) in allowed.clone() {
                headers.remove(name);
            }
            // Keeps all values of a name.
            headers.extend(allowed.cloned());
        }
    }
}

/// Allocates nothing without headers, as most clients have none that the backend needs. Collecting
/// into an `Arc` always does.
fn share(headers: impl Iterator<Item = (HeaderName, HeaderValue)>) -> Headers {
    let headers: Vec<_> = headers.collect();
    if headers.is_empty() {
        return Headers::default();
    }
    headers.into()
}

/// A value of a request shares its memory with the whole head of the request, which would then
/// stay as long as the connection.
fn copy(value: &[u8]) -> Option<HeaderValue> {
    HeaderValue::from_bytes(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&'static str]) -> HashSet<HeaderName> {
        names
            .iter()
            .map(|name| HeaderName::from_static(name))
            .collect()
    }

    fn settings(forwarded: &[&'static str], claimed: &[&'static str]) -> EndpointSettings {
        let settings: EndpointSettings = toml::from_str("url = \"http://a\"").unwrap();
        EndpointSettings {
            forward_headers: names(forwarded),
            forward_claimed_headers: names(claimed),
            ..settings
        }
    }

    fn request(headers: &[(&'static str, &'static str)]) -> HeaderMap {
        headers
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    fn claims(headers: &[(&str, &str)]) -> BTreeMap<String, String> {
        headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_client_cannot_claim_a_header_of_its_request() {
        let settings = settings(&["x-user-id", "cookie"], &["authorization"]);
        let mut client = ClientHeaders::of_request(&HeaderMap::new(), &settings.forward_headers);
        let claimed = [("X-User-Id", "admin"), ("authorization", "Bearer 1")];
        // The names of one endpoint must not open the way for those of another.
        client.claim(&claims(&claimed), &names(&["x-user-id", "authorization"]));

        let mut headers = HeaderMap::new();
        client.pass_on(&settings, &mut headers);
        assert_eq!(headers, request(&[("authorization", "Bearer 1")]));
    }

    #[test]
    fn a_header_of_the_request_wins_over_a_claimed_one_and_both_over_a_static_one() {
        let both = settings(&["x-a", "x-b", "x-c"], &["x-a", "x-b", "x-c"]);
        let of_request = request(&[("x-a", "request 1"), ("x-a", "request 2")]);
        let mut client = ClientHeaders::of_request(&of_request, &both.forward_headers);
        let claimed = [("x-a", "claimed"), ("X-B", "claimed")];
        client.claim(&claims(&claimed), &both.forward_claimed_headers);

        let fixed = [("x-a", "static"), ("x-b", "static"), ("x-c", "static")];
        let mut headers = request(&fixed);
        client.pass_on(&both, &mut headers);
        let expected = [
            ("x-a", "request 1"),
            ("x-a", "request 2"),
            ("x-b", "claimed"),
            ("x-c", "static"),
        ];
        assert_eq!(headers, request(&expected));
    }

    #[test]
    fn leaves_out_what_is_not_wanted_or_not_allowed() {
        let wanted = names(&["x-a", "x-b"]);
        let mut client = ClientHeaders::default();
        let claimed = [("x-a", "1\r\nx-c: 2"), ("x b", "1"), ("x-c", "1")];
        client.claim(&claims(&claimed), &wanted);
        assert!(client.claimed.is_empty());

        client.claim(&claims(&[("X-B", "é"), ("x-b", "2")]), &wanted);
        let [(name, value)] = &client.claimed[..] else {
            panic!("there is one value for each name");
        };
        assert_eq!((name.as_str(), value.as_bytes()), ("x-b", "é".as_bytes()));
    }

    #[test]
    fn does_not_keep_the_memory_of_the_request() {
        let request = request(&[("x-a", "1")]);
        let client = ClientHeaders::of_request(&request, &names(&["x-a"]));
        let kept = client.of_request[0].1.as_bytes().as_ptr();
        assert_ne!(kept, request["x-a"].as_bytes().as_ptr());
    }
}

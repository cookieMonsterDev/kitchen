//! What the lists of all providers have in common.

/// What a provider lists on one page. See [`super::KeyPage`].
pub struct Listing {
    pub keys: Vec<String>,
    pub next: Option<String>,
}

/// Whether a request for this key would reach another one: in a URL, `a/../b` becomes `b`.
pub fn has_dot_segment(key: &str) -> bool {
    key.split('/').any(|segment| matches!(segment, "." | ".."))
}

/// Replaces the escapes of XML in a text. Returns `None` when one is unknown.
pub fn unescape(text: &str) -> Option<String> {
    let mut parts = text.split('&');
    let mut plain = parts.next()?.to_owned();
    for part in parts {
        let (escape, rest) = part.split_once(';')?;
        plain.push(match escape {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = escape.strip_prefix('#')?;
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => number.parse(),
                };
                char::from_u32(code.ok()?)?
            }
        });
        plain.push_str(rest);
    }
    Some(plain)
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{super::signing::encode_path, *};

    #[test]
    fn finds_keys_that_become_others_in_a_url() {
        for (key, expected) in [
            ("a/../b", true),
            ("a/./b", true),
            ("a/..", true),
            ("a/..b/.c", false),
            ("a/%2e%2e/b", false),
            ("a//b", false),
        ] {
            assert_eq!(has_dot_segment(key), expected, "{key}");
            let path = encode_path(&format!("/files/{key}"));
            let url = Url::parse(&format!("http://bucket{path}")).unwrap();
            assert_eq!(url.path() != path, expected, "{key}");
        }
    }

    #[test]
    fn replaces_the_escapes_of_xml() {
        let text = "a&amp;lt;&lt;b&gt;&quot;&apos;&#38;&#x1F373;&#xa;é";
        assert_eq!(unescape(text).unwrap(), "a&lt;<b>\"'&\u{1F373}\né");
        for unknown in ["a&b", "&nbsp;", "&#x110000;", "&#;"] {
            assert_eq!(unescape(unknown), None, "{unknown}");
        }
    }
}

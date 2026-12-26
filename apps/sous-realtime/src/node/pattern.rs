//! Patterns for the names of channels, with the syntax of <https://github.com/gobwas/glob>, which
//! Centrifugo uses: `*`, `?`, `[abc]`, `[a-z]`, `[!a]`, `{one,two}` and `\` before a character that
//! means itself.

use std::str::Chars;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Chooses channels by their names. An empty one fits all.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelPattern {
    text: String,
    regex: Option<Regex>,
}

impl ChannelPattern {
    pub fn fits(&self, channel: &str) -> bool {
        let regex = self.regex.as_ref();
        regex.is_none_or(|regex| regex.is_match(channel))
    }
}

impl TryFrom<String> for ChannelPattern {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let regex = match text.as_str() {
            "" => None,
            pattern => Some(compile(pattern).ok_or("invalid pattern")?),
        };
        Ok(Self { text, regex })
    }
}

impl From<ChannelPattern> for String {
    fn from(pattern: ChannelPattern) -> Self {
        pattern.text
    }
}

/// Returns an expression that matches the same names. `None` when the pattern is invalid.
fn compile(pattern: &str) -> Option<Regex> {
    let mut regex = String::from("^(?s:");
    let mut open_groups = 0;
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        match character {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '[' => push_class(&mut regex, &mut characters)?,
            '{' => {
                open_groups += 1;
                regex.push_str("(?:");
            }
            ',' if open_groups > 0 => regex.push('|'),
            '}' if open_groups > 0 => {
                open_groups -= 1;
                regex.push(')');
            }
            '\\' => push_literal(&mut regex, characters.next()?),
            _ => push_literal(&mut regex, character),
        }
    }
    regex.push_str(")$");
    // An expression with an open group is invalid too.
    Regex::new(&regex).ok()
}

/// Reads the rest of a class, up to its closing bracket.
fn push_class(regex: &mut String, characters: &mut Chars) -> Option<()> {
    regex.push('[');
    let mut is_start = true;
    loop {
        match characters.next()? {
            ']' => break,
            '!' if is_start => regex.push('^'),
            '-' if !is_start => regex.push('-'),
            '\\' => push_literal(regex, characters.next()?),
            character => push_literal(regex, character),
        }
        is_start = false;
    }
    regex.push(']');
    Some(())
}

fn push_literal(regex: &mut String, character: char) {
    regex.push_str(&regex::escape(character.encode_utf8(&mut [0; 4])));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected names are the answers of Centrifugo 6.10.6.
    #[test]
    fn matches_the_names_that_centrifugo_does() {
        let names = [
            "A", "[q]", "chat-1", "hist:x", "news", "pres:x", "x/y", "x/y/z",
        ];
        for (pattern, expected) in [
            ("*", &names[..]),
            ("**", &names),
            ("n*", &["news"]),
            ("news", &["news"]),
            ("NEWS", &[]),
            ("new", &[]),
            ("*:*", &["hist:x", "pres:x"]),
            ("x/*", &["x/y", "x/y/z"]),
            ("x/*/z", &["x/y/z"]),
            ("x{/y,}*", &["x/y", "x/y/z"]),
            ("?", &["A"]),
            ("n?ws", &["news"]),
            ("[a-n]*", &["chat-1", "hist:x", "news"]),
            ("[!a-m]*", &["A", "[q]", "news", "pres:x", "x/y", "x/y/z"]),
            ("[^n]*", &["news"]),
            ("[nc]*", &["chat-1", "news"]),
            ("{news,hist:*}", &["hist:x", "news"]),
            ("{n,{c,A}}*", &["A", "chat-1", "news"]),
            ("{,n}ews", &["news"]),
            (r"\[q\]", &["[q]"]),
            ("a}", &[]),
            ("]", &[]),
        ] {
            let regex = compile(pattern).unwrap();
            let found = names.into_iter().filter(|name| regex.is_match(name));
            assert_eq!(found.collect::<Vec<_>>(), expected, "{pattern}");
        }
    }

    #[test]
    fn characters_of_expressions_mean_themselves() {
        for (pattern, name, other) in [
            ("a.b", "a.b", "a-b"),
            ("a+", "a+", "aa"),
            ("(a|b)", "(a|b)", "a"),
            ("^a$", "^a$", "a"),
            ("a,b", "a,b", "a"),
            ("[.&&~]", "&", "a"),
            (r"[\]]", "]", r"\"),
            (r"\*", "*", "a"),
            ("a*b", "a\nb", "a\nb\n"),
        ] {
            let regex = compile(pattern).unwrap();
            assert!(regex.is_match(name), "{pattern}");
            assert!(!regex.is_match(other), "{pattern}");
        }
    }

    #[test]
    fn refuses_invalid_patterns() {
        for pattern in [
            "[", "{", "{a", "[]", "[!]", "[a", "[a-", "[z-a]", r"a\", r"[\",
        ] {
            assert!(compile(pattern).is_none(), "{pattern}");
        }
        assert!(compile(&"{a,".repeat(10_000)).is_none());
    }
}

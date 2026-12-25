//! Reads `SOUS_REALTIME_*` variables and collects every problem, so one failed start
//! reports all of them. Any value may be a misplaced secret, so problems name the
//! variable and quote nothing that it holds, except the names of keys and namespaces.

use std::{collections::BTreeMap, ffi::OsString, fmt::Display, fs, str::FromStr};

use serde::de::DeserializeOwned;

pub const PREFIX: &str = "SOUS_REALTIME_";
const FILE_SUFFIX: &str = "_FILE";

pub struct EnvReader {
    variables: BTreeMap<String, String>,
    problems: Vec<String>,
}

impl EnvReader {
    /// Takes the variables that carry [`PREFIX`] and ignores the rest.
    pub fn new(variables: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        let mut reader = Self {
            variables: BTreeMap::new(),
            problems: Vec::new(),
        };
        for (name, value) in variables {
            let Some(name) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
                continue;
            };
            match value.into_string() {
                Ok(value) => {
                    reader.variables.insert(name.to_owned(), value);
                }
                Err(_) => reader.problem(name, "is not valid UTF-8"),
            }
        }
        reader
    }

    /// Variables without [`PREFIX`], for tests.
    #[cfg(test)]
    pub fn of(variables: &[(&str, &str)]) -> Self {
        let variables = variables.iter();
        Self::new(variables.map(|(name, value)| (format!("{PREFIX}{name}").into(), value.into())))
    }

    /// Returns the value of `name`, or the contents of the file named by `name_FILE`.
    /// An empty value counts as unset.
    pub fn optional(&mut self, name: &str) -> Option<String> {
        let value = self.take(name);
        let path = self.take(&format!("{name}{FILE_SUFFIX}"));
        match (value, path) {
            (Some(_), Some(_)) => {
                self.problem(
                    name,
                    format!("is set together with {PREFIX}{name}{FILE_SUFFIX}"),
                );
                None
            }
            (Some(value), None) => Some(value),
            (None, Some(path)) => match fs::read_to_string(&path) {
                Ok(contents) => Some(contents.trim().to_owned()).filter(|text| !text.is_empty()),
                Err(error) => {
                    self.problem(
                        &format!("{name}{FILE_SUFFIX}"),
                        format!("cannot be read: {error}"),
                    );
                    None
                }
            },
            (None, None) => None,
        }
    }

    /// Parses `name`, falling back to `default` when it is unset or invalid. An invalid
    /// value is also recorded as a problem.
    pub fn parsed<T>(&mut self, name: &str, default: T) -> T
    where
        T: FromStr<Err: Display>,
    {
        self.optional_parsed(name).unwrap_or(default)
    }

    /// Like [`Self::parsed`], without a default.
    pub fn optional_parsed<T>(&mut self, name: &str) -> Option<T>
    where
        T: FromStr<Err: Display>,
    {
        self.optional(name)?
            .parse()
            .map_err(|error| self.problem(name, format!("is invalid: {error}")))
            .ok()
    }

    /// Parses `name` as a TOML document when it is set.
    pub fn optional_toml<T: DeserializeOwned>(&mut self, name: &str) -> Option<T> {
        let text = self.optional(name)?;
        toml::from_str(&text)
            .map_err(|error| {
                let start = error.span().map_or(0, |span| span.start);
                let line = text[..start].matches('\n').count() + 1;
                let hint = safe_hint(error.message())
                    .unwrap_or_else(|| "is not valid TOML for this setting".to_owned());
                self.problem(name, format!("line {line}: {hint}"));
            })
            .ok()
    }

    pub fn problem(&mut self, name: &str, message: impl Display) {
        self.problems.push(format!("{PREFIX}{name} {message}"));
    }

    /// Returns the problems found and the names of variables nobody asked for.
    pub fn finish(self) -> (Vec<String>, Vec<String>) {
        let unknown = self
            .variables
            .into_keys()
            .map(|name| format!("{PREFIX}{name}"))
            .collect();
        (self.problems, unknown)
    }

    fn take(&mut self, name: &str) -> Option<String> {
        self.variables
            .remove(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }
}

/// Takes the part of an error of Serde that comes from the types of this app. The rest can quote
/// the value or the name that it is about.
pub fn safe_hint(message: &str) -> Option<String> {
    if message.starts_with("missing field ") {
        return Some(message.to_owned());
    }
    let (_, expected) = message.rsplit_once(", expected ")?;
    // The names of types help nobody who does not know Rust.
    let expected = match expected {
        "u8" | "u16" | "u32" | "u64" | "usize" => "a whole number that is not negative",
        "a nonzero u32" | "a nonzero u64" | "a nonzero usize" => "a whole number above zero",
        expected => expected,
    };
    Some(format!("expected {expected}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_secret_from_a_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(&file, "from-file\n").unwrap();
        let mut env = EnvReader::of(&[("TOKEN_FILE", file.path().to_str().unwrap())]);

        assert_eq!(env.optional("TOKEN").as_deref(), Some("from-file"));
        assert_eq!(env.finish(), (vec![], vec![]));
    }

    #[test]
    fn rejects_a_value_given_twice() {
        let mut env = EnvReader::of(&[("TOKEN", "a"), ("TOKEN_FILE", "/b")]);
        env.optional("TOKEN");
        assert_eq!(
            env.finish().0,
            ["SOUS_REALTIME_TOKEN is set together with SOUS_REALTIME_TOKEN_FILE"]
        );
    }

    #[test]
    fn collects_every_problem() {
        let mut env = EnvReader::of(&[("COUNT", "many"), ("KEY_FILE", "/does/not/exist")]);
        assert_eq!(env.parsed("COUNT", 3_u32), 3);
        env.optional("KEY");

        let (problems, _) = env.finish();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("SOUS_REALTIME_COUNT is invalid"));
        assert!(problems[1].starts_with("SOUS_REALTIME_KEY_FILE cannot be read"));
    }

    #[test]
    fn explains_a_toml_error_without_the_value() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Entry {
            digest: String,
            size: Option<u8>,
        }
        for (toml, hint) in [
            ("a = 'hunter2'", "line 1: expected struct Entry"),
            ("a = 'x, expected hunter2'", "line 1: expected struct Entry"),
            ("[a]\nhunter2 = 1", "line 2: expected `digest` or `size`"),
            (
                "[a]\ndigest = ''\nsize = 'hunter2'",
                "line 3: expected a whole number",
            ),
            ("[a]", "line 1: missing field `digest`"),
            ("[a]\nhunter2", "line 2: "),
            ("a = hunter2", "line 1: "),
            ("[a]\ndigest = 'hunter2", "line 2: "),
        ] {
            let mut env = EnvReader::of(&[("ENTRIES", toml)]);
            let entries = env.optional_toml::<BTreeMap<String, Entry>>("ENTRIES");
            assert!(entries.is_none(), "{toml}");
            let problem = env.finish().0.concat();
            let expected = format!("SOUS_REALTIME_ENTRIES {hint}");
            assert!(problem.starts_with(&expected), "{toml}: {problem}");
            assert!(!problem.contains("hunter2"), "{toml}: {problem}");
        }
    }

    #[test]
    fn reports_unknown_variables() {
        let (_, unknown) = EnvReader::of(&[("TYPO", "1")]).finish();
        assert_eq!(unknown, ["SOUS_REALTIME_TYPO"]);
    }
}

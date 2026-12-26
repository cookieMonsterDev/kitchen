//! Reads `SOUS_FILES_*` variables and collects every problem, so one failed start
//! reports all of them. Any value may be a misplaced secret, so problems name the
//! variable and quote nothing that it holds, except the names of buckets, keys, recipes and
//! jobs.

use std::{collections::BTreeMap, ffi::OsString, fmt::Display, fs, str::FromStr};

use serde::de::{DeserializeOwned, Error};

pub const PREFIX: &str = "SOUS_FILES_";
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

    /// Returns the value of `name`, or the contents of the file named by `name_FILE`.
    /// An empty value counts as unset.
    pub fn optional(&mut self, name: &str) -> Option<String> {
        let value = self.take(name);
        let path = self.take(&format!("{name}{FILE_SUFFIX}"));
        match (value, path) {
            (Some(_), Some(_)) => {
                self.problem(name, format!("is set together with {name}{FILE_SUFFIX}"));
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

    pub fn required(&mut self, name: &str) -> String {
        let problems_before = self.problems.len();
        self.optional(name).unwrap_or_else(|| {
            if self.problems.len() == problems_before {
                self.problem(name, "is required");
            }
            String::new()
        })
    }

    /// Parses `name`, falling back to `default` when it is unset or invalid. An invalid
    /// value is also recorded as a problem.
    pub fn parsed<T>(&mut self, name: &str, default: T) -> T
    where
        T: FromStr<Err: Display>,
    {
        let Some(text) = self.optional(name) else {
            return default;
        };
        text.parse().unwrap_or_else(|error| {
            self.problem(name, format!("is invalid: {error}"));
            default
        })
    }

    /// Parses `name` as a TOML document.
    pub fn toml<T: DeserializeOwned>(&mut self, name: &str) -> Option<T> {
        let text = self.required(name);
        if text.is_empty() {
            return None;
        }
        self.parse_toml(name, &text)
    }

    /// Parses `name` as a TOML document when it is set.
    pub fn optional_toml<T: DeserializeOwned>(&mut self, name: &str) -> Option<T> {
        let text = self.optional(name)?;
        self.parse_toml(name, &text)
    }

    fn parse_toml<T: DeserializeOwned>(&mut self, name: &str, text: &str) -> Option<T> {
        toml::from_str(text)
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

/// An error of a deserializer, in the only form that [`safe_hint`] shows to the user.
pub fn expected<E: Error>(what: &str) -> E {
    E::custom(format_args!("invalid, expected {what}"))
}

/// Takes the part of an error of the TOML library that comes from the types of this app. The rest
/// can quote the value or the name that it is about. The errors of this app's own deserializers must
/// quote nothing, because a value can contain `, expected ` too. See [`expected`].
fn safe_hint(message: &str) -> Option<String> {
    if message == "duplicate key" || message.starts_with("missing field ") {
        return Some(message.to_owned());
    }
    let expected = match message {
        "wanted string or table" => "a string",
        message => message.rsplit_once(", expected ")?.1,
    };
    // The names of types help nobody who does not know Rust.
    let expected = match expected {
        // The TOML library expects nothing when it refuses a number such as `010`.
        "nothing" => return None,
        // It says this about every value without quotes that is no number or boolean.
        "literal string" => "a valid value, with quotes if it is a string",
        "u32" => "a whole number from 0 to 4294967295",
        "a nonzero u32" => "a whole number from 1 to 4294967295",
        "u64" => "a whole number from 0 to 18446744073709551615",
        "a sequence" => "a list",
        "string or map" | "variant identifier" => "a string",
        expected if expected.starts_with("struct ") => "a table",
        expected => expected,
    };
    Some(format!("expected {expected}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(variables: &[(&str, &str)]) -> EnvReader {
        EnvReader::new(
            variables
                .iter()
                .map(|(name, value)| (format!("{PREFIX}{name}").into(), value.into())),
        )
    }

    #[test]
    fn reads_a_secret_from_a_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(&file, "from-file\n").unwrap();
        let mut env = reader(&[("TOKEN_FILE", file.path().to_str().unwrap())]);

        assert_eq!(env.required("TOKEN"), "from-file");
        assert_eq!(env.finish(), (vec![], vec![]));
    }

    #[test]
    fn rejects_a_value_given_twice() {
        let mut env = reader(&[("TOKEN", "a"), ("TOKEN_FILE", "/b")]);
        env.required("TOKEN");
        assert_eq!(
            env.finish().0,
            ["SOUS_FILES_TOKEN is set together with TOKEN_FILE"]
        );
    }

    #[test]
    fn collects_every_problem() {
        let mut env = reader(&[("COUNT", "many"), ("KEY_FILE", "/does/not/exist")]);
        assert_eq!(env.parsed("COUNT", 3_u32), 3);
        env.required("KEY");
        env.required("MISSING");

        let (problems, _) = env.finish();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].starts_with("SOUS_FILES_COUNT is invalid"));
        assert!(problems[1].starts_with("SOUS_FILES_KEY_FILE cannot be read"));
        assert_eq!(problems[2], "SOUS_FILES_MISSING is required");
    }

    #[test]
    fn reports_unknown_variables() {
        let (_, unknown) = reader(&[("TYPO", "1")]).finish();
        assert_eq!(unknown, ["SOUS_FILES_TYPO"]);
    }
}

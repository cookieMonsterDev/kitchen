use std::{collections::BTreeMap, ffi::OsString, fmt::Display, fs, str::FromStr};

use serde::de::DeserializeOwned;

use crate::safe_hint;

const FILE_SUFFIX: &str = "_FILE";

/// Reads the variables of one app and collects every problem, so that one failed start reports all of
/// them. Names are without the prefix of the app.
pub struct EnvReader {
    prefix: &'static str,
    variables: BTreeMap<String, String>,
    problems: Vec<String>,
}

impl EnvReader {
    /// Takes the variables that start with the prefix, such as `SOUS_FILES_`, and ignores the rest.
    pub fn new(
        prefix: &'static str,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Self {
        let mut reader = Self {
            prefix,
            variables: BTreeMap::new(),
            problems: Vec::new(),
        };
        for (name, value) in variables {
            let Some(name) = name.to_str().and_then(|name| name.strip_prefix(prefix)) else {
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
                let file = format!("{}{name}{FILE_SUFFIX}", self.prefix);
                self.problem(name, format!("is set together with {file}"));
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

    /// Like [`Self::toml`], with the default when it is not set. `None` always means a problem.
    pub fn toml_or_default<T: DeserializeOwned + Default>(&mut self, name: &str) -> Option<T> {
        let problems_before = self.problems.len();
        match self.optional_toml(name) {
            None if self.problems.len() == problems_before => Some(T::default()),
            document => document,
        }
    }

    fn parse_toml<T: DeserializeOwned>(&mut self, name: &str, text: &str) -> Option<T> {
        toml::from_str(text)
            .map_err(|error| {
                let start = error.span().map_or(0, |span| span.start);
                let line = text[..start].matches('\n').count() + 1;
                let hint = safe_hint(error.message(), "a table")
                    .unwrap_or_else(|| "is not valid TOML for this setting".to_owned());
                self.problem(name, format!("line {line}: {hint}"));
            })
            .ok()
    }

    /// Records the problem of a value that was read, if it has one.
    pub fn resolved<T>(&mut self, name: &str, result: Result<T, String>) -> Option<T> {
        result.map_err(|problem| self.problem(name, problem)).ok()
    }

    /// Records a problem, which must not quote the value.
    pub fn problem(&mut self, name: &str, message: impl Display) {
        self.problems
            .push(format!("{}{name} {message}", self.prefix));
    }

    /// Returns the problems found and the names of variables nobody asked for.
    pub fn finish(self) -> (Vec<String>, Vec<String>) {
        let unknown = self
            .variables
            .into_keys()
            .map(|name| format!("{}{name}", self.prefix))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(variables: &[(&str, &str)]) -> EnvReader {
        let variables = variables.iter();
        EnvReader::new(
            "APP_",
            variables.map(|(name, value)| (format!("APP_{name}").into(), value.into())),
        )
    }

    #[test]
    fn reads_a_secret_from_a_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(&file, "from-file\n").unwrap();
        for read in [
            |env: &mut EnvReader| env.required("TOKEN"),
            |env: &mut EnvReader| env.optional("TOKEN").unwrap(),
        ] {
            let mut env = reader(&[("TOKEN_FILE", file.path().to_str().unwrap())]);
            assert_eq!(read(&mut env), "from-file");
            assert_eq!(env.finish(), (vec![], vec![]));
        }
    }

    #[test]
    fn rejects_a_value_given_twice() {
        for read in [
            |env: &mut EnvReader| drop(env.required("TOKEN")),
            |env: &mut EnvReader| drop(env.optional("TOKEN")),
        ] {
            let mut env = reader(&[("TOKEN", "a"), ("TOKEN_FILE", "/b")]);
            read(&mut env);
            assert_eq!(
                env.finish().0,
                ["APP_TOKEN is set together with APP_TOKEN_FILE"]
            );
        }
    }

    #[test]
    fn collects_every_problem() {
        let mut env = reader(&[
            ("COUNT", "many"),
            ("LIMIT", "many"),
            ("KEY_FILE", "/does/not/exist"),
        ]);
        assert_eq!(env.parsed("COUNT", 3_u32), 3);
        assert_eq!(env.optional_parsed::<u32>("LIMIT"), None);
        env.required("KEY");
        env.required("MISSING");
        assert_eq!(env.optional("UNSET"), None);
        assert_eq!(
            env.toml_or_default("UNSET"),
            Some(BTreeMap::<String, u32>::new())
        );

        let (problems, _) = env.finish();
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].starts_with("APP_COUNT is invalid"));
        assert!(problems[1].starts_with("APP_LIMIT is invalid"));
        assert!(problems[2].starts_with("APP_KEY_FILE cannot be read"));
        assert_eq!(problems[3], "APP_MISSING is required");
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
            ("a = 'hunter2'", "line 1: expected a table"),
            ("a = 'x, expected hunter2'", "line 1: expected a table"),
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
            for read in [
                EnvReader::optional_toml,
                EnvReader::toml,
                EnvReader::toml_or_default,
            ] {
                let mut env = reader(&[("ENTRIES", toml)]);
                let entries: Option<BTreeMap<String, Entry>> = read(&mut env, "ENTRIES");
                assert!(entries.is_none(), "{toml}");
                let problem = env.finish().0.concat();
                let expected = format!("APP_ENTRIES {hint}");
                assert!(problem.starts_with(&expected), "{toml}: {problem}");
                assert!(!problem.contains("hunter2"), "{toml}: {problem}");
            }
        }
    }

    #[test]
    fn ignores_the_variables_of_others_and_reports_unknown_ones() {
        let variables = [("APP_TYPO", "1"), ("OTHER_NAME", "1"), ("PATH", "/bin")];
        let variables = variables.map(|(name, value)| (name.into(), value.into()));
        let (problems, unknown) = EnvReader::new("APP_", variables).finish();
        assert_eq!(problems, [""; 0]);
        assert_eq!(unknown, ["APP_TYPO"]);
    }
}

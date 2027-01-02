//! Secrets in the tables of an app, which are there or in a file that the table names.

use std::fs;

use kitchen_config::Secret;

/// The secret of `name`, or the contents of the file that `name_file` names. `None` when neither is
/// set. The error names the field, but shows neither the secret nor the text of the file.
pub fn read(
    name: &str,
    value: Option<Secret>,
    file: Option<&str>,
) -> Result<Option<Secret>, String> {
    let path = match (value, file) {
        (Some(_), Some(_)) => {
            return Err(format!("{name} and {name}_file cannot be used together"));
        }
        (value, None) => return Ok(value),
        (None, Some(path)) => path,
    };
    let text =
        fs::read_to_string(path).map_err(|error| format!("{name}_file cannot be read: {error}"))?;
    match text.trim() {
        "" => Err(format!("{name}_file names an empty file")),
        text => Ok(Some(Secret::new(text))),
    }
}

/// Like [`read`], for a secret that has to be there.
pub fn required(name: &str, value: Option<Secret>, file: Option<&str>) -> Result<Secret, String> {
    read(name, value, file)?.ok_or_else(|| format!("{name} or {name}_file is required"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_secret_from_the_table_or_a_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(&file, "hunter2\n").unwrap();
        let path = file.path().to_str();
        let secret = |result: Result<Option<Secret>, String>| {
            let secret = result.unwrap();
            secret.map(|secret| secret.expose().to_owned())
        };
        let found = read("key", Some(Secret::new("hunter2")), None);
        assert_eq!(secret(found).as_deref(), Some("hunter2"));
        assert_eq!(secret(read("key", None, path)).as_deref(), Some("hunter2"));
        assert_eq!(secret(read("key", None, None)), None);
    }

    #[test]
    fn explains_what_is_wrong_without_showing_it() {
        let empty = tempfile::NamedTempFile::new().unwrap();
        let secret = || Some(Secret::new("hunter2"));
        for (value, file, expected) in [
            (None, None, "key or key_file is required"),
            (
                secret(),
                Some("/hunter2"),
                "key and key_file cannot be used together",
            ),
            (None, Some("/hunter2"), "key_file cannot be read: "),
            (None, empty.path().to_str(), "key_file names an empty file"),
        ] {
            let problem = required("key", value, file).unwrap_err();
            assert!(problem.starts_with(expected), "{problem}");
            assert!(!problem.contains("hunter2"), "{problem}");
        }
    }
}

use serde::de::Error;

/// An error of a deserializer, in the only form that [`safe_hint`] shows to the user.
pub fn expected<E: Error>(what: &str) -> E {
    E::custom(format_args!("invalid, expected {what}"))
}

/// Takes the part of an error of Serde or of the TOML library that comes from the types of the app.
/// The rest can quote the value or the name that it is about. `object` is what the format calls a
/// struct, such as `a table`.
///
/// The errors of an app's own deserializers must quote nothing, because a value can contain
/// `, expected ` too. See [`expected`].
///
/// Do not use it for types that combine `#[serde(flatten)]` with `deny_unknown_fields`. For these,
/// Serde ends its message with the unknown name, which can contain `, expected ` as well.
pub fn safe_hint(message: &str, object: &str) -> Option<String> {
    if message == "duplicate key" || message.starts_with("missing field ") {
        return Some(message.to_owned());
    }
    if quotes_without_expecting(message) {
        return None;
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
        "a sequence" => "a list",
        "string or map" | "variant identifier" => "a string",
        "a map" => object,
        expected if expected.starts_with("struct ") => object,
        expected => match whole_numbers(expected) {
            Some(numbers) => return Some(format!("expected {numbers}")),
            None => expected,
        },
    };
    Some(format!("expected {expected}"))
}

/// Whether the error quotes a name and says nothing about what was expected after it. The name could
/// contain `, expected ` itself.
fn quotes_without_expecting(message: &str) -> bool {
    message.starts_with("unexpected keys in table: ")
        || message.starts_with("expected table key ")
        || message.ends_with(", there are no fields")
        || message.ends_with(", there are no variants")
}

/// The numbers that belong to an integer type, by the name that Serde has for it.
fn whole_numbers(name: &str) -> Option<String> {
    let (min, name) = match name.strip_prefix("a nonzero ") {
        Some(name) => (1, name),
        None => (0, name),
    };
    let max = match name {
        "u8" => u8::MAX.into(),
        "u16" => u16::MAX.into(),
        "u32" => u32::MAX.into(),
        "u64" => u64::MAX,
        "usize" => usize::MAX as u64,
        _ => return None,
    };
    Some(format!("a whole number from {min} to {max}"))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fmt::Debug,
        num::{NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroUsize},
    };

    use serde::{Deserialize, de::DeserializeOwned};

    use super::*;

    fn hint<T: DeserializeOwned + Debug>(toml: &str) -> Option<String> {
        let error = toml::from_str::<BTreeMap<String, T>>(toml).unwrap_err();
        safe_hint(error.message(), "a table")
    }

    #[test]
    fn explains_an_error_without_the_value() {
        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Format {
            Avif,
            Webp,
        }

        #[derive(Debug, Deserialize)]
        #[serde(tag = "kind", rename_all = "lowercase")]
        #[allow(dead_code)]
        enum Job {
            Convert { format: Format },
        }

        let quotes = "expected a valid value, with quotes if it is a string";
        for (toml, hint, expected) in [
            ("[a]\n[a]", hint::<Job> as fn(&str) -> _, "duplicate key"),
            ("a = {}", hint::<Job>, "missing field `kind`"),
            ("a.kind = 7", hint::<Job>, "expected a string"),
            (
                "a = { kind = 'convert', format = 7 }",
                hint::<Job>,
                "expected a string",
            ),
            ("a = 7", hint::<Format>, "expected a string"),
            ("a = 'hunter2'", hint::<Format>, "expected `avif` or `webp`"),
            (
                "a = { hunter2 = 1 }",
                hint::<Format>,
                "expected `avif` or `webp`",
            ),
            ("a = 'hunter2'", hint::<Vec<String>>, "expected a list"),
            (
                "a = [{ hunter2 = 1 }]",
                hint::<Vec<String>>,
                "expected a string",
            ),
            ("a = 'hunter2'", hint::<bool>, "expected a boolean"),
            ("a = hunter2", hint::<String>, quotes),
            ("a = 5GB", hint::<u64>, quotes),
            ("a = yes", hint::<bool>, quotes),
            ("a = 'hunter2", hint::<String>, "expected `'`"),
            ("hunter2", hint::<String>, "expected `=`"),
        ] {
            assert_eq!(hint(toml).as_deref(), Some(expected), "{toml}");
        }
        for toml in ["a = 010", "a = 1__0", "[a]\nhunter2 = 1\nhunter2.b = 2"] {
            assert_eq!(hint::<u64>(toml), None, "{toml}");
        }
    }

    #[test]
    fn describes_the_numbers_of_a_type() {
        fn check<T: DeserializeOwned + Debug>(min: u8, max: u64) {
            for value in ["'x, expected hunter2'", "-1", "[]"] {
                let expected = format!("expected a whole number from {min} to {max}");
                assert_eq!(hint::<T>(&format!("a = {value}")), Some(expected));
            }
        }
        check::<u8>(0, u8::MAX.into());
        check::<u16>(0, u16::MAX.into());
        check::<u32>(0, u32::MAX.into());
        check::<u64>(0, u64::MAX);
        check::<usize>(0, usize::MAX as u64);
        check::<NonZeroU8>(1, u8::MAX.into());
        check::<NonZeroU16>(1, u16::MAX.into());
        check::<NonZeroU32>(1, u32::MAX.into());
        check::<NonZeroU64>(1, u64::MAX);
        check::<NonZeroUsize>(1, usize::MAX as u64);
    }

    #[test]
    fn hides_names_after_which_nothing_is_expected() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Empty {}

        #[derive(Debug, Deserialize)]
        enum Nothing {}

        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        enum Shape {
            Point { x: u8 },
            Pair(u8, u8),
        }

        let name = "'x, expected hunter2'";
        for hint in [
            hint::<Empty>(&format!("[a]\n{name} = 1")),
            hint::<Nothing>(&format!("a = {name}")),
            hint::<Shape>(&format!("a.Point = {{ x = 1, {name} = 1 }}")),
            hint::<Shape>(&format!("a.Pair = {{ 0 = 1, {name} = 1 }}")),
        ] {
            assert_eq!(hint, None);
        }
        assert_eq!(
            hint::<Shape>(&format!("a = {name}")).unwrap(),
            "expected `Point` or `Pair`"
        );
    }

    #[test]
    fn calls_a_struct_what_the_format_calls_it() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Entry {
            size: u8,
        }
        type Map = BTreeMap<String, u8>;

        let toml = "a = 'x, expected hunter2'";
        assert_eq!(hint::<Entry>(toml).unwrap(), "expected a table");
        assert_eq!(hint::<Map>(toml).unwrap(), "expected a table");
        for error in [
            serde_json::from_str::<Entry>("\"hunter2\"").unwrap_err(),
            serde_json::from_str::<Map>("\"hunter2\"").unwrap_err(),
        ] {
            let message = error.to_string();
            let (message, _) = message.rsplit_once(" at line ").unwrap();
            assert_eq!(
                safe_hint(message, "an object").unwrap(),
                "expected an object"
            );
        }
    }

    #[test]
    fn shows_the_errors_of_an_app() {
        let error: serde_json::Error = expected("a duration such as 30s");
        assert_eq!(
            safe_hint(&error.to_string(), "an object").unwrap(),
            "expected a duration such as 30s"
        );
    }
}

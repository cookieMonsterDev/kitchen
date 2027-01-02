//! Message templates, variable validation, rendering and language selection (Phase 3A).
//!
//! Only `{{ name }}` placeholders exist: no conditions, no loops, no HTML escaping and no
//! re-expansion of literal `{{` inside substituted values.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use serde_json::{Value, value::RawValue};

use crate::{
    api::error::ApiError,
    message::{Content, Texts},
};

/// Maximum template name length in bytes.
pub const MAX_TEMPLATE_NAME_BYTES: usize = 64;

/// Maximum number of languages in one template.
pub const MAX_LANGUAGES: usize = 50;

/// Maximum number of distinct variables across all languages of a template.
pub const MAX_VARIABLES: usize = 64;

/// Maximum variable name length in bytes.
pub const MAX_VARIABLE_NAME_BYTES: usize = 64;

/// Maximum length of a single text field (`title`, `subtitle` or `text`) in a template.
pub const MAX_TEMPLATE_TEXT_BYTES: usize = 4096;

/// Maximum length of a single variable value when rendering.
pub const MAX_VARIABLE_VALUE_BYTES: usize = 4096;

/// Maximum BCP 47 language tag length in bytes.
const MAX_LANGUAGE_BYTES: usize = 35;

/// Localized texts of a template, keyed by BCP 47 language tag.
pub type Languages = BTreeMap<Box<str>, Texts>;

/// Borrowed texts for a single language variant ready for provider payload serialization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResolvedTexts<'a> {
    pub title: Option<&'a str>,
    pub subtitle: Option<&'a str>,
    pub text: Option<&'a str>,
}

/// Validates a BCP 47 language tag such as `en` or `de-CH`.
pub fn is_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    !tag.as_bytes().contains(&0)
        && tag.len() <= MAX_LANGUAGE_BYTES
        && (2..=3).contains(&primary.len())
        && primary.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

/// Validates a template name.
pub fn check_template_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty() || name.len() > MAX_TEMPLATE_NAME_BYTES {
        return Err(ApiError::invalid_request(format!(
            "template must have 1 to {MAX_TEMPLATE_NAME_BYTES} bytes"
        )));
    }
    check_text("template", name)
}

fn check_text(field: &str, text: &str) -> Result<(), ApiError> {
    if text.as_bytes().contains(&0) {
        return Err(ApiError::invalid_request(format!(
            "{field} must not have U+0000"
        )));
    }
    Ok(())
}

/// Validates all languages, texts and `{{ name }}` placeholders of a template, and returns the
/// sorted, deduplicated list of variable names referenced across all languages.
pub fn check_languages(
    languages: &Languages,
    fallback_language: &str,
) -> Result<Vec<Box<str>>, ApiError> {
    if languages.is_empty() || languages.len() > MAX_LANGUAGES {
        return Err(ApiError::invalid_request(format!(
            "languages must have 1 to {MAX_LANGUAGES} entries"
        )));
    }
    let mut seen_lower = BTreeSet::new();
    let mut has_fallback = false;
    let mut variables = BTreeSet::new();
    for (tag, texts) in languages {
        if !is_language_tag(tag) {
            return Err(ApiError::invalid_request(
                "languages keys must be language tags such as `en` or `de-CH`",
            ));
        }
        if !seen_lower.insert(tag.to_ascii_lowercase()) {
            return Err(ApiError::invalid_request(
                "languages has the same language tag twice",
            ));
        }
        if tag.eq_ignore_ascii_case(fallback_language) {
            has_fallback = true;
        }
        check_texts(texts, &mut variables)?;
        if variables.len() > MAX_VARIABLES {
            return Err(ApiError::invalid_request(format!(
                "a template can have at most {MAX_VARIABLES} distinct variables"
            )));
        }
    }
    if !has_fallback {
        return Err(ApiError::invalid_request(format!(
            "languages must include the fallback language `{fallback_language}`"
        )));
    }
    Ok(variables.into_iter().collect())
}

/// Extracts the sorted, deduplicated variable names from an already-validated template.
pub fn extract_variables(languages: &Languages) -> Vec<Box<str>> {
    let mut variables = BTreeSet::new();
    for texts in languages.values() {
        for field in [&texts.title, &texts.subtitle, &texts.text]
            .into_iter()
            .flatten()
        {
            let _ = scan_placeholders(field, &mut variables);
        }
    }
    variables.into_iter().collect()
}

/// Parses and validates the `variables` object of a template render or message request.
/// Values must be JSON strings or finite JSON numbers.
pub fn parse_variables(raw: Option<&RawValue>) -> Result<BTreeMap<Box<str>, Box<str>>, ApiError> {
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    let VarEntries(entries) = serde_json::from_str::<VarEntries<'_>>(raw.get()).map_err(|_| {
        ApiError::invalid_request("variables must be an object whose values are strings or numbers")
    })?;
    if entries.len() > MAX_VARIABLES {
        return Err(ApiError::invalid_request(format!(
            "variables can have at most {MAX_VARIABLES} entries"
        )));
    }
    let mut parsed = BTreeMap::new();
    for (name, value) in entries {
        if !is_variable_name(&name) {
            return Err(ApiError::invalid_request(
                "variable names must have 1 to 64 ASCII letters, digits or underscores",
            ));
        }
        let formatted = format_variable_value(value)?;
        if parsed.insert(name.into_boxed_str(), formatted).is_some() {
            return Err(ApiError::invalid_request("variables has a key twice"));
        }
    }
    Ok(parsed)
}

/// Bounded JSON map entries for `variables`, preserving duplicate keys for validation.
struct VarEntries<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for VarEntries<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VarVisitor;

        impl<'de> Visitor<'de> for VarVisitor {
            type Value = VarEntries<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while entries.len() <= MAX_VARIABLES {
                    let Some((name, value)) = map.next_entry::<String, &'de RawValue>()? else {
                        return Ok(VarEntries(entries));
                    };
                    entries.push((name, value));
                }
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(VarEntries(entries))
            }
        }

        deserializer.deserialize_map(VarVisitor)
    }
}

/// Renders all languages of a template into `translations`, returning the rendered map and the
/// canonical fallback language key present in it.
pub fn render_all(
    languages: &Languages,
    expected_variables: &[Box<str>],
    variables: &BTreeMap<Box<str>, Box<str>>,
    fallback_language: &str,
) -> Result<(Languages, Box<str>), ApiError> {
    check_supplied_variables(expected_variables, variables)?;
    let mut rendered = BTreeMap::new();
    for (tag, texts) in languages {
        let out = render_texts(texts, variables)?;
        rendered.insert(tag.clone(), out);
    }
    let fallback = resolve_key(&rendered, None, Some(fallback_language))
        .unwrap_or(fallback_language)
        .into();
    Ok((rendered, fallback))
}

/// Renders one language of a template for preview, applying the same language fallback chain as
/// sending (`de-CH` -> `de` -> fallback).
pub fn render_one(
    languages: &Languages,
    expected_variables: &[Box<str>],
    variables: &BTreeMap<Box<str>, Box<str>>,
    requested_language: Option<&str>,
    fallback_language: &str,
) -> Result<(Box<str>, Texts), ApiError> {
    if let Some(language) = requested_language
        && !is_language_tag(language)
    {
        return Err(ApiError::invalid_request(
            "language must be a language tag such as `en` or `de-CH`",
        ));
    }
    check_supplied_variables(expected_variables, variables)?;
    let matched = resolve_key(languages, requested_language, Some(fallback_language))
        .ok_or_else(|| ApiError::invalid_request("template has no languages"))?;
    let texts = render_texts(&languages[matched], variables)?;
    Ok((matched.into(), texts))
}

/// Returns the canonical language key in `content.extras.translations` for `device_language`, or
/// `None` when the message has no translations.
///
/// Resolving to the matched key in `translations` lets all devices that fall back to the same
/// language share one prepared provider payload.
pub fn match_language<'a>(content: &'a Content, device_language: Option<&str>) -> Option<&'a str> {
    let extras = content.extras.as_deref()?;
    if extras.translations.is_empty() {
        return None;
    }
    resolve_key(
        &extras.translations,
        device_language,
        extras.fallback_language.as_deref(),
    )
}

/// Returns the title, subtitle and body text for a language variant. For plain messages without
/// translations this borrows directly from `content` with zero overhead.
pub fn resolve_texts<'a>(content: &'a Content, language: Option<&str>) -> ResolvedTexts<'a> {
    if let Some(extras) = content.extras.as_deref()
        && !extras.translations.is_empty()
        && let Some(key) = resolve_key(
            &extras.translations,
            language,
            extras.fallback_language.as_deref(),
        )
        && let Some(texts) = extras.translations.get(key)
    {
        return ResolvedTexts {
            title: texts.title.as_deref(),
            subtitle: texts.subtitle.as_deref(),
            text: texts.text.as_deref(),
        };
    }
    ResolvedTexts {
        title: content.title.as_deref(),
        subtitle: content.subtitle.as_deref(),
        text: content.text.as_deref(),
    }
}

/// Language resolution order: exact match (ASCII case-insensitive), progressively shorter BCP 47
/// subtag prefixes (`de-CH` -> `de`), then `fallback_language` (exact and subtag), then the first
/// available language.
fn resolve_key<'a>(
    languages: &'a BTreeMap<Box<str>, Texts>,
    requested: Option<&str>,
    fallback: Option<&str>,
) -> Option<&'a str> {
    if let Some(tag) = requested
        && let Some(found) = lookup_with_subtags(languages, tag)
    {
        return Some(found);
    }
    if let Some(tag) = fallback
        && let Some(found) = lookup_with_subtags(languages, tag)
    {
        return Some(found);
    }
    languages.keys().next().map(Box::as_ref)
}

fn lookup_with_subtags<'a>(languages: &'a BTreeMap<Box<str>, Texts>, tag: &str) -> Option<&'a str> {
    let mut current = tag;
    loop {
        if let Some((key, _)) = languages.get_key_value(current) {
            return Some(key);
        }
        if let Some((key, _)) = languages
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(current))
        {
            return Some(key);
        }
        match current.rsplit_once('-') {
            Some((prefix, _)) => current = prefix,
            None => return None,
        }
    }
}

fn check_texts(texts: &Texts, variables: &mut BTreeSet<Box<str>>) -> Result<(), ApiError> {
    let fields = [
        ("title", texts.title.as_deref()),
        ("subtitle", texts.subtitle.as_deref()),
        ("text", texts.text.as_deref()),
    ];
    let mut has_any = false;
    for (name, value) in fields {
        let Some(value) = value else { continue };
        check_text(name, value)?;
        if value.len() > MAX_TEMPLATE_TEXT_BYTES {
            return Err(ApiError::invalid_request(format!(
                "{name} can have at most {MAX_TEMPLATE_TEXT_BYTES} bytes"
            )));
        }
        if !value.is_empty() {
            has_any = true;
            scan_placeholders(value, variables)?;
        }
    }
    if !has_any {
        return Err(ApiError::invalid_request(
            "each language needs a non-empty title, subtitle or text",
        ));
    }
    Ok(())
}

fn scan_placeholders(text: &str, variables: &mut BTreeSet<Box<str>>) -> Result<(), ApiError> {
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(ApiError::invalid_request(
                "template has an unclosed `{{` placeholder",
            ));
        };
        let raw_name = &after_open[..close];
        let name = raw_name.trim_matches(|ch: char| ch == ' ' || ch == '\t');
        if !is_variable_name(name) {
            return Err(ApiError::invalid_request(
                "placeholders only allow simple variable names like `{{ name }}`",
            ));
        }
        variables.insert(name.into());
        rest = &after_open[close + 2..];
    }
    Ok(())
}

fn is_variable_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=MAX_VARIABLE_NAME_BYTES).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn format_variable_value(raw: &RawValue) -> Result<Box<str>, ApiError> {
    let value: Value = serde_json::from_str(raw.get()).map_err(|_| {
        ApiError::invalid_request("variables must be an object whose values are strings or numbers")
    })?;
    let formatted = match value {
        Value::String(text) => {
            check_text("variables", &text)?;
            text
        }
        Value::Number(number) => number.to_string(),
        _ => {
            return Err(ApiError::invalid_request(
                "variables values must be strings or numbers",
            ));
        }
    };
    if formatted.len() > MAX_VARIABLE_VALUE_BYTES {
        return Err(ApiError::invalid_request(format!(
            "each variable value can have at most {MAX_VARIABLE_VALUE_BYTES} bytes"
        )));
    }
    Ok(formatted.into())
}

fn check_supplied_variables(
    expected: &[Box<str>],
    supplied: &BTreeMap<Box<str>, Box<str>>,
) -> Result<(), ApiError> {
    for required in expected {
        if !supplied.contains_key(required) {
            return Err(ApiError::missing_variable(format!(
                "missing required template variable `{required}`"
            )));
        }
    }
    for given in supplied.keys() {
        if !expected.iter().any(|name| name == given) {
            return Err(ApiError::invalid_request(
                "variables contains a variable that this template does not use",
            ));
        }
    }
    Ok(())
}

fn render_texts(
    texts: &Texts,
    variables: &BTreeMap<Box<str>, Box<str>>,
) -> Result<Texts, ApiError> {
    let title = texts
        .title
        .as_deref()
        .map(|text| substitute(text, variables));
    let subtitle = texts
        .subtitle
        .as_deref()
        .map(|text| substitute(text, variables));
    let text = texts
        .text
        .as_deref()
        .map(|text| substitute(text, variables));
    let all_empty = [&title, &subtitle, &text]
        .into_iter()
        .flatten()
        .all(|field| field.is_empty());
    if all_empty {
        return Err(ApiError::invalid_request(
            "rendered template text must not be empty",
        ));
    }
    Ok(Texts {
        title: title.map(Into::into),
        subtitle: subtitle.map(Into::into),
        text: text.map(Into::into),
    })
}

/// Single-pass replacement of `{{ name }}`: literal `{{` inside substituted values is never
/// re-expanded.
fn substitute(template: &str, variables: &BTreeMap<Box<str>, Box<str>>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = after_open[..close].trim_matches(|ch: char| ch == ' ' || ch == '\t');
        if let Some(value) = variables.get(name) {
            out.push_str(value);
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::message::Extras;

    fn texts(title: Option<&str>, subtitle: Option<&str>, text: Option<&str>) -> Texts {
        Texts {
            title: title.map(Into::into),
            subtitle: subtitle.map(Into::into),
            text: text.map(Into::into),
        }
    }

    fn vars(value: Value) -> BTreeMap<Box<str>, Box<str>> {
        let raw = RawValue::from_string(value.to_string()).unwrap();
        parse_variables(Some(&raw)).unwrap()
    }

    fn sample_languages() -> Languages {
        BTreeMap::from([
            (
                "en".into(),
                texts(
                    Some("Order {{ order_id }}"),
                    Some("Shop {{ shop }}"),
                    Some("Total: {{ amount }} CHF"),
                ),
            ),
            (
                "de".into(),
                texts(
                    Some("Bestellung {{ order_id }}"),
                    None,
                    Some("Summe: {{ amount }} CHF bei {{ shop }}"),
                ),
            ),
        ])
    }

    #[test]
    fn extracts_sorted_variables_and_renders_all_languages() {
        let langs = sample_languages();
        let variables = check_languages(&langs, "en").unwrap();
        assert_eq!(
            variables,
            vec!["amount".into(), "order_id".into(), "shop".into()]
        );

        let supplied = vars(json!({ "order_id": "1042", "amount": 49.5, "shop": "Kitchen" }));
        let (rendered, fallback) = render_all(&langs, &variables, &supplied, "en").unwrap();
        assert_eq!(&*fallback, "en");
        assert_eq!(rendered["en"].title.as_deref(), Some("Order 1042"));
        assert_eq!(rendered["en"].subtitle.as_deref(), Some("Shop Kitchen"));
        assert_eq!(rendered["en"].text.as_deref(), Some("Total: 49.5 CHF"));
        assert_eq!(rendered["de"].title.as_deref(), Some("Bestellung 1042"));
        assert_eq!(
            rendered["de"].text.as_deref(),
            Some("Summe: 49.5 CHF bei Kitchen")
        );
    }

    #[test]
    fn values_containing_braces_are_never_re_expanded() {
        let langs = BTreeMap::from([(
            "en".into(),
            texts(Some("Hi {{ a }}"), None, Some("Second {{ b }}")),
        )]);
        let variables = check_languages(&langs, "en").unwrap();
        let supplied = vars(json!({
            "a": "{{ b }} and {{ a }}",
            "b": "<b>not escaped</b> {{ a }}",
        }));
        let (rendered, _) = render_all(&langs, &variables, &supplied, "en").unwrap();
        assert_eq!(
            rendered["en"].title.as_deref(),
            Some("Hi {{ b }} and {{ a }}")
        );
        assert_eq!(
            rendered["en"].text.as_deref(),
            Some("Second <b>not escaped</b> {{ a }}")
        );
    }

    #[test]
    fn rejects_missing_and_unknown_variables() {
        let langs = sample_languages();
        let variables = check_languages(&langs, "en").unwrap();

        let missing = vars(json!({ "order_id": "1", "amount": 10 }));
        let error = render_all(&langs, &variables, &missing, "en").unwrap_err();
        assert_eq!((error.status(), error.code()), (422, "missing_variable"));
        assert!(error.message().contains("shop"), "{}", error.message());

        let unknown = vars(json!({
            "order_id": "1",
            "amount": 10,
            "shop": "A",
            "secret_extra": "hunter2",
        }));
        let error = render_all(&langs, &variables, &unknown, "en").unwrap_err();
        assert_eq!((error.status(), error.code()), (422, "invalid_request"));
        assert!(!error.message().contains("secret_extra"));
        assert!(!error.message().contains("hunter2"));
    }

    #[test]
    fn rejects_conditions_loops_unclosed_and_bad_values() {
        for bad in [
            "{{#if x}}hi{{/if}}",
            "{{ if x }}",
            "{{ name | upper }}",
            "{{ }}",
            "{{ 123 }}",
            "Hello {{ unclosed",
            "{{ a {{ b }} }}",
        ] {
            let langs = BTreeMap::from([("en".into(), texts(Some(bad), None, None))]);
            let error = check_languages(&langs, "en").unwrap_err();
            assert_eq!(error.status(), 422, "{bad}");
        }

        for bad_vars in [
            json!({ "x": true }),
            json!({ "x": null }),
            json!({ "x": ["a"] }),
            json!({ "x": { "a": "b" } }),
            json!({ "x": "a\0b" }),
        ] {
            let raw = RawValue::from_string(bad_vars.to_string()).unwrap();
            assert_eq!(parse_variables(Some(&raw)).unwrap_err().status(), 422);
        }
    }

    #[test]
    fn enforces_50_language_and_64_variable_limits() {
        // 50 languages OK, 51 refused.
        let make_langs = |count: usize| -> Languages {
            let mut map = BTreeMap::new();
            map.insert("en".into(), texts(Some("Hello"), None, None));
            for i in 1..count {
                let tag = format!("en-r{i:02}");
                map.insert(tag.into(), texts(Some("Hello"), None, None));
            }
            map
        };
        assert!(check_languages(&make_langs(50), "en").is_ok());
        assert_eq!(
            check_languages(&make_langs(51), "en").unwrap_err().status(),
            422
        );

        // 64 variables OK, 65 refused.
        let make_vars = |count: usize| -> Languages {
            let body: String = (0..count).map(|i| format!("{{{{ v{i} }}}} ")).collect();
            BTreeMap::from([("en".into(), texts(Some(&body), None, None))])
        };
        assert_eq!(check_languages(&make_vars(64), "en").unwrap().len(), 64);
        assert_eq!(
            check_languages(&make_vars(65), "en").unwrap_err().status(),
            422
        );
    }

    #[test]
    fn resolves_language_fallback_chain() {
        let content = Content {
            extras: Some(Box::new(Extras {
                translations: BTreeMap::from([
                    ("en".into(), texts(Some("Hello"), None, None)),
                    ("de".into(), texts(Some("Hallo"), None, None)),
                    ("de-AT".into(), texts(Some("Servus"), None, None)),
                ]),
                fallback_language: Some("en".into()),
                ..Extras::default()
            })),
            ..Content::default()
        };

        assert_eq!(match_language(&content, Some("de-AT")), Some("de-AT"));
        assert_eq!(match_language(&content, Some("de-at")), Some("de-AT"));
        assert_eq!(resolve_texts(&content, Some("de-AT")).title, Some("Servus"));

        assert_eq!(match_language(&content, Some("de-CH")), Some("de"));
        assert_eq!(resolve_texts(&content, Some("de-CH")).title, Some("Hallo"));

        assert_eq!(match_language(&content, Some("fr-FR")), Some("en"));
        assert_eq!(match_language(&content, None), Some("en"));
        assert_eq!(resolve_texts(&content, Some("fr")).title, Some("Hello"));
    }

    #[test]
    fn requires_fallback_language_and_rejects_duplicate_case_tags() {
        let missing_fallback = BTreeMap::from([("de".into(), texts(Some("Hallo"), None, None))]);
        let error = check_languages(&missing_fallback, "en").unwrap_err();
        assert!(error.message().contains("fallback language `en`"));

        let duplicate_case = BTreeMap::from([
            ("en".into(), texts(Some("Hello"), None, None)),
            ("EN".into(), texts(Some("Hi"), None, None)),
        ]);
        assert_eq!(
            check_languages(&duplicate_case, "en").unwrap_err().status(),
            422
        );
    }
}

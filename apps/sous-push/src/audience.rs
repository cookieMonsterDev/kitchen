//! Audience filter language, validation limits, pure Rust evaluator, and local-time zone sets.

use std::fmt::{self, Display, Formatter};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Number, Value};

use crate::model::{Millis, Platform};

/// Maximum nesting depth of a filter expression (a single leaf condition has depth 1).
pub const MAX_FILTER_DEPTH: usize = 5;

/// Maximum number of leaf conditions across an entire filter tree.
pub const MAX_FILTER_CONDITIONS: usize = 50;

/// Maximum number of values in an attribute `in` list or a `language` list.
pub const MAX_LIST_VALUES: usize = 50;

/// Maximum number of days for activity filters (~10 years).
pub const MAX_ACTIVITY_DAYS: u32 = 3_650;

const MAX_LANGUAGE_BYTES: usize = 35;
const MAX_VERSION_BYTES: usize = 64;
const MAX_ATTRIBUTE_NAME_CHARS: usize = 64;
const MAX_ATTRIBUTE_CHARS: usize = 256;
const DAY_MS: Millis = 86_400_000;

/// Why a filter expression was rejected. Messages never quote caller values.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidFilter(String);

impl InvalidFilter {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Device fields evaluated by a [`Filter`].
#[derive(Clone, Copy, Debug)]
pub struct FilterDevice<'a> {
    pub platform: Platform,
    pub language: Option<&'a str>,
    pub app_version: Option<&'a str>,
    pub version_number: Option<i64>,
    pub registered_at: Millis,
    pub attributes: Option<&'a Map<String, Value>>,
}

impl<'a> FilterDevice<'a> {
    /// Computes the sortable version number from `version_number`, or from `app_version` when not
    /// precomputed.
    fn resolved_version(&self) -> Option<i64> {
        self.version_number
            .or_else(|| self.app_version.and_then(version_number))
    }
}

/// A validated segment or campaign audience filter evaluated in Rust.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    root: Node,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    All(Vec<Node>),
    Any(Vec<Node>),
    Not(Box<Node>),
    Platform(Vec<Platform>),
    Language(LanguageMatch),
    AppVersion(VersionBounds),
    ActiveWithinDays(u32),
    InactiveForDays(u32),
    Attribute { name: Box<str>, op: AttributeOp },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LanguageMatch {
    One(Box<str>),
    Many(Vec<Box<str>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VersionBounds {
    at_least: Option<(Box<str>, i64)>,
    at_most: Option<(Box<str>, i64)>,
    above: Option<(Box<str>, i64)>,
    below: Option<(Box<str>, i64)>,
    is: Option<(Box<str>, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttributeOp {
    Is(Scalar),
    In(Vec<Scalar>),
    Exists(bool),
    Range {
        at_least: Option<Number>,
        at_most: Option<Number>,
        above: Option<Number>,
        below: Option<Number>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scalar {
    Bool(bool),
    Number(Number),
    Text(Box<str>),
}

impl Filter {
    /// Parses and validates a filter from a JSON value.
    pub fn parse(value: &Value) -> Result<Self, InvalidFilter> {
        let mut conditions = 0;
        let root = parse_node(value, 1, &mut conditions)?;
        Ok(Self { root })
    }

    /// Parses and validates a filter from a JSON text.
    pub fn from_json(text: &str) -> Result<Self, InvalidFilter> {
        let value: Value = serde_json::from_str(text)
            .map_err(|_| InvalidFilter::new("filter must be valid JSON"))?;
        Self::parse(&value)
    }

    /// Whether a condition reads the attributes of a device.
    pub fn uses_attributes(&self) -> bool {
        self.root
            .has(&|node| matches!(node, Node::Attribute { .. }))
    }

    /// Whether a condition reads when a device registered last.
    pub fn uses_activity(&self) -> bool {
        let is_about_it =
            |node: &Node| matches!(node, Node::ActiveWithinDays(_) | Node::InactiveForDays(_));
        self.root.has(&is_about_it)
    }

    /// Evaluates the filter on one registered device at wall-clock time `now`.
    pub fn matches(&self, device: &FilterDevice<'_>, now: Millis) -> bool {
        eval_node(&self.root, device, now)
    }

    /// Converts the validated filter back to its canonical JSON representation.
    pub fn to_value(&self) -> Value {
        node_to_value(&self.root)
    }
}

impl Serialize for Filter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Filter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl Node {
    /// Whether this is about a condition of the tree.
    fn has(&self, is_it: &impl Fn(&Self) -> bool) -> bool {
        match self {
            Self::All(children) | Self::Any(children) => {
                children.iter().any(|child| child.has(is_it))
            }
            Self::Not(child) => child.has(is_it),
            condition => is_it(condition),
        }
    }
}

fn parse_node(value: &Value, depth: usize, conditions: &mut usize) -> Result<Node, InvalidFilter> {
    if depth > MAX_FILTER_DEPTH {
        return Err(InvalidFilter::new(format!(
            "filter nesting depth can be at most {MAX_FILTER_DEPTH}"
        )));
    }
    let Some(map) = value.as_object() else {
        return Err(InvalidFilter::new("filter condition must be an object"));
    };
    if map.is_empty() {
        return Err(InvalidFilter::new("filter condition must not be empty"));
    }

    // Attribute conditions have `attribute` plus one or more operator fields.
    if map.contains_key("attribute") {
        count_condition(conditions)?;
        return parse_attribute(map);
    }

    if map.len() != 1 {
        return Err(InvalidFilter::new(
            "filter condition must have one of `all`, `any`, `not`, `platform`, `language`, \
             `app_version`, `active_within_days`, `inactive_for_days` or `attribute`",
        ));
    }

    let (key, val) = map.iter().next().expect("checked non-empty");
    match key.as_str() {
        "all" => Ok(Node::All(parse_children("all", val, depth, conditions)?)),
        "any" => Ok(Node::Any(parse_children("any", val, depth, conditions)?)),
        "not" => Ok(Node::Not(Box::new(parse_node(val, depth + 1, conditions)?))),
        "platform" => {
            count_condition(conditions)?;
            Ok(Node::Platform(parse_platforms(val)?))
        }
        "language" => {
            count_condition(conditions)?;
            Ok(Node::Language(parse_language(val)?))
        }
        "app_version" => {
            count_condition(conditions)?;
            Ok(Node::AppVersion(parse_version_bounds(val)?))
        }
        "active_within_days" => {
            count_condition(conditions)?;
            Ok(Node::ActiveWithinDays(parse_days(
                "active_within_days",
                val,
            )?))
        }
        "inactive_for_days" => {
            count_condition(conditions)?;
            Ok(Node::InactiveForDays(parse_days("inactive_for_days", val)?))
        }
        _ => Err(InvalidFilter::new(
            "filter condition must be one of `all`, `any`, `not`, `platform`, `language`, \
             `app_version`, `active_within_days`, `inactive_for_days` or `attribute`",
        )),
    }
}

fn count_condition(conditions: &mut usize) -> Result<(), InvalidFilter> {
    *conditions += 1;
    if *conditions > MAX_FILTER_CONDITIONS {
        return Err(InvalidFilter::new(format!(
            "filter can have at most {MAX_FILTER_CONDITIONS} conditions"
        )));
    }
    Ok(())
}

fn parse_children(
    kind: &str,
    value: &Value,
    depth: usize,
    conditions: &mut usize,
) -> Result<Vec<Node>, InvalidFilter> {
    let Some(items) = value.as_array() else {
        return Err(InvalidFilter::new(format!("{kind} must be a list")));
    };
    if items.is_empty() {
        return Err(InvalidFilter::new(format!(
            "{kind} must have at least one condition"
        )));
    }
    if items.len() > MAX_FILTER_CONDITIONS {
        return Err(InvalidFilter::new(format!(
            "filter can have at most {MAX_FILTER_CONDITIONS} conditions"
        )));
    }
    items
        .iter()
        .map(|item| parse_node(item, depth + 1, conditions))
        .collect()
}

fn parse_platforms(value: &Value) -> Result<Vec<Platform>, InvalidFilter> {
    let Some(items) = value.as_array() else {
        return Err(InvalidFilter::new(
            "platform must be a non-empty list of platform names",
        ));
    };
    if items.is_empty() || items.len() > Platform::ALL.len() * 2 {
        return Err(InvalidFilter::new(
            "platform must be a non-empty list of platform names",
        ));
    }
    let mut platforms = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(InvalidFilter::new("platform entries must be strings"));
        };
        let platform: Platform = name.parse().map_err(|_| {
            let known: Vec<_> = Platform::ALL
                .iter()
                .map(|known| format!("`{}`", known.name()))
                .collect();
            InvalidFilter::new(format!("platform must be one of {}", known.join(", ")))
        })?;
        if !platforms.contains(&platform) {
            platforms.push(platform);
        }
    }
    Ok(platforms)
}

fn parse_language(value: &Value) -> Result<LanguageMatch, InvalidFilter> {
    if let Some(tag) = value.as_str() {
        check_language_tag(tag)?;
        return Ok(LanguageMatch::One(tag.into()));
    }
    if let Some(items) = value.as_array() {
        if items.is_empty() || items.len() > MAX_LIST_VALUES {
            return Err(InvalidFilter::new(format!(
                "language list must have 1 to {MAX_LIST_VALUES} entries"
            )));
        }
        let mut tags = Vec::with_capacity(items.len());
        for item in items {
            let Some(tag) = item.as_str() else {
                return Err(InvalidFilter::new(
                    "language must be a language tag such as `de` or `de-CH`",
                ));
            };
            check_language_tag(tag)?;
            tags.push(tag.into());
        }
        return Ok(LanguageMatch::Many(tags));
    }
    Err(InvalidFilter::new(
        "language must be a language tag such as `de` or a list of tags",
    ))
}

fn check_language_tag(tag: &str) -> Result<(), InvalidFilter> {
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    let is_valid = !tag.as_bytes().contains(&0)
        && tag.len() <= MAX_LANGUAGE_BYTES
        && (2..=3).contains(&primary.len())
        && primary.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
    is_valid.then_some(()).ok_or_else(|| {
        InvalidFilter::new("language must be a language tag such as `de` or `de-CH`")
    })
}

fn parse_version_bounds(value: &Value) -> Result<VersionBounds, InvalidFilter> {
    let Some(map) = value.as_object() else {
        return Err(InvalidFilter::new(
            "app_version must be an object with at least one of `at_least`, `at_most`, `above`, \
             `below` or `is`",
        ));
    };
    if map.is_empty() {
        return Err(InvalidFilter::new(
            "app_version must have at least one of `at_least`, `at_most`, `above`, `below` or `is`",
        ));
    }
    let mut bounds = VersionBounds {
        at_least: None,
        at_most: None,
        above: None,
        below: None,
        is: None,
    };
    for (key, val) in map {
        let parsed = parse_version_str(key, val)?;
        match key.as_str() {
            "at_least" => bounds.at_least = Some(parsed),
            "at_most" => bounds.at_most = Some(parsed),
            "above" => bounds.above = Some(parsed),
            "below" => bounds.below = Some(parsed),
            "is" => bounds.is = Some(parsed),
            _ => {
                return Err(InvalidFilter::new(
                    "app_version accepts only `at_least`, `at_most`, `above`, `below` and `is`",
                ));
            }
        }
    }
    Ok(bounds)
}

fn parse_version_str(field: &str, value: &Value) -> Result<(Box<str>, i64), InvalidFilter> {
    let Some(text) = value.as_str() else {
        return Err(InvalidFilter::new(format!(
            "app_version.{field} must be a version string starting with a number"
        )));
    };
    if text.is_empty() || text.len() > MAX_VERSION_BYTES || text.as_bytes().contains(&0) {
        return Err(InvalidFilter::new(format!(
            "app_version.{field} must have 1 to {MAX_VERSION_BYTES} bytes without U+0000"
        )));
    }
    let Some(number) = version_number(text) else {
        return Err(InvalidFilter::new(format!(
            "app_version.{field} must begin with a number such as `3.2`"
        )));
    };
    Ok((text.into(), number))
}

fn parse_days(field: &str, value: &Value) -> Result<u32, InvalidFilter> {
    let days = value
        .as_u64()
        .and_then(|days| u32::try_from(days).ok())
        .filter(|days| (1..=MAX_ACTIVITY_DAYS).contains(days));
    days.ok_or_else(|| {
        InvalidFilter::new(format!(
            "{field} must be a whole number from 1 to {MAX_ACTIVITY_DAYS}"
        ))
    })
}

fn parse_attribute(map: &Map<String, Value>) -> Result<Node, InvalidFilter> {
    let Some(name) = map.get("attribute").and_then(Value::as_str) else {
        return Err(InvalidFilter::new("attribute must be a string"));
    };
    if name.as_bytes().contains(&0)
        || !(1..=MAX_ATTRIBUTE_NAME_CHARS).contains(&name.chars().count())
    {
        return Err(InvalidFilter::new(format!(
            "attribute name must have 1 to {MAX_ATTRIBUTE_NAME_CHARS} characters without U+0000"
        )));
    }

    let mut is_val = None;
    let mut in_val = None;
    let mut exists_val = None;
    let mut at_least = None;
    let mut at_most = None;
    let mut above = None;
    let mut below = None;

    for (key, val) in map {
        match key.as_str() {
            "attribute" => {}
            "is" => is_val = Some(parse_scalar("is", val)?),
            "in" => in_val = Some(parse_scalar_list(val)?),
            "exists" => {
                let Some(flag) = val.as_bool() else {
                    return Err(InvalidFilter::new("exists must be true or false"));
                };
                exists_val = Some(flag);
            }
            "at_least" => at_least = Some(parse_number("at_least", val)?),
            "at_most" => at_most = Some(parse_number("at_most", val)?),
            "above" => above = Some(parse_number("above", val)?),
            "below" => below = Some(parse_number("below", val)?),
            _ => {
                return Err(InvalidFilter::new(
                    "attribute condition accepts only `attribute`, `is`, `in`, `exists`, \
                     `at_least`, `at_most`, `above` and `below`",
                ));
            }
        }
    }

    let has_range = at_least.is_some() || at_most.is_some() || above.is_some() || below.is_some();
    let kind_count = usize::from(is_val.is_some())
        + usize::from(in_val.is_some())
        + usize::from(exists_val.is_some())
        + usize::from(has_range);
    if kind_count != 1 {
        return Err(InvalidFilter::new(
            "attribute condition must set one of `is`, `in`, `exists`, or numeric bounds \
             (`at_least`, `at_most`, `above`, `below`)",
        ));
    }

    let op = if let Some(scalar) = is_val {
        AttributeOp::Is(scalar)
    } else if let Some(list) = in_val {
        AttributeOp::In(list)
    } else if let Some(flag) = exists_val {
        AttributeOp::Exists(flag)
    } else {
        AttributeOp::Range {
            at_least,
            at_most,
            above,
            below,
        }
    };

    Ok(Node::Attribute {
        name: name.into(),
        op,
    })
}

fn parse_scalar(field: &str, value: &Value) -> Result<Scalar, InvalidFilter> {
    match value {
        Value::Bool(flag) => Ok(Scalar::Bool(*flag)),
        Value::Number(number) => Ok(Scalar::Number(number.clone())),
        Value::String(text) => {
            if text.as_bytes().contains(&0) {
                return Err(InvalidFilter::new(format!(
                    "attribute {field} value must not have U+0000"
                )));
            }
            if text.chars().count() > MAX_ATTRIBUTE_CHARS {
                return Err(InvalidFilter::new(format!(
                    "attribute {field} value can have at most {MAX_ATTRIBUTE_CHARS} characters"
                )));
            }
            Ok(Scalar::Text(text.as_str().into()))
        }
        _ => Err(InvalidFilter::new(format!(
            "attribute {field} value must be a string, a number or a boolean"
        ))),
    }
}

fn parse_scalar_list(value: &Value) -> Result<Vec<Scalar>, InvalidFilter> {
    let Some(items) = value.as_array() else {
        return Err(InvalidFilter::new(
            "attribute `in` must be a non-empty list",
        ));
    };
    if items.is_empty() || items.len() > MAX_LIST_VALUES {
        return Err(InvalidFilter::new(format!(
            "attribute `in` must have 1 to {MAX_LIST_VALUES} values"
        )));
    }
    items.iter().map(|item| parse_scalar("in", item)).collect()
}

fn parse_number(field: &str, value: &Value) -> Result<Number, InvalidFilter> {
    let Some(number) = value.as_number() else {
        return Err(InvalidFilter::new(format!(
            "attribute `{field}` must be a number"
        )));
    };
    if number.as_f64().is_none_or(|num| !num.is_finite()) {
        return Err(InvalidFilter::new(format!(
            "attribute `{field}` must be a finite number"
        )));
    }
    Ok(number.clone())
}

fn eval_node(node: &Node, device: &FilterDevice<'_>, now: Millis) -> bool {
    match node {
        Node::All(children) => children.iter().all(|child| eval_node(child, device, now)),
        Node::Any(children) => children.iter().any(|child| eval_node(child, device, now)),
        Node::Not(child) => !eval_node(child, device, now),
        Node::Platform(platforms) => platforms.contains(&device.platform),
        Node::Language(wanted) => {
            let Some(language) = device.language else {
                return false;
            };
            match wanted {
                LanguageMatch::One(tag) => language_matches(language, tag),
                LanguageMatch::Many(tags) => tags.iter().any(|tag| language_matches(language, tag)),
            }
        }
        Node::AppVersion(bounds) => {
            let Some(version) = device.resolved_version() else {
                return false;
            };
            bounds
                .at_least
                .as_ref()
                .is_none_or(|(_, min)| version >= *min)
                && bounds
                    .at_most
                    .as_ref()
                    .is_none_or(|(_, max)| version <= *max)
                && bounds.above.as_ref().is_none_or(|(_, min)| version > *min)
                && bounds.below.as_ref().is_none_or(|(_, max)| version < *max)
                && bounds
                    .is
                    .as_ref()
                    .is_none_or(|(_, exact)| version == *exact)
        }
        Node::ActiveWithinDays(days) => {
            let window = Millis::from(*days) * DAY_MS;
            now.saturating_sub(device.registered_at) <= window
        }
        Node::InactiveForDays(days) => {
            let window = Millis::from(*days) * DAY_MS;
            now.saturating_sub(device.registered_at) >= window
        }
        Node::Attribute { name, op } => {
            let actual = device.attributes.and_then(|attrs| attrs.get(&**name));
            match op {
                AttributeOp::Exists(expected) => actual.is_some() == *expected,
                AttributeOp::Is(expected) => actual.is_some_and(|val| scalar_equals(val, expected)),
                AttributeOp::In(expected) => {
                    actual.is_some_and(|val| expected.iter().any(|item| scalar_equals(val, item)))
                }
                AttributeOp::Range {
                    at_least,
                    at_most,
                    above,
                    below,
                } => {
                    let Some(actual) = actual.and_then(Value::as_number) else {
                        return false;
                    };
                    at_least.as_ref().is_none_or(|min| {
                        compare_numbers(actual, min).is_some_and(|ord| ord.is_ge())
                    }) && at_most.as_ref().is_none_or(|max| {
                        compare_numbers(actual, max).is_some_and(|ord| ord.is_le())
                    }) && above.as_ref().is_none_or(|min| {
                        compare_numbers(actual, min).is_some_and(|ord| ord.is_gt())
                    }) && below.as_ref().is_none_or(|max| {
                        compare_numbers(actual, max).is_some_and(|ord| ord.is_lt())
                    })
                }
            }
        }
    }
}

/// Case-insensitive BCP 47 prefix match on subtag boundaries: `"de"` matches `"de"` and `"de-CH"`,
/// but not `"del"`.
pub fn language_matches(device_language: &str, filter_language: &str) -> bool {
    if device_language.len() < filter_language.len() {
        return false;
    }
    let Some((prefix, rest)) = device_language.split_at_checked(filter_language.len()) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(filter_language) && (rest.is_empty() || rest.starts_with('-'))
}

fn scalar_equals(actual: &Value, expected: &Scalar) -> bool {
    match (actual, expected) {
        (Value::Bool(a), Scalar::Bool(b)) => a == b,
        (Value::String(a), Scalar::Text(b)) => a.as_str() == &**b,
        (Value::Number(a), Scalar::Number(b)) => {
            compare_numbers(a, b) == Some(std::cmp::Ordering::Equal)
        }
        _ => false,
    }
}

fn compare_numbers(a: &Number, b: &Number) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (a.as_u64(), b.as_u64()) {
        return Some(a.cmp(&b));
    }
    a.as_f64()?.partial_cmp(&b.as_f64()?)
}

fn node_to_value(node: &Node) -> Value {
    let mut map = Map::new();
    match node {
        Node::All(children) => {
            map.insert(
                "all".into(),
                Value::Array(children.iter().map(node_to_value).collect()),
            );
        }
        Node::Any(children) => {
            map.insert(
                "any".into(),
                Value::Array(children.iter().map(node_to_value).collect()),
            );
        }
        Node::Not(child) => {
            map.insert("not".into(), node_to_value(child));
        }
        Node::Platform(platforms) => {
            let names = platforms
                .iter()
                .map(|platform| Value::String(platform.name().into()))
                .collect();
            map.insert("platform".into(), Value::Array(names));
        }
        Node::Language(LanguageMatch::One(tag)) => {
            map.insert("language".into(), Value::String(tag.to_string()));
        }
        Node::Language(LanguageMatch::Many(tags)) => {
            let list = tags
                .iter()
                .map(|tag| Value::String(tag.to_string()))
                .collect();
            map.insert("language".into(), Value::Array(list));
        }
        Node::AppVersion(bounds) => {
            let mut inner = Map::new();
            if let Some((text, _)) = &bounds.at_least {
                inner.insert("at_least".into(), Value::String(text.to_string()));
            }
            if let Some((text, _)) = &bounds.at_most {
                inner.insert("at_most".into(), Value::String(text.to_string()));
            }
            if let Some((text, _)) = &bounds.above {
                inner.insert("above".into(), Value::String(text.to_string()));
            }
            if let Some((text, _)) = &bounds.below {
                inner.insert("below".into(), Value::String(text.to_string()));
            }
            if let Some((text, _)) = &bounds.is {
                inner.insert("is".into(), Value::String(text.to_string()));
            }
            map.insert("app_version".into(), Value::Object(inner));
        }
        Node::ActiveWithinDays(days) => {
            map.insert("active_within_days".into(), Value::Number((*days).into()));
        }
        Node::InactiveForDays(days) => {
            map.insert("inactive_for_days".into(), Value::Number((*days).into()));
        }
        Node::Attribute { name, op } => {
            map.insert("attribute".into(), Value::String(name.to_string()));
            match op {
                AttributeOp::Is(scalar) => {
                    map.insert("is".into(), scalar_to_value(scalar));
                }
                AttributeOp::In(list) => {
                    map.insert(
                        "in".into(),
                        Value::Array(list.iter().map(scalar_to_value).collect()),
                    );
                }
                AttributeOp::Exists(flag) => {
                    map.insert("exists".into(), Value::Bool(*flag));
                }
                AttributeOp::Range {
                    at_least,
                    at_most,
                    above,
                    below,
                } => {
                    if let Some(num) = at_least {
                        map.insert("at_least".into(), Value::Number(num.clone()));
                    }
                    if let Some(num) = at_most {
                        map.insert("at_most".into(), Value::Number(num.clone()));
                    }
                    if let Some(num) = above {
                        map.insert("above".into(), Value::Number(num.clone()));
                    }
                    if let Some(num) = below {
                        map.insert("below".into(), Value::Number(num.clone()));
                    }
                }
            }
        }
    }
    Value::Object(map)
}

fn scalar_to_value(scalar: &Scalar) -> Value {
    match scalar {
        Scalar::Bool(flag) => Value::Bool(*flag),
        Scalar::Number(number) => Value::Number(number.clone()),
        Scalar::Text(text) => Value::String(text.to_string()),
    }
}

/// The first three numeric parts of a version string (such as `3.2.1`) packed into one sortable
/// `i64`. Returns `None` when the version does not begin with an ASCII digit.
pub fn version_number(version: &str) -> Option<i64> {
    const PART_BITS: u32 = 21;
    const MAX_PART: i64 = (1 << PART_BITS) - 1;
    let mut parts = [0; 3];
    let mut rest = version;
    for (index, part) in parts.iter_mut().enumerate() {
        let end = rest.find(|digit: char| !digit.is_ascii_digit());
        let (digits, after) = rest.split_at(end.unwrap_or(rest.len()));
        if digits.is_empty() {
            if index == 0 {
                return None;
            }
            break;
        }
        *part = digits.parse().unwrap_or(MAX_PART).min(MAX_PART);
        let Some(next) = after.strip_prefix('.') else {
            break;
        };
        rest = next;
    }
    let [major, minor, patch] = parts;
    Some((major << (2 * PART_BITS)) | (minor << PART_BITS) | patch)
}

/// Time zones belonging to one local-time moment of a campaign.
/// `None` inside `names` matches devices that registered no time zone or an unknown time zone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Zones {
    pub names: Vec<Option<Box<str>>>,
}

impl Zones {
    /// Whether this zone set includes a device with this time zone.
    pub fn matches(&self, time_zone: Option<&str>) -> bool {
        match time_zone {
            None => self.names.iter().any(Option::is_none),
            Some(name) => {
                if self
                    .names
                    .iter()
                    .any(|entry| entry.as_deref() == Some(name))
                {
                    return true;
                }
                if self.names.iter().any(Option::is_none) {
                    return jiff::tz::TimeZone::get(name)
                        .ok()
                        .is_none_or(|zone| zone.is_unknown());
                }
                false
            }
        }
    }
}

impl Display for Filter {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_value().to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: Millis = 1_800_000_000_000;

    fn attrs(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn base_device<'a>(attributes: Option<&'a Map<String, Value>>) -> FilterDevice<'a> {
        FilterDevice {
            platform: Platform::Ios,
            language: Some("de-CH"),
            app_version: Some("3.2.1"),
            version_number: version_number("3.2.1"),
            registered_at: NOW - 5 * DAY_MS,
            attributes,
        }
    }

    fn parse(value: Value) -> Filter {
        Filter::parse(&value)
            .unwrap_or_else(|error| panic!("expected valid filter {value}: {error}"))
    }

    #[test]
    fn evaluates_platform_and_negation() {
        let ios = parse(json!({ "platform": ["ios", "macos"] }));
        let not_ios = parse(json!({ "not": { "platform": ["ios", "macos"] } }));
        let mut device = base_device(None);
        assert!(ios.matches(&device, NOW));
        assert!(!not_ios.matches(&device, NOW));

        device.platform = Platform::Android;
        assert!(!ios.matches(&device, NOW));
        assert!(not_ios.matches(&device, NOW));
    }

    #[test]
    fn evaluates_language_prefix_and_negation() {
        let de = parse(json!({ "language": "de" }));
        let de_ch = parse(json!({ "language": "de-ch" }));
        let multi = parse(json!({ "language": ["fr", "de"] }));
        let not_de = parse(json!({ "not": { "language": "de" } }));

        let mut device = base_device(None);
        assert!(de.matches(&device, NOW));
        assert!(de_ch.matches(&device, NOW));
        assert!(multi.matches(&device, NOW));
        assert!(!not_de.matches(&device, NOW));

        // Must match on subtag boundary, not arbitrary string prefix.
        device.language = Some("del");
        assert!(!de.matches(&device, NOW));
        assert!(not_de.matches(&device, NOW));

        // Exact tag "de" matches "de", not "de-CH".
        device.language = Some("de");
        assert!(de.matches(&device, NOW));
        assert!(!de_ch.matches(&device, NOW));

        // Missing language never matches positive language filter.
        device.language = None;
        assert!(!de.matches(&device, NOW));
        assert!(!multi.matches(&device, NOW));
        assert!(not_de.matches(&device, NOW));
    }

    #[test]
    fn evaluates_app_version_bounds_and_non_numeric_versions() {
        let at_least = parse(json!({ "app_version": { "at_least": "3.2" } }));
        let at_most = parse(json!({ "app_version": { "at_most": "3.2.1" } }));
        let range = parse(json!({ "app_version": { "above": "3.2.0", "below": "4.0" } }));
        let exact = parse(json!({ "app_version": { "is": "3.2.1" } }));
        let not_at_least = parse(json!({ "not": { "app_version": { "at_least": "3.2" } } }));

        let mut device = base_device(None);
        assert!(at_least.matches(&device, NOW));
        assert!(at_most.matches(&device, NOW));
        assert!(range.matches(&device, NOW));
        assert!(exact.matches(&device, NOW));
        assert!(!not_at_least.matches(&device, NOW));

        // 3.10 > 3.2 numerically (would fail string comparison).
        device.app_version = Some("3.10.0");
        device.version_number = version_number("3.10.0");
        assert!(at_least.matches(&device, NOW));
        assert!(!at_most.matches(&device, NOW));
        assert!(range.matches(&device, NOW));
        assert!(!exact.matches(&device, NOW));

        // Versions without a leading number NEVER match any positive app_version condition.
        for non_numeric in [Some("v3.2.1"), Some("dev-build"), Some("beta"), None] {
            device.app_version = non_numeric;
            device.version_number = non_numeric.and_then(version_number);
            assert!(!at_least.matches(&device, NOW), "{non_numeric:?}");
            assert!(!at_most.matches(&device, NOW), "{non_numeric:?}");
            assert!(!range.matches(&device, NOW), "{non_numeric:?}");
            assert!(!exact.matches(&device, NOW), "{non_numeric:?}");
            assert!(not_at_least.matches(&device, NOW), "{non_numeric:?}");
        }
    }

    #[test]
    fn evaluates_activity_conditions_and_negation() {
        let active_7 = parse(json!({ "active_within_days": 7 }));
        let active_3 = parse(json!({ "active_within_days": 3 }));
        let inactive_3 = parse(json!({ "inactive_for_days": 3 }));
        let not_active_3 = parse(json!({ "not": { "active_within_days": 3 } }));

        let mut device = base_device(None);
        // Registered 5 days ago.
        assert!(active_7.matches(&device, NOW));
        assert!(!active_3.matches(&device, NOW));
        assert!(inactive_3.matches(&device, NOW));
        assert!(not_active_3.matches(&device, NOW));

        // Registered in the future (clock skew) still counts as active.
        device.registered_at = NOW + 60_000;
        assert!(active_3.matches(&device, NOW));
        assert!(!inactive_3.matches(&device, NOW));
    }

    #[test]
    fn evaluates_attributes_and_missing_attribute_semantics() {
        let map = attrs(json!({
            "plan": "pro",
            "beta": true,
            "seats": 10,
            "ratio": 1.5,
        }));
        let with_attrs = base_device(Some(&map));
        let empty = Map::new();
        let no_attrs = base_device(None);
        let empty_attrs = base_device(Some(&empty));

        let plan_pro = parse(json!({ "attribute": "plan", "is": "pro" }));
        let plan_in = parse(json!({ "attribute": "plan", "in": ["team", "pro"] }));
        let beta_true = parse(json!({ "attribute": "beta", "is": true }));
        let seats_exact = parse(json!({ "attribute": "seats", "is": 10.0 }));
        let seats_range = parse(json!({ "attribute": "seats", "at_least": 5, "below": 20 }));
        let ratio_above = parse(json!({ "attribute": "ratio", "above": 1, "at_most": 1.5 }));
        let has_plan = parse(json!({ "attribute": "plan", "exists": true }));
        let missing_coupon = parse(json!({ "attribute": "coupon", "exists": false }));
        let not_pro = parse(json!({ "not": { "attribute": "plan", "is": "pro" } }));

        assert!(plan_pro.uses_attributes());
        assert!(plan_pro.matches(&with_attrs, NOW));
        assert!(plan_in.matches(&with_attrs, NOW));
        assert!(beta_true.matches(&with_attrs, NOW));
        assert!(seats_exact.matches(&with_attrs, NOW));
        assert!(seats_range.matches(&with_attrs, NOW));
        assert!(ratio_above.matches(&with_attrs, NOW));
        assert!(has_plan.matches(&with_attrs, NOW));
        assert!(missing_coupon.matches(&with_attrs, NOW));
        assert!(!not_pro.matches(&with_attrs, NOW));

        // Wrong type never matches numeric bounds or scalar equality.
        let plan_num = parse(json!({ "attribute": "plan", "at_least": 1 }));
        let seats_text = parse(json!({ "attribute": "seats", "is": "10" }));
        assert!(!plan_num.matches(&with_attrs, NOW));
        assert!(!seats_text.matches(&with_attrs, NOW));

        // Missing attribute returns false for positive operators, true for exists:false and not.
        for missing in [&no_attrs, &empty_attrs] {
            assert!(!plan_pro.matches(missing, NOW));
            assert!(!plan_in.matches(missing, NOW));
            assert!(!seats_range.matches(missing, NOW));
            assert!(!has_plan.matches(missing, NOW));
            assert!(missing_coupon.matches(missing, NOW));
            assert!(not_pro.matches(missing, NOW));
        }
    }

    #[test]
    fn evaluates_boolean_combinators_and_round_trips_json() {
        let map = attrs(json!({ "plan": "pro" }));
        let device = base_device(Some(&map));
        let filter = parse(json!({
            "all": [
                { "platform": ["ios"] },
                { "language": "de" },
                { "app_version": { "at_least": "3.2" } },
                { "active_within_days": 30 },
                { "attribute": "plan", "is": "pro" },
                { "not": { "attribute": "banned", "is": true } },
                { "any": [
                    { "platform": ["android"] },
                    { "attribute": "plan", "in": ["pro", "enterprise"] }
                ]}
            ]
        }));
        assert!(filter.matches(&device, NOW));

        let serialized = serde_json::to_string(&filter).unwrap();
        let reparsed: Filter = serde_json::from_str(&serialized).unwrap();
        assert_eq!(filter, reparsed);
        assert!(reparsed.matches(&device, NOW));
    }

    #[test]
    fn enforces_limits_and_rejects_invalid_filters_without_quoting() {
        // Depth 5 succeeds: not(not(not(not(leaf)))) -> depth 5.
        let mut depth5 = json!({ "platform": ["ios"] });
        for _ in 0..4 {
            depth5 = json!({ "not": depth5 });
        }
        assert!(Filter::parse(&depth5).is_ok());

        // Depth 6 fails.
        let depth6 = json!({ "not": depth5 });
        assert!(
            Filter::parse(&depth6)
                .unwrap_err()
                .to_string()
                .contains("depth")
        );

        // 50 conditions succeed; 51 fail.
        let fifty: Vec<_> = (0..50).map(|_| json!({ "platform": ["ios"] })).collect();
        assert!(Filter::parse(&json!({ "all": fifty })).is_ok());
        let mut fifty_one = fifty;
        fifty_one.push(json!({ "platform": ["android"] }));
        assert!(
            Filter::parse(&json!({ "all": fifty_one }))
                .unwrap_err()
                .to_string()
                .contains("at most 50")
        );

        let secret = "hunter2";
        let too_long_attr = "a".repeat(MAX_ATTRIBUTE_CHARS + 1);
        let too_long_name = "k".repeat(MAX_ATTRIBUTE_NAME_CHARS + 1);
        for invalid in [
            json!(null),
            json!([]),
            json!({}),
            json!({ "all": [] }),
            json!({ "any": [] }),
            json!({ "all": [{ "platform": ["ios"] }], "language": "de" }),
            json!({ secret: "x" }),
            json!({ "platform": [] }),
            json!({ "platform": [secret] }),
            json!({ "language": secret }),
            json!({ "language": [] }),
            json!({ "language": "de\0" }),
            json!({ "app_version": {} }),
            json!({ "app_version": { "at_least": "v3.2" } }),
            json!({ "app_version": { "at_least": secret } }),
            json!({ "app_version": { secret: "1.0" } }),
            json!({ "active_within_days": 0 }),
            json!({ "active_within_days": 3651 }),
            json!({ "inactive_for_days": 0 }),
            json!({ "attribute": "" , "exists": true }),
            json!({ "attribute": too_long_name, "exists": true }),
            json!({ "attribute": "a\0", "exists": true }),
            json!({ "attribute": "plan" }),
            json!({ "attribute": "plan", "is": "pro", "exists": true }),
            json!({ "attribute": "plan", "is": null }),
            json!({ "attribute": "plan", "is": too_long_attr }),
            json!({ "attribute": "plan", "is": "a\0" }),
            json!({ "attribute": "plan", "in": [] }),
            json!({ "attribute": "plan", "at_least": secret }),
            json!({ "attribute": "plan", secret: "x" }),
        ] {
            let error = Filter::parse(&invalid).unwrap_err();
            assert!(
                !error.to_string().contains(secret),
                "leaked secret for {invalid}: {error}"
            );
        }
    }

    #[test]
    fn zones_match_exact_missing_and_unknown_zones() {
        let default_group = Zones {
            names: vec![None, Some("Europe/Berlin".into())],
        };
        let other_group = Zones {
            names: vec![Some("America/New_York".into())],
        };

        assert!(default_group.matches(Some("Europe/Berlin")));
        assert!(default_group.matches(None));
        assert!(default_group.matches(Some("Mars/Olympus")));
        assert!(!default_group.matches(Some("America/New_York")));

        assert!(other_group.matches(Some("America/New_York")));
        assert!(!other_group.matches(None));
        assert!(!other_group.matches(Some("Mars/Olympus")));
    }
}

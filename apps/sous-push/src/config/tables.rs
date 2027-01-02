//! Settings in TOML that have a table for each name.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use kitchen_config::EnvReader;

use super::PREFIX;

/// One table of a setting. It records problems with its name, so that one failed start shows those of
/// all tables.
pub struct Table<'a> {
    env: &'a mut EnvReader,
    setting: &'static str,
    kind: &'static str,
    pub name: &'a str,
}

impl Table<'_> {
    /// The value of a part of the table, or `None` after recording the problem with it.
    pub fn check<T>(&mut self, result: Result<T, String>) -> Option<T> {
        let Self { kind, name, .. } = self;
        let result = result.map_err(|problem| format!("{kind} {name}: {problem}"));
        self.env.resolved(self.setting, result)
    }
}

/// Reads each table. Returns `None` after recording a problem with one of them. `kind` is what the
/// problems call a table.
pub fn resolve<E, T>(
    env: &mut EnvReader,
    setting: &'static str,
    kind: &'static str,
    entries: BTreeMap<String, E>,
    mut read: impl FnMut(&mut Table<'_>, E) -> Option<T>,
) -> Option<Vec<T>> {
    let count = entries.len();
    let mut values = Vec::with_capacity(count);
    for (name, entry) in entries {
        if !is_name(&name, "") {
            env.problem(
                setting,
                "has a table whose name is not 1 to 32 characters from a-z, 0-9 and -",
            );
            continue;
        }
        let mut table = Table {
            env,
            setting,
            kind,
            name: &name,
        };
        values.extend(read(&mut table, entry));
    }
    (values.len() == count).then_some(values)
}

/// Like [`resolve`], for a setting that needs a table.
pub fn resolve_some<E, T>(
    env: &mut EnvReader,
    setting: &'static str,
    kind: &'static str,
    entries: BTreeMap<String, E>,
    read: impl FnMut(&mut Table<'_>, E) -> Option<T>,
) -> Option<Vec<T>> {
    if entries.is_empty() {
        env.problem(setting, format!("needs a table for at least one {kind}"));
    }
    resolve(env, setting, kind, entries, read)
}

/// The tables that other settings can refer to.
pub struct Names {
    setting: &'static str,
    /// `None` when the setting could not be read. That was reported already, so then every reference
    /// is fine.
    names: Option<BTreeSet<Arc<str>>>,
}

impl Names {
    pub fn of<E>(setting: &'static str, entries: Option<&BTreeMap<String, E>>) -> Self {
        // Another name is reported on its own, and must not be shown.
        let names = |entries: &BTreeMap<String, E>| {
            let names = entries.keys().filter(|name| is_name(name, ""));
            names.map(|name| name.as_str().into()).collect()
        };
        Self {
            setting,
            names: entries.map(names),
        }
    }

    /// Checks a reference in `field`.
    pub fn check(&self, field: &str, name: &str) -> Result<(), String> {
        let Some(names) = &self.names else {
            return Ok(());
        };
        if names.contains(name) {
            return Ok(());
        }
        let known: Vec<_> = names.iter().map(|name| &**name).collect();
        let known = if known.is_empty() {
            "none".to_owned()
        } else {
            known.join(", ")
        };
        Err(format!(
            "{field} can only name tables of {PREFIX}{}, which has {known}",
            self.setting
        ))
    }
}

/// Whether a name has 1 to 32 characters from a-z, 0-9, - and those in `more`.
pub fn is_name(text: &str, more: &str) -> bool {
    let is_allowed = |character: char| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '-'
            || more.contains(character)
    };
    (1..=32).contains(&text.len()) && text.chars().all(is_allowed)
}

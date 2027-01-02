//! The raw results in a directory. An interrupted comparison goes on from there.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

/// Has an entry for each call of the comparison.
const CALLS: &str = "comparison.json";

pub struct Results {
    pub directory: PathBuf,
}

impl Results {
    /// Whether an earlier call of the comparison has begun with it.
    pub fn exist(&self) -> bool {
        self.directory.join(CALLS).exists()
    }

    /// Notes when, on which machine and with which images something is measured from now on.
    pub fn add_call(&self, call: Value) -> anyhow::Result<()> {
        let mut calls = match self.exist() {
            true => read(&self.directory.join(CALLS))?,
            false => json!([]),
        };
        let list = calls.as_array_mut();
        list.with_context(|| format!("{CALLS} has no list"))?
            .push(call);
        self.write(CALLS, &format!("{calls:#}\n"))
    }

    /// The result of a run that has already been measured. Fails if that was with another setup,
    /// because such results cannot be compared.
    pub fn find(&self, run: &str, setup: &Value) -> anyhow::Result<Option<Value>> {
        let path = self.directory.join(run);
        if !path.exists() {
            return Ok(None);
        }
        let mut found = read(&path)?;
        let settings = setup.as_object().into_iter().flatten();
        let others = settings.filter(|(name, value)| found["setup"][name.as_str()] != **value);
        let others: Vec<_> = others.map(|(name, _)| name.as_str()).collect();
        if !others.is_empty() {
            bail!(
                "{} was measured with another {}. Choose another directory with --output",
                path.display(),
                others.join(", ")
            );
        }
        Ok(Some(found["result"].take()))
    }

    pub fn keep(&self, run: &str, setup: &Value, result: &Value) -> anyhow::Result<()> {
        let text = format!("{:#}\n", json!({ "setup": setup, "result": result }));
        self.write(run, &text)
    }

    /// An interruption leaves either the whole file or none.
    pub fn write(&self, name: &str, text: &str) -> anyhow::Result<()> {
        let path = self.directory.join(name);
        let unfinished = path.with_added_extension("unfinished");
        let write = || {
            if let Some(directory) = path.parent() {
                fs::create_dir_all(directory)?;
            }
            fs::write(&unfinished, text)?;
            fs::rename(&unfinished, &path)
        };
        write().with_context(|| format!("cannot write {}", path.display()))
    }
}

fn read(path: &Path) -> anyhow::Result<Value> {
    let read = || anyhow::Ok(serde_json::from_slice(&fs::read(path)?)?);
    read().with_context(|| format!("cannot read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_on_only_with_the_same_setup() {
        let directory = tempfile::tempdir().unwrap();
        let results = Results {
            directory: directory.path().join("new"),
        };
        assert!(!results.exist());
        for call in [1, 2] {
            results.add_call(json!({ "call": call })).unwrap();
        }
        assert!(results.exist());

        let run = "single/run-1-gorush.json";
        let setup = json!({ "devices": 7 });
        assert_eq!(results.find(run, &setup).unwrap(), None);
        results.keep(run, &setup, &json!({ "lost": 0 })).unwrap();
        assert_eq!(
            results.find(run, &setup).unwrap(),
            Some(json!({ "lost": 0 }))
        );
        let error = results.find(run, &json!({ "devices": 8 })).unwrap_err();
        assert!(error.to_string().contains("another devices."), "{error}");
    }
}

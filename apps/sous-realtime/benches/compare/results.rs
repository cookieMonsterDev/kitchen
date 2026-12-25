//! The raw results in a directory. An interrupted comparison goes on from there.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::scenarios::Scenario;

/// What has measured something, with an entry for each call of the comparison.
const CALLS: &str = "comparison.json";

pub struct Results {
    pub directory: PathBuf,
}

impl Results {
    /// Whether an earlier call of the comparison has begun with it.
    pub fn exist(&self) -> bool {
        self.directory.join(CALLS).exists()
    }

    /// Notes when and on which machine something is measured from now on.
    pub fn add_call(&self, call: Value) -> anyhow::Result<()> {
        let path = self.directory.join(CALLS);
        let mut calls = if path.exists() {
            read(&path)?
        } else {
            json!([])
        };
        let list = calls.as_array_mut();
        list.with_context(|| format!("{} has no list", path.display()))?
            .push(call);
        self.write(Path::new(CALLS), &format!("{calls:#}\n"))
    }

    /// The result of a run that has already been measured. Fails if that was with another setup,
    /// because results of two setups cannot be compared.
    pub fn find(&self, run: &Path, setup: &Value) -> anyhow::Result<Option<Value>> {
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

    pub fn keep(&self, run: &Path, setup: &Value, result: &Value) -> anyhow::Result<()> {
        let text = format!("{:#}\n", json!({ "setup": setup, "result": result }));
        self.write(run, &text)
    }

    /// An interruption leaves either the whole file or none.
    pub fn write(&self, name: &Path, text: &str) -> anyhow::Result<()> {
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

/// The file with the result of a server in a round, both counted from 0.
pub fn file_of_run(scenario: &Scenario, round: usize, server: usize) -> PathBuf {
    let directory = scenario.title().to_lowercase().replace(", ", "-");
    let file = format!("run-{}-server-{}.json", round + 1, server + 1);
    PathBuf::from(directory.replace(' ', "-")).join(file)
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

        let run = Path::new("fanout/run-1-server-1.json");
        let setup = json!({ "rate": 7 });
        assert_eq!(results.find(run, &setup).unwrap(), None);
        results.keep(run, &setup, &json!({ "lost": 0 })).unwrap();
        let found = results.find(run, &setup).unwrap();
        assert_eq!(found, Some(json!({ "lost": 0 })));
        let error = results.find(run, &json!({ "rate": 8 })).unwrap_err();
        assert!(error.to_string().contains("another rate."), "{error}");
    }

    #[test]
    fn each_scenario_has_a_directory_of_its_own() {
        let scenarios = Scenario::all(false).into_iter();
        let files = scenarios.map(|one| file_of_run(&one, 0, 1));
        let mut files: Vec<_> = files.collect();
        let example = "fanout-two-nodes-with-redis-highest-rate/run-1-server-2.json";
        assert!(files.contains(&example.into()), "{files:?}");
        let all = files.len();
        files.sort_unstable();
        files.dedup();
        assert_eq!(files.len(), all);
    }
}

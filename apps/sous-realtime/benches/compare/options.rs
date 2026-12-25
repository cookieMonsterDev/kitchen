//! The command line of the comparison.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::{
    scenarios::{Load, Scenario},
    servers::Server,
};

pub struct Options {
    pub servers: Vec<Server>,
    pub scenarios: Vec<Scenario>,
    pub encodings: Vec<String>,
    pub payload: u64,
    pub runs: usize,
    pub finds_highest_rate: bool,
    pub p99_limit_ms: u64,
    pub server_cpus: String,
    pub load_cpus: String,
    pub redis_cpus: String,
    pub server_memory_mb: u64,
    pub output: PathBuf,
    pub builds_images: bool,
}

impl Options {
    pub fn from_arguments(
        arguments: impl Iterator<Item = String>,
        workspace: &Path,
    ) -> anyhow::Result<Self> {
        // Cargo adds `--bench`.
        let arguments: Vec<_> = arguments.filter(|name| name != "--bench").collect();
        let is_quick = arguments.iter().any(|name| name == "--quick");
        let mut servers = "sous-realtime,centrifugo".to_owned();
        let (mut chosen_scenarios, mut nodes) = (None, None);
        let mut changes = Vec::new();
        let mut options = Self {
            servers: Vec::new(),
            scenarios: Scenario::all(is_quick),
            encodings: vec!["json".to_owned()],
            payload: 128,
            runs: if is_quick { 1 } else { 5 },
            finds_highest_rate: false,
            p99_limit_ms: 100,
            server_cpus: "0-1".to_owned(),
            load_cpus: "2-3".to_owned(),
            redis_cpus: "4".to_owned(),
            server_memory_mb: 4096,
            output: workspace.join("target/sous-realtime-benchmark"),
            builds_images: true,
        };
        let list = |value: &str| value.split(',').map(str::to_owned).collect::<Vec<_>>();
        let mut arguments = arguments.into_iter();
        while let Some(name) = arguments.next() {
            match name.as_str() {
                "--quick" => continue,
                "--highest-rate" => {
                    options.finds_highest_rate = true;
                    continue;
                }
                "--no-build" => {
                    options.builds_images = false;
                    continue;
                }
                _ => {}
            }
            let value = arguments
                .next()
                .with_context(|| format!("{name} needs a value"))?;
            let number = || {
                value
                    .parse::<u64>()
                    .with_context(|| format!("{name} needs a number"))
            };
            match name.as_str() {
                "--servers" => servers = value,
                "--scenarios" => chosen_scenarios = Some(list(&value)),
                "--nodes" => nodes = Some(number()? as usize),
                "--encodings" => options.encodings = list(&value),
                "--payload" => options.payload = number()?,
                "--runs" => options.runs = number()? as usize,
                "--p99-limit-ms" => options.p99_limit_ms = number()?,
                "--server-cpus" => options.server_cpus = value,
                "--load-cpus" => options.load_cpus = value,
                "--redis-cpus" => options.redis_cpus = value,
                "--server-memory-mb" => options.server_memory_mb = number()?,
                "--output" => options.output = value.into(),
                "--set" => {
                    let (name, value) = value.split_once('=').context("--set needs name=value")?;
                    let value = value.parse().context("--set needs a number")?;
                    changes.push((format!("--{name}"), value));
                }
                _ => bail!("unknown option {name}"),
            }
        }
        options.servers = servers
            .split(',')
            .map(Server::parse)
            .collect::<anyhow::Result<_>>()?;
        if let Some(chosen) = chosen_scenarios {
            let known = |name: &String| options.scenarios.iter().any(|one| one.name == name);
            if let Some(unknown) = chosen.iter().find(|name| !known(name)) {
                bail!("there is no scenario {unknown}");
            }
            options
                .scenarios
                .retain(|scenario| chosen.iter().any(|name| name == scenario.name));
        }
        if let Some(nodes) = nodes {
            options.scenarios.retain(|scenario| scenario.nodes == nodes);
        }
        if options.finds_highest_rate {
            options
                .scenarios
                .retain(|scenario| scenario.load == Load::Light);
            for scenario in &mut options.scenarios {
                scenario.set("--warm-up", if is_quick { 1 } else { 2 });
                scenario.set("--seconds", if is_quick { 2 } else { 5 });
                scenario.set("--patience", 2);
            }
        }
        for (name, value) in changes {
            for scenario in &mut options.scenarios {
                scenario.set(&name, value);
            }
        }
        if options.runs == 0 || options.scenarios.is_empty() {
            bail!("there is nothing to run");
        }
        Ok(options)
    }
}

/// The numbers in a list such as `0-2,4`.
pub fn cpus(set: &str) -> anyhow::Result<Vec<u64>> {
    let mut cpus = Vec::new();
    for part in set.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let number = |text: &str| {
            text.parse::<u64>()
                .with_context(|| format!("{set:?} is not a list of CPUs"))
        };
        cpus.extend(number(first)?..=number(last)?);
    }
    Ok(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> anyhow::Result<Options> {
        let arguments = line.split_whitespace().map(str::to_owned);
        Options::from_arguments(arguments, Path::new("/workspace"))
    }

    #[test]
    fn changes_the_chosen_scenarios() {
        let line = "--quick --scenarios fanout,connect --nodes 1 --set rate=7 --bench";
        let options = parse(line).unwrap();
        let names: Vec<_> = options.scenarios.iter().map(|one| one.name).collect();
        assert_eq!(names, ["connect", "fanout"]);
        assert_eq!(options.scenarios[1].rate(), Some(7));
        assert_eq!(options.runs, 1);
        assert!(options.output.starts_with("/workspace/target"));
    }

    #[test]
    fn only_messages_have_a_highest_rate() {
        for nodes in [1, 2] {
            let line = format!("--highest-rate --runs 3 --nodes {nodes}");
            let options = parse(&line).unwrap();
            let names: Vec<_> = options.scenarios.iter().map(|one| one.name).collect();
            assert_eq!(names, ["fanout", "channels", "publishers"]);
            assert_eq!(options.runs, 3);
        }
    }

    #[test]
    fn a_quick_comparison_has_every_scenario() {
        let titles = |line| {
            let scenarios = parse(line).unwrap().scenarios.into_iter();
            let titles = scenarios.filter(|one| one.load != Load::Heavy);
            titles.map(|one| one.title()).collect::<Vec<_>>()
        };
        assert_eq!(titles("--quick"), titles(""));
        assert!(titles("").contains(&"recovery, two nodes with Redis".to_owned()));
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        for line in [
            "--unknown 1",
            "--scenarios fanout,unknown",
            "--servers other",
            "--set rate",
            "--runs 0",
            "--nodes 3",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn reads_lists_of_cpus() {
        assert_eq!(cpus("0-2,5").unwrap(), [0, 1, 2, 5]);
        assert_eq!(cpus("3").unwrap(), [3]);
        assert!(cpus("a-b").is_err());
    }
}

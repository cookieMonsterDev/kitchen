//! The command line of the comparison.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::{
    scenarios::{Encoding, Load, Scenario},
    servers::Server,
};

pub struct Options {
    pub servers: Vec<Server>,
    pub scenarios: Vec<Scenario>,
    pub runs: usize,
    pub server_cpus: String,
    pub load_cpus: String,
    pub redis_cpus: String,
    /// The directory with the results. Those that are already there are not measured again.
    pub output: Option<PathBuf>,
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
        let (mut is_complete, mut finds_highest_rate) = (false, false);
        let (mut chosen_scenarios, mut chosen_encodings, mut nodes) = (None, None, None);
        let mut changes = Vec::new();
        let mut options = Self {
            servers: Vec::new(),
            scenarios: Scenario::all(is_quick),
            runs: if is_quick { 1 } else { 5 },
            server_cpus: "0-1".to_owned(),
            load_cpus: "2-3".to_owned(),
            redis_cpus: "4".to_owned(),
            output: None,
        };
        let list = |value: &str| value.split(',').map(str::to_owned).collect::<Vec<_>>();
        let mut arguments = arguments.into_iter();
        while let Some(name) = arguments.next() {
            match name.as_str() {
                "--quick" => continue,
                "--complete" => {
                    is_complete = true;
                    continue;
                }
                "--highest-rate" => {
                    finds_highest_rate = true;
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
                "--encodings" => {
                    let encodings = value.split(',').map(Encoding::parse);
                    chosen_encodings = Some(encodings.collect::<anyhow::Result<Vec<_>>>()?);
                }
                "--runs" => options.runs = number()? as usize,
                "--server-cpus" => options.server_cpus = value,
                "--load-cpus" => options.load_cpus = value,
                "--redis-cpus" => options.redis_cpus = value,
                // Cargo runs this in the directory of the app.
                "--output" => options.output = Some(workspace.join(value)),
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
            let known = |name: &String| {
                options
                    .scenarios
                    .iter()
                    .any(|one| one.workload.name() == name)
            };
            if let Some(unknown) = chosen.iter().find(|name| !known(name)) {
                bail!("there is no scenario {unknown}");
            }
            options
                .scenarios
                .retain(|scenario| chosen.iter().any(|name| name == scenario.workload.name()));
        }
        if let Some(nodes) = nodes {
            options.scenarios.retain(|scenario| scenario.nodes == nodes);
        }
        if !is_complete {
            options
                .scenarios
                .retain(|scenario| (scenario.load == Load::Highest) == finds_highest_rate);
        }
        options.scenarios = match chosen_encodings {
            Some(encodings) => {
                let all = encodings.into_iter();
                all.flat_map(|encoding| in_encoding(encoding, &options.scenarios))
                    .collect()
            }
            None if is_complete => {
                // The encoding matters most for messages. Clients choose it, so it changes nothing
                // between several nodes.
                let mut others = in_encoding(Encoding::Protobuf, &options.scenarios);
                others.retain(|scenario| scenario.load != Load::Fixed && scenario.nodes == 1);
                [options.scenarios, others].concat()
            }
            None => options.scenarios,
        };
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

fn in_encoding(encoding: Encoding, scenarios: &[Scenario]) -> Vec<Scenario> {
    let scenarios = scenarios.iter().cloned();
    scenarios
        .map(|scenario| Scenario {
            encoding,
            ..scenario
        })
        .collect()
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
    use crate::scenarios::Workload;

    fn parse(line: &str) -> anyhow::Result<Options> {
        let arguments = line.split_whitespace().map(str::to_owned);
        Options::from_arguments(arguments, Path::new("/workspace"))
    }

    #[test]
    fn changes_the_chosen_scenarios() {
        let line = "--quick --scenarios fanout,connect --nodes 1 --set rate=7 --bench";
        let options = parse(line).unwrap();
        let workloads: Vec<_> = options.scenarios.iter().map(|one| one.workload).collect();
        assert_eq!(workloads, [Workload::Connect, Workload::Fanout]);
        assert_eq!(options.scenarios[1].rate(), Some(7));
        assert_eq!(options.runs, 1);
        assert_eq!(options.output, None);
        let options = parse("--output target/new").unwrap();
        assert_eq!(options.output, Some("/workspace/target/new".into()));
    }

    #[test]
    fn only_messages_have_a_highest_rate() {
        for nodes in [1, 2] {
            let line = format!("--highest-rate --runs 3 --nodes {nodes}");
            let options = parse(&line).unwrap();
            let workloads: Vec<_> = options.scenarios.iter().map(|one| one.workload).collect();
            let expected = [Workload::Fanout, Workload::Channels, Workload::Publishers];
            assert_eq!(workloads, expected);
            assert_eq!(options.runs, 3);
        }
    }

    fn titles(line: &str) -> Vec<String> {
        let scenarios = parse(line).unwrap().scenarios;
        scenarios.iter().map(Scenario::title).collect()
    }

    #[test]
    fn a_quick_comparison_has_every_scenario() {
        let mut all = titles("--complete");
        all.retain(|title| !title.contains("heavy load"));
        assert_eq!(titles("--quick --complete"), all);
    }

    #[test]
    fn a_complete_comparison_has_all_that_the_documentation_shows() {
        let all = titles("--complete");
        for title in [
            "idle",
            "channels, heavy load",
            "fanout, two nodes with Redis, highest rate",
            "recovery, two nodes with Redis",
            "presence, two nodes with Redis",
            "activity, two nodes with Redis",
            "publishers, light load, Protobuf",
            "publishers, highest rate, Protobuf",
        ] {
            assert!(all.iter().any(|one| one == title), "{title}");
        }
        assert!(!all.iter().any(|one| one == "idle, Protobuf"));
        assert!(
            !all.iter()
                .any(|one| one.contains("Redis") && one.contains("Protobuf"))
        );
        let of_both = [titles(""), titles("--highest-rate")].concat();
        assert!(of_both.iter().all(|title| all.contains(title)));
    }

    #[test]
    fn each_encoding_has_all_chosen_scenarios() {
        let line = "--scenarios idle,connect --encodings json,protobuf";
        let expected = ["idle", "connect", "idle, Protobuf", "connect, Protobuf"];
        assert_eq!(titles(line), expected);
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
            "--encodings xml",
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

//! The command line of the comparison.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::{scenarios::Scenario, servers::Server};

const DEFAULT_SERVERS: &str = "sous-push,sous-push-postgres,gorush,gorush-grpc";

pub struct Options {
    pub servers: Vec<Server>,
    pub scenarios: Vec<Scenario>,
    pub runs: usize,
    pub devices: u64,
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
        let mut servers = DEFAULT_SERVERS.to_owned();
        let mut shorten = 1;
        let mut options = Self {
            servers: Vec::new(),
            scenarios: Scenario::all(is_quick),
            runs: if is_quick { 1 } else { 5 },
            devices: if is_quick { 40_000 } else { 1_000_000 },
            output: None,
        };
        let mut arguments = arguments.into_iter().filter(|name| name != "--quick");
        while let Some(name) = arguments.next() {
            let value = arguments.next();
            let value = value.with_context(|| format!("{name} needs a value"))?;
            let number = || {
                let number = value.parse::<u64>();
                number.with_context(|| format!("{name} needs a number"))
            };
            match name.as_str() {
                "--servers" => servers = value,
                "--scenarios" => options.keep_scenarios(&value)?,
                "--runs" => options.runs = number()? as usize,
                "--shorten" => shorten = number()?,
                "--connections" => {
                    let connections = number()?;
                    for scenario in &mut options.scenarios {
                        scenario.connections = connections;
                    }
                }
                "--devices" => options.devices = number()?,
                // Cargo runs this in the directory of the app.
                "--output" => options.output = Some(workspace.join(value)),
                _ => bail!("unknown option {name}"),
            }
        }
        let servers = servers.split(',').map(Server::parse);
        options.servers = servers.collect::<anyhow::Result<_>>()?;
        let servers = &options.servers;
        options
            .scenarios
            .retain(|scenario| servers.iter().any(|server| server.can_run(scenario)));
        if options.runs == 0 || shorten == 0 || options.scenarios.is_empty() {
            bail!("there is nothing to run");
        }
        let scenarios = options.scenarios.into_iter();
        options.scenarios = scenarios.map(|one| one.shortened(shorten)).collect();
        Ok(options)
    }

    fn keep_scenarios(&mut self, names: &str) -> anyhow::Result<()> {
        let names: Vec<_> = names.split(',').collect();
        for name in &names {
            if !self.scenarios.iter().any(|scenario| scenario.name == *name) {
                bail!("there is no scenario {name}");
            }
        }
        self.scenarios
            .retain(|scenario| names.contains(&scenario.name));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> anyhow::Result<Options> {
        let arguments = line.split_whitespace().map(str::to_owned);
        Options::from_arguments(arguments, Path::new("/workspace"))
    }

    #[test]
    fn measures_everything_by_default() {
        let options = parse("--bench").unwrap();
        assert_eq!(options.servers.len(), 4);
        assert_eq!(options.scenarios, Scenario::all(false));
        assert_eq!((options.runs, options.devices), (5, 1_000_000));
        assert_eq!(options.output, None);
    }

    #[test]
    fn measures_only_what_is_chosen() {
        let options = parse("--quick --scenarios errors,single --servers sous-push --output new");
        let options = options.unwrap();
        let names: Vec<_> = options.scenarios.iter().map(|one| one.name).collect();
        assert_eq!(names, ["single", "errors"]);
        assert_eq!(options.output, Some("/workspace/new".into()));
        let options = parse("--scenarios single --shorten 3 --connections 64").unwrap();
        let scenario = &options.scenarios[0];
        assert_eq!((scenario.total, scenario.connections), (200_000, 64));
        let options = parse("--servers gorush --runs 2").unwrap();
        assert!(options.scenarios.iter().all(|one| one.is_for_gorush));
        assert_eq!(options.runs, 2);
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        for line in [
            "--unknown 1",
            "--scenarios other",
            "--quick --scenarios single-limit",
            "--servers other",
            "--servers gorush --scenarios single",
            "--runs 0",
            "--shorten 0",
            "--runs",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}

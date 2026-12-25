//! Runs the scenarios one after another, prints the tables, and writes all raw results.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    docker::{self, Container, docker, docker_json},
    options::{Options, cpus},
    saturation::{highest_rate, is_generator_busy, is_generator_the_limit, shortfall},
    scenarios::{HIGHEST_RATE, Metric, Scenario},
    servers::{API_KEY, Server, current_image},
    table::table,
};

const LOAD_IMAGE: &str = "sous-realtime-bench:load";
const DOCKERFILE: &str = "apps/sous-realtime/Dockerfile";

/// For both sides, far above the number of connections.
const OPEN_FILES: &str = "nofile=1048576:1048576";

pub struct Runner {
    options: Options,
    /// The directory of the cgroup of a container, with `{id}` in place of its ID.
    cgroup_pattern: &'static str,
    load_threads: usize,
    output: PathBuf,
    report: Value,
    has_failed_runs: bool,
}

impl Runner {
    pub fn new(options: Options, workspace: &Path) -> anyhow::Result<Self> {
        let info = docker_json(&["info", "--format", "{{json .}}"])?;
        if info["CgroupVersion"] != "2" {
            bail!("Docker must use version 2 of the cgroups");
        }
        let cgroup_pattern = match info["CgroupDriver"].as_str() {
            Some("systemd") => "/host-cgroup/system.slice/docker-{id}.scope",
            _ => "/host-cgroup/docker/{id}",
        };
        let load_cpus = cpus(&options.load_cpus)?;
        check_cpus(&cpus(&options.server_cpus)?, &load_cpus, &info)?;

        if options.builds_images {
            eprintln!("Building the images …");
            let current = current_image();
            let mut images = vec![(LOAD_IMAGE, "bench")];
            if options.servers.iter().any(|one| one.image == current) {
                images.push((&current, ""));
            }
            let dockerfile = workspace.join(DOCKERFILE);
            let paths = (dockerfile.to_str(), workspace.to_str());
            let (dockerfile, context) = paths.0.zip(paths.1).context("the path is not UTF-8")?;
            docker::build(&images, dockerfile, context)?;
        }
        let time = output_of("date", &["-u", "+%Y%m%d%H%M%S"], workspace)?;
        fs::create_dir_all(&options.output)?;
        let output = options.output.join(format!("{time}.json"));
        let report = json!({
            "time": time,
            "commit": output_of("git", &["rev-parse", "HEAD"], workspace)?,
            "has_uncommitted_changes":
                !output_of("git", &["status", "--porcelain"], workspace)?.is_empty(),
            "machine": describe_machine(&info),
            "server_cpus": options.server_cpus,
            "load_cpus": options.load_cpus,
            "server_memory_mb": options.server_memory_mb,
            "payload_bytes": options.payload,
            "p99_limit_ms": options.p99_limit_ms,
            "images": describe_images(&options.servers)?,
            "scenarios": [],
        });
        Ok(Self {
            options,
            cgroup_pattern,
            load_threads: load_cpus.len(),
            output,
            report,
            has_failed_runs: false,
        })
    }

    pub fn run(mut self) -> anyhow::Result<()> {
        for encoding in self.options.encodings.clone() {
            for scenario in self.options.scenarios.clone() {
                if self.options.finds_highest_rate {
                    self.find_highest_rates(&scenario, &encoding)?;
                } else {
                    self.compare(&scenario, &encoding)?;
                }
            }
        }
        eprintln!("All results are in {}", self.output.display());
        if self.has_failed_runs {
            bail!("some runs have failed");
        }
        Ok(())
    }

    fn compare(&mut self, scenario: &Scenario, encoding: &str) -> anyhow::Result<()> {
        let mut runs = Vec::new();
        for (round, server) in self.turns() {
            let label = &self.options.servers[server].label;
            eprintln!(
                "{}, {encoding}, run {}: {label}",
                scenario.title(),
                round + 1
            );
            let result = self.run_once(&self.options.servers[server], scenario, encoding);
            runs.push((server, self.record_failure(result)));
        }
        let warnings = runs
            .iter()
            .filter_map(|(server, run)| self.warning(*server, run));
        let warnings: Vec<_> = warnings.collect();
        self.print(scenario, encoding, scenario.metrics(), &runs, &warnings);
        self.save(scenario, encoding, &runs)
    }

    fn find_highest_rates(&mut self, scenario: &Scenario, encoding: &str) -> anyhow::Result<()> {
        let start = scenario.rate().context("the scenario has no rate")?;
        let mut searches = Vec::new();
        for (round, server) in self.turns() {
            let label = &self.options.servers[server].label;
            eprintln!(
                "{} {encoding}, search {}: {label}",
                scenario.name,
                round + 1
            );
            let mut probes = Vec::new();
            let found = highest_rate(start, |rate| {
                let mut probe = scenario.clone();
                probe.set("--rate", rate);
                // The machine may pause the containers for a moment, so one failure proves little.
                let mut is_sustained = false;
                for _ in 0..2 {
                    let run = self.run_once(&self.options.servers[server], &probe, encoding)?;
                    let shortfall = shortfall(&run, self.options.p99_limit_ms);
                    let verdict = shortfall.as_deref().unwrap_or("sustained");
                    is_sustained = shortfall.is_none();
                    eprintln!("  {rate} messages per second: {verdict}");
                    probes.push(json!({ "rate": rate, "shortfall": shortfall, "run": run }));
                    if is_sustained {
                        break;
                    }
                }
                Ok(is_sustained)
            });
            let best = |rate| {
                let mut sustained = probes.iter().filter(|probe| probe["shortfall"].is_null());
                sustained.find(|probe| probe["rate"] == rate)
            };
            let result = found.map(|rate| {
                let best = rate.and_then(best).map(|probe| probe["run"].clone());
                json!({
                    "highest_rate": rate,
                    "best": best,
                    "is_generator_the_limit": is_generator_the_limit(&probes, rate),
                    "probes": probes,
                })
            });
            searches.push((server, self.record_failure(result)));
        }
        let mut warnings = Vec::new();
        for (server, search) in &searches {
            if search["is_generator_the_limit"] == true {
                let label = &self.options.servers[*server].label;
                warnings.push(format!(
                    "{label}: the generator was busy too, so the server may sustain more"
                ));
            }
        }
        self.print(scenario, encoding, HIGHEST_RATE, &searches, &warnings);
        self.save(scenario, encoding, &searches)
    }

    /// The number of the round and the server of each run.
    fn turns(&self) -> Vec<(usize, usize)> {
        turns(self.options.runs, self.options.servers.len())
    }

    fn run_once(
        &self,
        server: &Server,
        scenario: &Scenario,
        encoding: &str,
    ) -> anyhow::Result<Value> {
        let memory = format!("{}m", self.options.server_memory_mb);
        let mut arguments = strings(&[
            // Only a loopback interface, which the generator shares.
            "--network",
            "none",
            "--cpuset-cpus",
            &self.options.server_cpus,
            "--memory",
            &memory,
            "--memory-swap",
            &memory,
            "--ulimit",
            OPEN_FILES,
            // It would run in the cgroup of the server.
            "--no-healthcheck",
        ]);
        for (name, value) in server.settings(scenario.name) {
            arguments.push("--env".to_owned());
            arguments.push(format!("{name}={value}"));
        }
        arguments.push(server.image.clone());
        let server_container = Container::create("server", &arguments)?;
        server_container.start()?;

        let cgroup = self.cgroup_pattern.replace("{id}", &server_container.id);
        let mut arguments = strings(&[
            "--network",
            &format!("container:{}", server_container.name),
            "--cpuset-cpus",
            &self.options.load_cpus,
            "--ulimit",
            OPEN_FILES,
            "--volume",
            "/sys/fs/cgroup:/host-cgroup:ro",
            LOAD_IMAGE,
        ]);
        let mut load_arguments = scenario.arguments();
        load_arguments.extend(strings(server.load_arguments(scenario.name)));
        load_arguments.extend(strings(&[
            "--api-key",
            API_KEY,
            "--cgroup",
            &cgroup,
            "--encoding",
            encoding,
            "--payload",
            &self.options.payload.to_string(),
            "--threads",
            &self.load_threads.to_string(),
        ]));
        arguments.extend_from_slice(&load_arguments);
        let load_container = Container::create("load", &arguments)?;
        let result = load_container.run();
        let result = result
            .with_context(|| format!("the log of the server: {:?}", server_container.logs()))?;
        let mut result: Value = serde_json::from_str(&result)?;
        result["load_arguments"] = json!(load_arguments);
        Ok(result)
    }

    fn record_failure(&mut self, result: anyhow::Result<Value>) -> Value {
        result.unwrap_or_else(|error| {
            self.has_failed_runs = true;
            eprintln!("  failed: {error:#}");
            json!({ "error": format!("{error:#}") })
        })
    }

    fn warning(&self, server: usize, run: &Value) -> Option<String> {
        let label = &self.options.servers[server].label;
        if let Some(error) = run["error"].as_str() {
            return Some(format!("{label}: a run has failed: {error}"));
        }
        if is_generator_busy(run) {
            return Some(format!(
                "{label}: the generator was the bottleneck of a run"
            ));
        }
        let problems = run["problems"]
            .as_object()
            .filter(|problems| !problems.is_empty())?;
        Some(format!("{label}: {}", json!(problems)))
    }

    fn print(
        &self,
        scenario: &Scenario,
        encoding: &str,
        metrics: &[Metric],
        runs: &[(usize, Value)],
        warnings: &[String],
    ) {
        println!("\n### {}: {}\n", scenario.title(), scenario.description);
        let options = scenario.arguments()[1..].join(" ");
        println!("{encoding}, {} bytes, `{options}`\n", self.options.payload);
        let servers = self.options.servers.iter().enumerate();
        let columns: Vec<_> = servers
            .map(|(index, server)| {
                let own = runs.iter().filter(|(server, _)| *server == index);
                (server.label.as_str(), own.map(|(_, run)| run).collect())
            })
            .collect();
        println!("{}", table(metrics, &columns));
        for warning in warnings {
            println!("- {warning}");
        }
    }

    /// Writes the file after each scenario, so that an interrupted comparison leaves something.
    fn save(
        &mut self,
        scenario: &Scenario,
        encoding: &str,
        runs: &[(usize, Value)],
    ) -> anyhow::Result<()> {
        let servers = &self.options.servers;
        let settings = servers.iter().map(|server| server.to_json(scenario.name));
        let runs = runs
            .iter()
            .map(|(server, run)| json!({ "server": servers[*server].label, "result": run }));
        let scenario = json!({
            "scenario": scenario.name,
            "title": scenario.title(),
            "encoding": encoding,
            "servers": settings.collect::<Vec<_>>(),
            "runs": runs.collect::<Vec<_>>(),
        });
        let scenarios = self.report["scenarios"].as_array_mut();
        scenarios
            .context("the report has scenarios")?
            .push(scenario);
        fs::write(&self.output, format!("{:#}\n", self.report))?;
        Ok(())
    }
}

fn turns(rounds: usize, servers: usize) -> Vec<(usize, usize)> {
    let turns = (0..rounds).flat_map(|round| {
        (0..servers).map(move |turn| {
            let is_reversed = round % 2 == 1;
            (
                round,
                if is_reversed {
                    servers - 1 - turn
                } else {
                    turn
                },
            )
        })
    });
    turns.collect()
}

fn check_cpus(server: &[u64], load: &[u64], info: &Value) -> anyhow::Result<()> {
    let available = info["NCPU"].as_u64().unwrap_or_default();
    if server.iter().any(|cpu| load.contains(cpu)) {
        bail!("the server and the generator need different CPUs");
    }
    if server.iter().chain(load).any(|&cpu| cpu >= available) {
        bail!("Docker has only {available} CPUs");
    }
    if (server.len() + load.len()) as u64 == available {
        eprintln!("No CPU is left for the rest of the machine, which makes the results noisy.");
    }
    Ok(())
}

/// Nothing that identifies the machine or names what else runs on it, because results may be
/// published.
fn describe_machine(info: &Value) -> Value {
    let processor = if cfg!(target_os = "macos") {
        output_text(Command::new("sysctl").args(["-n", "machdep.cpu.brand_string"]))
    } else {
        let table = fs::read_to_string("/proc/cpuinfo").ok();
        table.and_then(|table| {
            let mut lines = table.lines();
            let line = lines.find(|line| line.starts_with("model name"))?;
            Some(line.split_once(':')?.1.trim().to_owned())
        })
    };
    json!({
        "processor": processor,
        "host_cpus": std::thread::available_parallelism().ok().map(usize::from),
        "host_system": std::env::consts::OS,
        "docker_cpus": info["NCPU"],
        "docker_memory_bytes": info["MemTotal"],
        "docker_version": info["ServerVersion"],
        "docker_system": info["OperatingSystem"],
        "kernel": info["KernelVersion"],
        "architecture": info["Architecture"],
        "other_running_containers": info["ContainersRunning"],
    })
}

fn describe_images(servers: &[Server]) -> anyhow::Result<Value> {
    let mut images = vec![LOAD_IMAGE];
    for server in servers {
        if !images.contains(&server.image.as_str()) {
            images.push(&server.image);
        }
    }
    let describe = |image: &str| {
        let is_missing = docker(&["image", "inspect", image]).is_err();
        if is_missing {
            docker(&["pull", "--quiet", image])?;
        }
        let details = docker_json(&["image", "inspect", "--format", "{{json .}}", image])?;
        Ok(json!({
            "image": image,
            "id": details["Id"],
            "bytes": details["Size"],
            "version": details.pointer("/Config/Labels/org.opencontainers.image.version"),
        }))
    };
    let images = images.into_iter().map(describe);
    Ok(Value::Array(images.collect::<anyhow::Result<_>>()?))
}

fn output_of(program: &str, arguments: &[&str], directory: &Path) -> anyhow::Result<String> {
    let mut command = Command::new(program);
    command.args(arguments).current_dir(directory);
    output_text(&mut command).with_context(|| format!("{program} failed"))
}

fn output_text(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    output.status.success().then_some(text)
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_take_turns_in_alternating_order() {
        let order = |rounds, servers| {
            let turns = turns(rounds, servers).into_iter();
            turns.map(|(_, server)| server).collect::<Vec<_>>()
        };
        assert_eq!(order(3, 2), [0, 1, 1, 0, 0, 1]);
        assert_eq!(order(2, 1), [0, 0]);
    }

    #[test]
    fn checks_the_cpus() {
        let info = json!({ "NCPU": 4 });
        assert!(check_cpus(&[0, 1], &[2], &info).is_ok());
        assert!(check_cpus(&[0, 1], &[1, 2], &info).is_err());
        assert!(check_cpus(&[0, 1], &[2, 4], &info).is_err());
    }
}

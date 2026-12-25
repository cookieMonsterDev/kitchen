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
    servers::{API_KEY, REDIS_IMAGE, Server, checkout, own_image},
    table::table,
};

const DOCKERFILE: &str = "apps/sous-realtime/Dockerfile";

/// For both sides, far above the number of connections.
const OPEN_FILES: &str = "nofile=1048576:1048576";

/// Far more than it needs.
const REDIS_MEMORY_MB: u64 = 1024;

pub struct Runner {
    options: Options,
    /// The directory of the cgroup of a container, with `{id}` in place of its ID.
    cgroup_pattern: &'static str,
    server_cpus: Vec<u64>,
    load_image: String,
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
        let most_nodes = options.scenarios.iter().map(|one| one.nodes).max();
        let most_nodes = most_nodes.unwrap_or(1);
        let (server_cpus, load_cpus) = (cpus(&options.server_cpus)?, cpus(&options.load_cpus)?);
        let redis_cpus = if most_nodes > 1 {
            cpus(&options.redis_cpus)?
        } else {
            Vec::new()
        };
        check_cpus(&[&server_cpus, &load_cpus, &redis_cpus], &info)?;
        if server_cpus.len() % most_nodes != 0 {
            bail!("each of the {most_nodes} nodes needs the same number of CPUs");
        }

        let load_image = own_image("load");
        if options.builds_images {
            eprintln!("Building the images …");
            let current = own_image("server");
            let mut images = vec![(load_image.as_str(), "bench")];
            if options.servers.iter().any(|one| one.image == current) {
                images.push((&current, ""));
            }
            let dockerfile = workspace.join(DOCKERFILE);
            let paths = (dockerfile.to_str(), workspace.to_str());
            let (dockerfile, context) = paths.0.zip(paths.1).context("the path is not UTF-8")?;
            let build_argument = format!("CHECKOUT={}", checkout());
            docker::build(&images, dockerfile, &build_argument, context)?;
        }
        let mut images = vec![load_image.as_str()];
        images.extend(options.servers.iter().map(|server| server.image.as_str()));
        if most_nodes > 1 {
            images.push(REDIS_IMAGE);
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
            "redis_cpus": (most_nodes > 1).then_some(&options.redis_cpus),
            "server_memory_mb": options.server_memory_mb,
            "payload_bytes": options.payload,
            "p99_limit_ms": options.p99_limit_ms,
            "images": describe_images(&images)?,
            "scenarios": [],
        });
        Ok(Self {
            options,
            cgroup_pattern,
            server_cpus,
            load_image,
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
        self.print(scenario, encoding, &scenario.metrics(), &runs, &warnings);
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
        let nodes = scenario.nodes;
        // The first one has only a loopback interface, which all others share.
        let mut containers: Vec<Container> = Vec::new();
        let cgroup = |container: &Container| self.cgroup_pattern.replace("{id}", &container.id);
        let redis_cgroup = if nodes > 1 {
            let mut arguments = limits(None, &self.options.redis_cpus, REDIS_MEMORY_MB);
            arguments.extend(strings(&[REDIS_IMAGE, "redis-server"]));
            // The snapshots of its default settings would take time in some runs.
            arguments.extend(strings(&["--save", "", "--appendonly", "no"]));
            let redis = Container::create("redis", &arguments)?;
            redis.start()?;
            let cgroup = cgroup(&redis);
            containers.push(redis);
            Some(cgroup)
        } else {
            None
        };
        let cpus_of_nodes = self.server_cpus.chunks(self.server_cpus.len() / nodes);
        let mut cgroups = Vec::new();
        for (node, (cpus, role)) in cpus_of_nodes.zip(["server", "server-2"]).enumerate() {
            let cpus = cpus.iter().map(u64::to_string).collect::<Vec<_>>();
            let memory = self.options.server_memory_mb / nodes as u64;
            let mut arguments = limits(containers.first(), &cpus.join(","), memory);
            for (name, value) in server.settings(scenario, node) {
                arguments.push("--env".to_owned());
                arguments.push(format!("{name}={value}"));
            }
            arguments.push(server.image.clone());
            let container = Container::create(role, &arguments)?;
            container.start()?;
            cgroups.push(cgroup(&container));
            containers.push(container);
        }

        let mut arguments = strings(&[
            "--network",
            &format!("container:{}", containers[0].name),
            "--cpuset-cpus",
            &self.options.load_cpus,
            "--ulimit",
            OPEN_FILES,
            "--volume",
            "/sys/fs/cgroup:/host-cgroup:ro",
            &self.load_image,
        ]);
        let mut load_arguments = scenario.arguments();
        load_arguments.extend(server.load_arguments(scenario));
        load_arguments.extend(strings(&[
            "--api-key",
            API_KEY,
            "--cgroup",
            &cgroups.join(","),
            "--encoding",
            encoding,
            "--payload",
            &scenario.payload(self.options.payload).to_string(),
            "--threads",
            &self.load_threads.to_string(),
        ]));
        if let Some(cgroup) = redis_cgroup {
            load_arguments.extend(["--redis-cgroup".to_owned(), cgroup]);
        }
        arguments.extend_from_slice(&load_arguments);
        let load_container = Container::create("load", &arguments)?;
        let result = load_container.run().with_context(|| {
            let logs = containers.iter().map(Container::logs);
            format!("the logs of the server: {:?}", logs.collect::<Vec<_>>())
        })?;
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
        let payload = scenario.payload(self.options.payload);
        println!("{encoding}, {payload} bytes, `{options}`\n");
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
        let settings = servers.iter().map(|server| server.to_json(scenario));
        let runs = runs
            .iter()
            .map(|(server, run)| json!({ "server": servers[*server].label, "result": run }));
        let scenario = json!({
            "scenario": scenario.name,
            "title": scenario.title(),
            "nodes": scenario.nodes,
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

/// The options of a container that is measured.
fn limits(network_of: Option<&Container>, cpus: &str, memory_mb: u64) -> Vec<String> {
    let network = network_of.map(|container| format!("container:{}", container.name));
    let memory = format!("{memory_mb}m");
    strings(&[
        "--network",
        network.as_deref().unwrap_or("none"),
        "--cpuset-cpus",
        cpus,
        "--memory",
        &memory,
        "--memory-swap",
        &memory,
        "--ulimit",
        OPEN_FILES,
        // It would run in the same cgroup.
        "--no-healthcheck",
    ])
}

fn check_cpus(sets: &[&[u64]], info: &Value) -> anyhow::Result<()> {
    let available = info["NCPU"].as_u64().unwrap_or_default();
    let mut all = sets.concat();
    let needed = all.len();
    all.sort_unstable();
    all.dedup();
    if all.len() < needed {
        bail!("the server, the generator and Redis need different CPUs");
    }
    if all.last().is_some_and(|&cpu| cpu >= available) {
        bail!("Docker has only {available} CPUs");
    }
    if needed as u64 == available {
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

fn describe_images(images: &[&str]) -> anyhow::Result<Value> {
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
    let is_first = |index: usize| !images[..index].contains(&images[index]);
    let different = (0..images.len()).filter(|&index| is_first(index));
    let images = different.map(|index| describe(images[index]));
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
        assert!(check_cpus(&[&[0, 1], &[2], &[]], &info).is_ok());
        assert!(check_cpus(&[&[0, 1], &[1, 2]], &info).is_err());
        assert!(check_cpus(&[&[0, 1], &[2], &[2]], &info).is_err());
        assert!(check_cpus(&[&[0, 1], &[2, 4]], &info).is_err());
    }
}

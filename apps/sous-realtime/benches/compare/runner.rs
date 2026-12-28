//! Runs the scenarios one after another, prints their results, and keeps them in files.

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    docker::{self, Container, Containers, docker, docker_json},
    options::{Options, cpus},
    report::{self, Measured},
    results::{Results, file_of_run},
    saturation::{P99_LIMIT_MS, Start, highest_rate, is_generator_busy_near, shortfall},
    scenarios::{Load, Scenario},
    servers::{API_KEY, LOAD_IMAGE, REDIS_IMAGE, SERVER_IMAGE, Server},
};

const DOCKERFILE: &str = "apps/sous-realtime/Dockerfile";

/// For both sides, far above the number of connections.
const OPEN_FILES: &str = "nofile=1048576:1048576";

/// Of all nodes together.
const SERVER_MEMORY_MB: u64 = 4096;

/// Far more than it needs.
const REDIS_MEMORY_MB: u64 = 1024;

pub struct Runner {
    options: Options,
    /// The directory of the cgroup of a container, with `{id}` in place of its ID.
    cgroup_pattern: &'static str,
    server_cpus: Vec<u64>,
    load_threads: usize,
    /// By their names. Containers are started by the ID, because another image can get the same name
    /// at any time.
    image_ids: BTreeMap<String, String>,
    results: Results,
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

        let time = output_of("date", &["-u", "+%Y%m%d%H%M%S"], workspace)?;
        let default_output = || workspace.join("target/sous-realtime-benchmark").join(&time);
        let results = Results {
            directory: options.output.clone().unwrap_or_else(default_output),
        };
        let mut built = BTreeMap::new();
        if results.exist() {
            eprintln!("Going on with the same images, and what is not measured yet.");
        } else {
            eprintln!("Building the images …");
            let mut images = vec![(LOAD_IMAGE, "bench")];
            if options.servers.iter().any(|one| one.image == SERVER_IMAGE) {
                images.push((SERVER_IMAGE, "sous-realtime"));
            }
            built = docker::build(&images, &workspace.join(DOCKERFILE), workspace)?;
        }
        let mut images = vec![LOAD_IMAGE];
        images.extend(options.servers.iter().map(|server| server.image.as_str()));
        if most_nodes > 1 {
            images.push(REDIS_IMAGE);
        }
        let images = describe_images(&images, &built)?;
        let image_ids = images.iter().map(|(name, image)| {
            let id = image["id"].as_str().context("an image has no ID")?;
            Ok((name.clone(), id.to_owned()))
        });
        let image_ids = image_ids.collect::<anyhow::Result<_>>()?;
        results.add_call(json!({
            "time": time,
            "arguments": without_output(std::env::args().skip(1)),
            "commit": output_of("git", &["rev-parse", "HEAD"], workspace)?,
            "has_uncommitted_changes":
                !output_of("git", &["status", "--porcelain"], workspace)?.is_empty(),
            "machine": describe_machine(&info),
            "images": images,
        }))?;
        let output = results.directory.strip_prefix(workspace);
        let output = output.unwrap_or(&results.directory).display();
        eprintln!("The results go to {output}");
        eprintln!("After an interruption, add `--output {output}` to the command to go on.");
        Ok(Self {
            options,
            cgroup_pattern,
            server_cpus,
            load_threads: load_cpus.len(),
            image_ids,
            results,
            has_failed_runs: false,
        })
    }

    pub fn run(mut self) -> anyhow::Result<()> {
        let scenarios = std::mem::take(&mut self.options.scenarios);
        let count = scenarios.len();
        let (mut measured, mut details) = (Vec::new(), String::new());
        for (index, scenario) in scenarios.into_iter().enumerate() {
            eprintln!("{} ({} of {count})", scenario.title(), index + 1);
            let runs = self.measure(&scenario)?;
            let one = Measured { scenario, runs };
            let own = one.details(&self.options.servers);
            println!("\n{own}");
            details += &format!("{own}\n");
            measured.push(one);
            let documentation = report::documentation(&self.options.servers, &measured);
            self.results.write(Path::new("details.md"), &details)?;
            self.results
                .write(Path::new("documentation.md"), &documentation)?;
        }
        eprintln!(
            "All results are in {}, and the tables for the documentation in documentation.md there",
            self.results.directory.display()
        );
        if self.has_failed_runs {
            bail!("some runs have failed. With --output, the same command repeats only those");
        }
        Ok(())
    }

    /// Runs all servers in turns, except where an earlier call already has. Returns the number of
    /// the server and the result of each run.
    fn measure(&mut self, scenario: &Scenario) -> anyhow::Result<Vec<(usize, Value)>> {
        let mut runs: Vec<(usize, Value)> = Vec::new();
        for (round, index) in turns(self.options.runs, self.options.servers.len()) {
            let server = &self.options.servers[index];
            let (file, setup) = (
                file_of_run(scenario, round, index),
                self.setup(server, scenario),
            );
            if let Some(result) = self.results.find(&file, &setup)? {
                runs.push((index, result));
                continue;
            }
            eprintln!(
                "  run {} of {}: {}",
                round + 1,
                self.options.runs,
                server.label
            );
            let result = if scenario.load == Load::Highest {
                let mut earlier = runs.iter().rev().filter(|(other, _)| *other == index);
                let last = earlier.find_map(|(_, search)| search["highest_rate"].as_u64());
                self.find_highest_rate(server, scenario, last)
            } else {
                self.run_once(server, scenario)
            };
            let result = match result {
                Ok(result) => {
                    self.results.keep(&file, &setup, &result)?;
                    result
                }
                Err(error) => {
                    eprintln!("  failed: {error:#}");
                    self.has_failed_runs = true;
                    json!({ "error": format!("{error:#}") })
                }
            };
            runs.push((index, result));
        }
        Ok(runs)
    }

    /// All that the result of a run depends on, besides the machine.
    fn setup(&self, server: &Server, scenario: &Scenario) -> Value {
        let has_redis = scenario.nodes > 1;
        json!({
            "scenario": scenario.title(),
            "server": server.label,
            "settings_of_nodes": server.settings_of_nodes(scenario),
            "load_arguments": load_arguments(server, scenario, self.load_threads),
            "server_image": self.image_ids[&server.image],
            "load_image": self.image_ids[LOAD_IMAGE],
            "redis_image": has_redis.then(|| &self.image_ids[REDIS_IMAGE]),
            "server_cpus": self.options.server_cpus,
            "load_cpus": self.options.load_cpus,
            "redis_cpus": has_redis.then_some(&self.options.redis_cpus),
            "server_memory_mb": SERVER_MEMORY_MB,
            "p99_limit_ms": (scenario.load == Load::Highest).then_some(P99_LIMIT_MS),
        })
    }

    /// Begins near the result of an earlier search if there is one.
    fn find_highest_rate(
        &self,
        server: &Server,
        scenario: &Scenario,
        earlier: Option<u64>,
    ) -> anyhow::Result<Value> {
        let start = match earlier {
            Some(rate) => Start::near(rate),
            None => Start::at(scenario.rate().context("the scenario has no rate")?),
        };
        let mut probes: Vec<Value> = Vec::new();
        let highest = highest_rate(start, |rate| {
            let mut probe = scenario.clone();
            probe.set("--rate", rate);
            let run = self.run_once(server, &probe)?;
            let shortfall = shortfall(&run);
            let verdict = shortfall.as_deref().unwrap_or("sustained");
            eprintln!("    {rate} messages per second: {verdict}");
            let is_sustained = shortfall.is_none();
            probes.push(json!({ "rate": rate, "shortfall": shortfall, "run": run }));
            Ok(is_sustained)
        })?;
        let mut sustained = probes.iter().filter(|probe| probe["shortfall"].is_null());
        let best = sustained.find(|probe| probe["rate"].as_u64() == highest);
        Ok(json!({
            "highest_rate": highest,
            "best": best.map(|probe| &probe["run"]),
            "is_generator_the_limit": is_generator_busy_near(&probes, highest),
            "probes": probes,
        }))
    }

    fn run_once(&self, server: &Server, scenario: &Scenario) -> anyhow::Result<Value> {
        let nodes = scenario.nodes;
        // The first one has only a loopback interface, which all others share.
        let mut containers = Containers::default();
        let start = |container: &Container| {
            container.start()?;
            anyhow::Ok(self.cgroup_pattern.replace("{id}", &container.id))
        };
        let redis_cgroup = if nodes > 1 {
            let mut arguments = limits(None, &self.options.redis_cpus, REDIS_MEMORY_MB);
            arguments.extend(strings(&[&self.image_ids[REDIS_IMAGE], "redis-server"]));
            // The snapshots of its default settings would take time in some runs.
            arguments.extend(strings(&["--save", "", "--appendonly", "no"]));
            Some(start(containers.create("redis", &arguments)?)?)
        } else {
            None
        };
        let cpus_of_nodes = self.server_cpus.chunks(self.server_cpus.len() / nodes);
        let mut cgroups = Vec::new();
        for (node, (cpus, role)) in cpus_of_nodes.zip(["server", "server-2"]).enumerate() {
            let cpus = cpus.iter().map(u64::to_string).collect::<Vec<_>>();
            let memory = SERVER_MEMORY_MB / nodes as u64;
            let mut arguments = limits(containers.first(), &cpus.join(","), memory);
            for (name, value) in server.settings(scenario, node) {
                arguments.push("--env".to_owned());
                arguments.push(format!("{name}={value}"));
            }
            arguments.push(self.image_ids[&server.image].clone());
            cgroups.push(start(containers.create(role, &arguments)?)?);
        }

        let network = containers.first().context("a server has started")?;
        let mut arguments = strings(&[
            "--network",
            &format!("container:{}", network.name),
            "--cpuset-cpus",
            &self.options.load_cpus,
            "--ulimit",
            OPEN_FILES,
            "--volume",
            "/sys/fs/cgroup:/host-cgroup:ro",
            &self.image_ids[LOAD_IMAGE],
        ]);
        arguments.extend(load_arguments(server, scenario, self.load_threads));
        arguments.extend(["--cgroup".to_owned(), cgroups.join(",")]);
        if let Some(cgroup) = redis_cgroup {
            arguments.extend(["--redis-cgroup".to_owned(), cgroup]);
        }
        let result = containers.create("load", &arguments)?.run();
        let result = result.with_context(|| format!("the logs: {:?}", containers.logs()))?;
        Ok(serde_json::from_str(&result)?)
    }
}

/// The command line of the load generator, without what is new in each run. Later options replace
/// earlier ones, so those of the scenario, which `--set` changes, come last.
fn load_arguments(server: &Server, scenario: &Scenario, threads: usize) -> Vec<String> {
    let mut arguments = strings(&[
        scenario.workload.name(),
        "--api-key",
        API_KEY,
        "--encoding",
        scenario.encoding.name(),
        "--threads",
        &threads.to_string(),
    ]);
    arguments.extend(server.load_arguments(scenario));
    arguments.extend(scenario.arguments());
    arguments
}

/// The number of the round and the server of each run.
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

/// The path of the results may contain the name of a user.
fn without_output(arguments: impl Iterator<Item = String>) -> Vec<String> {
    let mut arguments: Vec<_> = arguments.collect();
    if let Some(option) = arguments.iter().position(|name| name == "--output") {
        arguments.drain(option..(option + 2).min(arguments.len()));
    }
    arguments
}

/// By their names. For those that were just built, the ID says which image is meant.
fn describe_images(
    names: &[&str],
    built: &BTreeMap<&str, String>,
) -> anyhow::Result<BTreeMap<String, Value>> {
    let describe = |name: &&str| {
        let image = built.get(name).map_or(*name, String::as_str);
        let is_missing = docker(&["image", "inspect", image]).is_err();
        if is_missing {
            docker(&["pull", "--quiet", image])?;
        }
        let details = docker_json(&["image", "inspect", "--format", "{{json .}}", image])?;
        let description = json!({
            "id": details["Id"],
            "bytes": details["Size"],
            "version": details.pointer("/Config/Labels/org.opencontainers.image.version"),
        });
        Ok(((*name).to_owned(), description))
    };
    names.iter().map(describe).collect()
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
    use crate::scenarios::Workload;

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
    fn what_the_command_line_sets_replaces_the_rest() {
        let server = Server::parse("sous-realtime").unwrap();
        for mut scenario in Scenario::all(false) {
            let value = |scenario: &Scenario, name: &str| {
                let arguments = load_arguments(&server, scenario, 2);
                let place = arguments.iter().rposition(|one| one == name).unwrap();
                arguments[place + 1].clone()
            };
            let is_activity = scenario.workload == Workload::Activity;
            let payload = if is_activity { "43" } else { "128" };
            assert_eq!(value(&scenario, "--payload"), payload);
            assert_eq!(value(&scenario, "--threads"), "2");
            scenario.set("--payload", 1024);
            scenario.set("--threads", 1);
            assert_eq!(value(&scenario, "--payload"), "1024");
            assert_eq!(value(&scenario, "--threads"), "1");
        }
    }

    #[test]
    fn keeps_no_paths() {
        let keep = |line: &str| without_output(line.split(' ').map(str::to_owned));
        assert_eq!(
            keep("--quick --output /a --runs 2"),
            ["--quick", "--runs", "2"]
        );
        assert_eq!(keep("--complete"), ["--complete"]);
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

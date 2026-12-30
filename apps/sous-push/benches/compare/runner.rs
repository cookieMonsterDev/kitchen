//! Runs the scenarios one after another, prints their results, and keeps them in files.

use std::{
    collections::BTreeMap,
    path::Path,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    docker::{self, Container, Volume, docker, docker_json},
    limit,
    options::Options,
    report::{self, Measured},
    results::Results,
    scenarios::{Load, Provider, Scenario, TARGET_RATE},
    servers::{
        KEYS_DIRECTORY, Kind, LOAD_IMAGE, POSTGRES_IMAGE, POSTGRES_PASSWORD, PROVIDER_NAMES,
        SERVER_IMAGE, SIMULATOR_IMAGE, Server,
    },
};

const DOCKERFILE: &str = "apps/sous-push/Dockerfile";

const CONTROL_PORT: u16 = 8081;

/// So that a peak is measured and not hidden. It is far more than the target. With 512 MB, Gorush is
/// killed when it gets single messages for FCM from many connections.
const SERVER_MEMORY_MB: u64 = 2048;

/// More than the number of connections.
const OPEN_FILES: &str = "nofile=65536:65536";

/// Where a search for the highest rate begins.
const FIRST_RATE: u64 = 4 * TARGET_RATE;

const START_PATIENCE: Duration = Duration::from_secs(60);

/// The CPUs of Docker for each container.
struct Cpus {
    server: &'static str,
    database: Option<&'static str>,
    simulator: &'static str,
    generator: &'static str,
}

const NEEDED_CPUS: u64 = 6;

impl Cpus {
    fn of(server: &Server) -> Self {
        if server.has_postgres() {
            Self {
                server: "0-1",
                database: Some("2"),
                simulator: "3-4",
                generator: "5",
            }
        } else {
            Self {
                server: "0-1",
                database: None,
                simulator: "2-3",
                generator: "4-5",
            }
        }
    }
}

pub struct Runner {
    options: Options,
    /// The directory of the cgroup of a container, with `{id}` in place of its ID.
    cgroup_pattern: &'static str,
    /// By their names. Containers are started by the ID, because another image can get the same name
    /// at any time.
    image_ids: BTreeMap<String, String>,
    /// Databases with registered devices, by the image and kind of the server and the provider.
    prepared: BTreeMap<(String, Kind, Provider), Volume>,
    network: String,
    /// Of the simulated accounts. Each start of the simulator writes new ones, except for the VAPID key,
    /// because the devices of the web are registered with it.
    keys: Volume,
    results: Results,
    has_failed_runs: bool,
}

/// The containers of a run, in the order in which they are removed.
struct Started {
    server: Container,
    database: Option<Container>,
    simulator: Container,
}

impl Runner {
    pub fn new(options: Options, workspace: &Path) -> anyhow::Result<Self> {
        let info = docker_json(&["info", "--format", "{{json .}}"])?;
        if info["CgroupVersion"] != "2" {
            bail!("Docker must use version 2 of the cgroups");
        }
        if info["NCPU"].as_u64() < Some(NEEDED_CPUS) {
            bail!("Docker needs {NEEDED_CPUS} CPUs");
        }
        let cgroup_pattern = match info["CgroupDriver"].as_str() {
            Some("systemd") => "/host-cgroup/system.slice/docker-{id}.scope",
            _ => "/host-cgroup/docker/{id}",
        };

        let time = output_of("date", &["-u", "+%Y%m%d%H%M%S"], workspace)?;
        let default_output = || workspace.join("target/sous-push-benchmark").join(&time);
        let results = Results {
            directory: options.output.clone().unwrap_or_else(default_output),
        };
        let mut built = BTreeMap::new();
        if results.exist() {
            eprintln!("Going on with the same images, and what is not measured yet.");
        } else {
            eprintln!("Building the images …");
            let mut images = vec![(SIMULATOR_IMAGE, "simulator"), (LOAD_IMAGE, "bench")];
            if options.servers.iter().any(|one| one.image == SERVER_IMAGE) {
                images.push((SERVER_IMAGE, "sous-push"));
            }
            built = docker::build(&images, &workspace.join(DOCKERFILE), workspace)?;
        }
        let mut images = vec![SIMULATOR_IMAGE, LOAD_IMAGE];
        images.extend(options.servers.iter().map(|server| server.image.as_str()));
        if options.servers.iter().any(|server| !server.is_gorush()) {
            images.push(POSTGRES_IMAGE);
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
            image_ids,
            prepared: BTreeMap::new(),
            network: docker::create_network()?,
            keys: Volume::create("keys")?,
            results,
            has_failed_runs: false,
        })
    }

    pub fn run(mut self) -> anyhow::Result<()> {
        let scenarios = std::mem::take(&mut self.options.scenarios);
        let count = scenarios.len();
        let (mut measured, mut details) = (Vec::new(), String::new());
        for (index, scenario) in scenarios.into_iter().enumerate() {
            eprintln!("{} ({} of {count})", scenario.name, index + 1);
            let runs = self.measure(&scenario)?;
            let one = Measured { scenario, runs };
            let own = one.details(&self.options.servers);
            println!("\n{own}");
            details += &format!("{own}\n");
            measured.push(one);
            let documentation = report::documentation(&self.options.servers, &measured);
            self.results.write("details.md", &details)?;
            self.results.write("documentation.md", &documentation)?;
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

    /// Runs all servers in turns, except where an earlier call already has. Returns the number of the
    /// server and the result of each run.
    fn measure(&mut self, scenario: &Scenario) -> anyhow::Result<Vec<(usize, Value)>> {
        let servers = self.options.servers.clone();
        let able = (0..servers.len()).filter(|index| servers[*index].can_run(scenario));
        let able: Vec<_> = able.collect();
        let mut runs = Vec::new();
        for (round, index) in turns(self.options.runs, &able) {
            let server = &servers[index];
            let file = format!(
                "{}/run-{}-server-{}.json",
                scenario.name,
                round + 1,
                index + 1
            );
            let setup = self.setup(server, scenario);
            if let Some(result) = self.results.find(&file, &setup)? {
                runs.push((index, result));
                continue;
            }
            let (run, all) = (round + 1, self.options.runs);
            eprintln!("  run {run} of {all}: {}", server.label);
            let result = match self.result_of(server, scenario) {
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
        let cpus = Cpus::of(server);
        json!({
            "server": server.label,
            "settings": server.settings(scenario),
            "load": scenario.arguments(),
            "devices": self.options.devices,
            "server_image": self.image_ids[&server.image],
            "simulator_image": self.image_ids[SIMULATOR_IMAGE],
            "load_image": self.image_ids[LOAD_IMAGE],
            "server_cpus": cpus.server,
            "database_cpus": cpus.database,
            "simulator_cpus": cpus.simulator,
            "generator_cpus": cpus.generator,
            "server_memory_mb": SERVER_MEMORY_MB,
        })
    }

    fn result_of(&mut self, server: &Server, scenario: &Scenario) -> anyhow::Result<Value> {
        if scenario.load != Load::Highest {
            return self.run_once(server, scenario);
        }
        limit::find(FIRST_RATE, |rate| {
            let run = self.run_once(server, &scenario.at_rate(rate))?;
            eprintln!("    {rate}: {}", run["deliveries"]["per_second"]);
            Ok(run)
        })
    }

    fn run_once(&mut self, server: &Server, scenario: &Scenario) -> anyhow::Result<Value> {
        let data = match server.is_gorush() {
            true => None,
            false => Some(self.copy_of_devices(server, scenario)?),
        };
        let started = self.start(server, scenario, data.as_ref())?;
        let mut arguments = vec![
            "--volume".to_owned(),
            "/sys/fs/cgroup:/host-cgroup:ro".to_owned(),
            self.image_ids[LOAD_IMAGE].clone(),
            "run".to_owned(),
        ];
        arguments.extend(scenario.arguments());
        let mut cgroups = vec![
            ("server", &started.server),
            ("simulator", &started.simulator),
        ];
        cgroups.extend(started.database.as_ref().map(|one| ("database", one)));
        for (role, container) in cgroups {
            let cgroup = self.cgroup_pattern.replace("{id}", &container.id);
            arguments.extend(["--cgroup".to_owned(), format!("{role}={cgroup}")]);
        }
        let result = self.load(server, arguments)?.run();
        let result = result.with_context(|| started.logs())?;
        serde_json::from_str(&result).context("the generator printed no result")
    }

    /// The generator with these last arguments. The options of Docker come before the image.
    fn load(&self, server: &Server, arguments: Vec<String>) -> anyhow::Result<Container> {
        let (target, port) = server.target();
        let mut all = self.options_of("load", Cpus::of(server).generator);
        all.extend(arguments);
        all.extend(strings(&[
            "--target",
            target,
            "--server",
            &format!("server:{port}"),
            "--control",
            &format!("simulator:{CONTROL_PORT}"),
            "--devices",
            &self.options.devices.to_string(),
        ]));
        Container::create("load", &all)
    }

    /// Starts everything but the generator, which waits until the server is ready.
    fn start(
        &self,
        server: &Server,
        scenario: &Scenario,
        data: Option<&Volume>,
    ) -> anyhow::Result<Started> {
        let cpus = Cpus::of(server);
        let mut arguments = self.options_of("simulator", cpus.simulator);
        for name in PROVIDER_NAMES {
            arguments.extend(strings(&["--network-alias", name]));
        }
        arguments.extend(strings(&[
            &format!("--volume={}:{KEYS_DIRECTORY}", self.keys.name),
            &self.image_ids[SIMULATOR_IMAGE],
            "--credentials",
            KEYS_DIRECTORY,
            "--listen",
            "0.0.0.0:443",
            "--control",
            &format!("0.0.0.0:{CONTROL_PORT}"),
        ]));
        let simulator = Container::create("simulator", &arguments)?;
        simulator.start()?;
        // It prints this after it has written the keys.
        wait_until("the simulator has started", &simulator, || {
            simulator.logs().contains("control: ")
        })?;

        let mut database = None;
        let mut settings = server.settings(scenario);
        if let Some(data) = data.filter(|_| server.has_postgres()) {
            let mut arguments = self.options_of("database", cpus.database.unwrap_or_default());
            arguments.extend(strings(&[
                &format!("--volume={}:/var/lib/postgresql", data.name),
                "--shm-size=256m",
                &format!("--env=POSTGRES_PASSWORD={POSTGRES_PASSWORD}"),
                &self.image_ids[POSTGRES_IMAGE],
            ]));
            let container = Container::create("database", &arguments)?;
            container.start()?;
            // While it creates its files, it listens only on a socket.
            wait_until("PostgreSQL has started", &container, || {
                container.can(&["pg_isready", "--host=127.0.0.1", "--username=postgres"])
            })?;
            let url = format!("postgres://postgres:{POSTGRES_PASSWORD}@database:5432/postgres");
            settings.insert("SOUS_PUSH_DATABASE_URL".to_owned(), url);
            database = Some(container);
        }

        let mut arguments = self.options_of("server", cpus.server);
        let memory = format!("{SERVER_MEMORY_MB}m");
        arguments.extend(strings(&["--memory", &memory, "--memory-swap", &memory]));
        // It would run in the same cgroup.
        arguments.push("--no-healthcheck".to_owned());
        arguments.push(format!("--volume={}:{KEYS_DIRECTORY}:ro", self.keys.name));
        if let Some(data) = data.filter(|_| !server.has_postgres()) {
            arguments.push(format!("--volume={}:/data", data.name));
        }
        for (name, value) in settings {
            arguments.push(format!("--env={name}={value}"));
        }
        arguments.push(self.image_ids[&server.image].clone());
        let container = Container::create("server", &arguments)?;
        container.start()?;
        Ok(Started {
            server: container,
            database,
            simulator,
        })
    }

    /// The other containers of the network find this one by its role.
    fn options_of(&self, role: &str, cpus: &str) -> Vec<String> {
        strings(&[
            "--network",
            &self.network,
            "--network-alias",
            role,
            "--cpuset-cpus",
            cpus,
            "--ulimit",
            OPEN_FILES,
        ])
    }

    /// A new volume with a database that has all devices. They are registered once for each kind of
    /// server and provider.
    fn copy_of_devices(&mut self, server: &Server, scenario: &Scenario) -> anyhow::Result<Volume> {
        let provider = scenario.provider;
        let key = (server.image.clone(), server.kind, provider);
        if !self.prepared.contains_key(&key) {
            eprintln!("  registering {} devices", self.options.devices);
            let volume = Volume::create(&format!("devices-{}", self.prepared.len()))?;
            let started = self.start(server, scenario, Some(&volume))?;
            let arguments = strings(&[
                &self.image_ids[LOAD_IMAGE],
                "prepare",
                "--provider",
                provider.name(),
                "--connections",
                "256",
            ]);
            let registered = self.load(server, arguments)?.run();
            registered.with_context(|| started.logs())?;
            started.server.stop()?;
            if let Some(database) = &started.database {
                database.stop()?;
            }
            self.prepared.insert(key.clone(), volume);
        }
        let copy = Volume::create("data")?;
        let arguments = strings(&[
            "--network=none",
            &format!("--volume={}:/from:ro", self.prepared[&key].name),
            &format!("--volume={}:/to", copy.name),
            "--entrypoint=cp",
            &self.image_ids[POSTGRES_IMAGE],
            "-a",
            "/from/.",
            "/to/",
        ]);
        Container::create("copy", &arguments)?.run()?;
        Ok(copy)
    }
}

impl Started {
    fn logs(&self) -> String {
        let containers = [
            Some(("server", &self.server)),
            self.database.as_ref().map(|one| ("database", one)),
            Some(("simulator", &self.simulator)),
        ];
        let logs = containers.into_iter().flatten().map(|(role, container)| {
            let (state, log) = (container.state(), container.logs());
            format!("the {role} is {state}, and its log ends with:\n{log}")
        });
        logs.collect::<Vec<_>>().join("\n")
    }
}

fn wait_until(
    expected: &str,
    container: &Container,
    is_reached: impl Fn() -> bool,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + START_PATIENCE;
    while !is_reached() {
        if Instant::now() > deadline {
            bail!("it takes too long until {expected}:\n{}", container.logs());
        }
        sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// The number of the round and the server of each run. Every second round has the opposite order.
fn turns(rounds: usize, servers: &[usize]) -> Vec<(usize, usize)> {
    let turns = (0..rounds).flat_map(|round| {
        let mut order = servers.to_vec();
        if round % 2 == 1 {
            order.reverse();
        }
        order.into_iter().map(move |server| (round, server))
    });
    turns.collect()
}

/// Nothing that identifies the machine or names what else runs on it, because results may be
/// published.
fn describe_machine(info: &Value) -> Value {
    let processor = if cfg!(target_os = "macos") {
        output_text(Command::new("sysctl").args(["-n", "machdep.cpu.brand_string"]))
    } else {
        let table = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let line = table.lines().find(|line| line.starts_with("model name"));
        line.and_then(|line| Some(line.split_once(':')?.1.trim().to_owned()))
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
    built: &BTreeMap<String, String>,
) -> anyhow::Result<BTreeMap<String, Value>> {
    let describe = |name: &&str| {
        let image = built.get(*name).map_or(*name, String::as_str);
        if docker(&["image", "inspect", image]).is_err() {
            docker(&["pull", "--quiet", image])?;
        }
        let details = docker_json(&["image", "inspect", "--format", "{{json .}}", image])?;
        let description = json!({ "id": details["Id"], "bytes": details["Size"] });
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

    #[test]
    fn servers_take_turns_in_alternating_order() {
        let order = |rounds, servers: &[usize]| {
            let turns = turns(rounds, servers).into_iter();
            turns.map(|(_, server)| server).collect::<Vec<_>>()
        };
        assert_eq!(order(3, &[0, 2]), [0, 2, 2, 0, 0, 2]);
        assert_eq!(order(2, &[1]), [1, 1]);
    }

    #[test]
    fn keeps_no_paths() {
        let keep = |line: &str| without_output(line.split(' ').map(str::to_owned));
        assert_eq!(
            keep("--quick --output /a --runs 2"),
            ["--quick", "--runs", "2"]
        );
        assert_eq!(keep("--quick"), ["--quick"]);
    }
}

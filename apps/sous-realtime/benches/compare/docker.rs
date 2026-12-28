//! The containers of a run. It only ever touches containers with names of its own.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{Mutex, MutexGuard},
};

use anyhow::{Context, bail};
use serde_json::Value;

/// Held while a container is made, so that none can appear after the last cleanup.
static CREATION: Mutex<()> = Mutex::new(());

/// The containers of one run. They are removed together when this is dropped.
#[derive(Default)]
pub struct Containers(Vec<Container>);

pub struct Container {
    pub name: String,
    pub id: String,
}

impl Containers {
    pub fn create(&mut self, role: &str, arguments: &[String]) -> anyhow::Result<&Container> {
        let _guard = lock();
        let name = name(role);
        let mut all = vec!["create".to_owned(), "--name".to_owned(), name.clone()];
        all.extend_from_slice(arguments);
        // If it fails after all, the container is removed too.
        let id = String::new();
        self.0.push(Container { name, id });
        let id = docker(&all)?;
        let container = self.0.last_mut().context("the container was added")?;
        container.id = id;
        Ok(container)
    }

    /// The one whose network the others share.
    pub fn first(&self) -> Option<&Container> {
        self.0.first()
    }

    /// The last lines of the output of each.
    pub fn logs(&self) -> Vec<String> {
        self.0.iter().map(Container::logs).collect()
    }
}

impl Drop for Containers {
    fn drop(&mut self) {
        let names: Vec<_> = self.0.iter().map(|one| &one.name).collect();
        if !names.is_empty() {
            remove(&names);
        }
    }
}

impl Container {
    pub fn start(&self) -> anyhow::Result<()> {
        docker(&["start", &self.name]).map(drop)
    }

    /// Runs it to its end, and returns its standard output.
    pub fn run(&self) -> anyhow::Result<String> {
        docker(&["start", "--attach", &self.name])
    }

    fn logs(&self) -> String {
        let output = command(&["logs", "--tail", "20", &self.name]).output();
        output.map_or_else(
            |error| error.to_string(),
            |output| text(&output.stdout) + &text(&output.stderr),
        )
    }
}

/// Removes the containers and ends the process when it is interrupted.
pub fn clean_up_on_signals() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let (mut interrupt, mut terminate, mut hangup) = {
        let _context = runtime.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        )
    };
    std::thread::spawn(move || {
        runtime.block_on(async {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
        });
        let _guard = lock();
        remove(&ROLES.map(name));
        std::process::exit(130);
    });
    Ok(())
}

/// The names must be known before the containers exist, for the cleanup.
const ROLES: [&str; 4] = ["redis", "server", "server-2", "load"];

fn name(role: &str) -> String {
    debug_assert!(ROLES.contains(&role));
    format!("sous-realtime-bench-{}-{role}", std::process::id())
}

fn remove(names: &[impl AsRef<str>]) {
    let mut arguments = vec!["rm", "--force", "--volumes"];
    arguments.extend(names.iter().map(AsRef::as_ref));
    // It is no error when there is nothing to remove.
    let _ = command(&arguments).output();
}

fn lock() -> MutexGuard<'static, ()> {
    CREATION.lock().unwrap_or_else(|error| error.into_inner())
}

/// Returns the standard output without the last line break.
pub fn docker(arguments: &[impl AsRef<str>]) -> anyhow::Result<String> {
    let output = command(arguments).output().context("cannot run docker")?;
    if !output.status.success() {
        let action = arguments.first().map_or("", AsRef::as_ref);
        bail!("docker {action} failed: {}", describe(&output));
    }
    Ok(text(&output.stdout).trim_end().to_owned())
}

pub fn docker_json(arguments: &[&str]) -> anyhow::Result<Value> {
    Ok(serde_json::from_str(&docker(arguments)?)?)
}

/// Builds a target of the Dockerfile for each image at the same time, and shows the output only of
/// those that fail. Returns the ID of each image, because another build may take its name.
pub fn build(
    images: &[(&'static str, &str)],
    dockerfile: &Path,
    context: &Path,
) -> anyhow::Result<BTreeMap<&'static str, String>> {
    let directory = tempfile::tempdir()?;
    let builds: Vec<_> = images
        .iter()
        .map(|&(image, target)| {
            let id_file = directory.path().join(target);
            // The provenance has the time of the build. Without it, the same sources have the same
            // ID, so an interrupted comparison can go on after others.
            let mut build = command(&["build", "--provenance=false"]);
            build.args(["--tag", image, "--target", target, "--iidfile"]);
            build
                .arg(&id_file)
                .arg("--file")
                .arg(dockerfile)
                .arg(context);
            build.stdout(Stdio::piped()).stderr(Stdio::piped());
            Ok((image, id_file, build.spawn()?))
        })
        .collect::<std::io::Result<_>>()?;
    let mut ids = BTreeMap::new();
    for (image, id_file, build) in builds {
        let output = build.wait_with_output()?;
        if !output.status.success() {
            bail!("cannot build {image}: {}", describe(&output));
        }
        ids.insert(image, fs::read_to_string(id_file)?);
    }
    Ok(ids)
}

fn command(arguments: &[impl AsRef<str>]) -> Command {
    let mut command = Command::new("docker");
    command.args(arguments.iter().map(AsRef::as_ref));
    // Ctrl-C must reach only this process, which then removes the containers in order.
    command.stdin(Stdio::null()).process_group(0);
    command
}

fn describe(output: &Output) -> String {
    format!("{}\n{}", output.status, text(&output.stderr).trim_end())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

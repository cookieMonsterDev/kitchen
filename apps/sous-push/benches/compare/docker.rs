//! What the comparison makes in Docker. All of it has the label of this process, and nothing without
//! that is ever removed.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{Mutex, MutexGuard, PoisonError},
};

use anyhow::{Context, bail};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};

/// Held while something is made, so that nothing can appear after the last cleanup.
static CREATION: Mutex<()> = Mutex::new(());

/// Removes everything when it is dropped.
pub struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        remove_all();
    }
}

/// Is removed when it is dropped, with its anonymous volumes.
pub struct Container {
    name: String,
    pub id: String,
}

/// Is removed when it is dropped, and then no container may use it any more.
pub struct Volume {
    pub name: String,
}

impl Container {
    /// `arguments` are those of `docker create`.
    pub fn create(role: &str, arguments: &[String]) -> anyhow::Result<Self> {
        let _guard = lock();
        let name = name(role);
        let labels = labels();
        let mut all = vec!["create", "--name", &name];
        all.extend(labels.iter().map(String::as_str));
        all.extend(arguments.iter().map(String::as_str));
        let id = docker(&all)?;
        Ok(Self { name, id })
    }

    pub fn start(&self) -> anyhow::Result<()> {
        docker(&["start", &self.name]).map(drop)
    }

    /// Runs it to its end, and returns its standard output.
    pub fn run(&self) -> anyhow::Result<String> {
        docker(&["start", "--attach", &self.name])
    }

    /// Whether a command in it succeeds.
    pub fn can(&self, arguments: &[&str]) -> bool {
        docker(&[&["exec", &self.name], arguments].concat()).is_ok()
    }

    /// Lets it end by itself, so that its files are complete.
    pub fn stop(&self) -> anyhow::Result<()> {
        docker(&["stop", "-t", "60", &self.name]).map(drop)
    }

    /// Whether it still runs, and how it ended.
    pub fn state(&self) -> String {
        let format = "{{.State.Status}} (exit code {{.State.ExitCode}}, out of memory: {{.State.OOMKilled}})";
        let state = docker(&["inspect", "--format", format, &self.name]);
        state.unwrap_or_else(|error| error.to_string())
    }

    /// The last lines of its output.
    pub fn logs(&self) -> String {
        let output = command(&["logs", "--tail", "30", &self.name]).output();
        output.map_or_else(
            |error| error.to_string(),
            |output| text(&output.stdout) + &text(&output.stderr),
        )
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        // It is no error when it is gone already.
        let _ = docker(&["rm", "--force", "--volumes", &self.name]);
    }
}

impl Volume {
    pub fn create(role: &str) -> anyhow::Result<Self> {
        let _guard = lock();
        let name = name(role);
        let mut arguments = vec!["volume".to_owned(), "create".to_owned()];
        arguments.extend(labels());
        arguments.push(name.clone());
        docker(&arguments)?;
        Ok(Self { name })
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = docker(&["volume", "rm", "--force", &self.name]);
    }
}

/// Makes a network from which nothing outside can be reached, and returns its name.
pub fn create_network() -> anyhow::Result<String> {
    let _guard = lock();
    let name = name("network");
    let mut arguments = vec!["network".to_owned(), "create".to_owned()];
    arguments.push("--internal".to_owned());
    arguments.extend(labels());
    arguments.push(name.clone());
    docker(&arguments)?;
    Ok(name)
}

/// Removes everything and ends the process when it is interrupted.
pub fn clean_up_on_signals() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let mut signals = {
        let _context = runtime.enter();
        [
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        ]
    };
    std::thread::spawn(move || {
        runtime.block_on(async {
            let [interrupt, terminate, hangup] = &mut signals;
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
            }
        });
        let _guard = lock();
        remove_all();
        std::process::exit(130);
    });
    Ok(())
}

fn remove_all() {
    let filter = format!("label={}", own_label());
    let kinds: [(&[&str], &[&str]); 3] = [
        (&["ps", "--all"], &["rm", "--force", "--volumes"]),
        (&["network", "ls"], &["network", "rm"]),
        (&["volume", "ls"], &["volume", "rm", "--force"]),
    ];
    for (list, remove) in kinds {
        let found = docker(&[list, &["--quiet", "--filter", &filter]].concat());
        let found = found.unwrap_or_default();
        let found: Vec<_> = found.lines().collect();
        if !found.is_empty() {
            let _ = docker(&[remove, &found].concat());
        }
    }
}

fn name(role: &str) -> String {
    format!("sous-push-bench-{}-{role}", std::process::id())
}

fn own_label() -> String {
    format!("sous-push-bench={}", std::process::id())
}

fn labels() -> [String; 4] {
    let label = || "--label".to_owned();
    [label(), "sous-push=1".to_owned(), label(), own_label()]
}

fn lock() -> MutexGuard<'static, ()> {
    CREATION.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Builds a target of the Dockerfile for each image, and shows the output only if one fails. Returns
/// the ID of each image, because another build may take its name.
pub fn build(
    images: &[(&'static str, &str)],
    dockerfile: &Path,
    context: &Path,
) -> anyhow::Result<BTreeMap<String, String>> {
    let directory = tempfile::tempdir()?;
    let mut ids = BTreeMap::new();
    for (image, target) in images {
        let id_file = directory.path().join(target);
        // The provenance has the time of the build. Without it, the same sources have the same ID, so
        // an interrupted comparison can go on after others.
        let mut build = command(&["build", "--provenance=false", "--label", "sous-push=1"]);
        build.args(["--tag", image, "--target", target, "--iidfile"]);
        build.arg(&id_file).arg("--file").arg(dockerfile);
        let output = build.arg(context).output()?;
        if !output.status.success() {
            bail!("cannot build {image}: {}", describe(&output));
        }
        ids.insert((*image).to_owned(), fs::read_to_string(id_file)?);
    }
    Ok(ids)
}

fn command(arguments: &[impl AsRef<str>]) -> Command {
    let mut command = Command::new("docker");
    command.args(arguments.iter().map(AsRef::as_ref));
    // Ctrl-C must reach only this process, which then removes everything in order.
    command.stdin(Stdio::null()).process_group(0);
    command
}

fn describe(output: &Output) -> String {
    format!("{}\n{}", output.status, text(&output.stderr).trim_end())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

//! Starts ffmpeg and ffprobe inside the sandbox.

use std::{
    env,
    ffi::OsString,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    thread,
    time::Duration,
};

use anyhow::anyhow;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
    try_join,
};
use tracing::warn;

use super::{Limits, MediaError, Source, probe::NEWEST_OPTIONS};
use crate::sandbox::{self, Allowance};

const MAX_STDOUT_BYTES: usize = 1 << 20;
/// Enough to say why a program did not start.
const MAX_STDERR_BYTES: usize = 1 << 10;

/// How the C library, libx264 and libvpx say that they get no memory. ffmpeg prints it.
const OUT_OF_MEMORY: [&str; 3] = [
    "Cannot allocate memory",
    "x264 [error]: malloc of size",
    "Memory allocation error",
];
/// How the C library describes `EAGAIN` and `ENOSPC`.
const OUT_OF_THREADS: &str = "Resource temporarily unavailable";
const DISK_FULL: &str = "No space left on device";
/// How ffmpeg ends then. Complaints about a damaged file can fill all that is read of its
/// messages.
const DISK_FULL_STATUS: i32 = 228;

#[derive(Clone, Copy, Debug)]
pub enum Tool {
    Ffmpeg,
    Ffprobe,
}

impl Tool {
    fn program(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }
}

/// Runs a tool that may read and write only the directory of `source`, and returns its
/// standard output. Dropping the future kills it.
pub async fn run(
    tool: Tool,
    arguments: &[OsString],
    source: Source<'_>,
) -> Result<Vec<u8>, MediaError> {
    run_program(tool.program(), arguments, source.directory, source.limits).await
}

pub async fn check() -> anyhow::Result<()> {
    if !sandbox::can_confine_files() {
        warn!("without Landlock in the kernel, ffmpeg can use every file that the node can");
    }
    let limits = Limits {
        timeout: Duration::from_secs(30),
        memory_bytes: 1 << 30,
        max_pixels: 0,
        max_file_bytes: 0,
        playback: None,
    };
    // With an older ffprobe, every file would seem to be damaged.
    for (tool, options) in [
        (Tool::Ffmpeg, [].as_slice()),
        (Tool::Ffprobe, &NEWEST_OPTIONS),
    ] {
        let arguments = options.iter().chain(&["-version"]);
        let arguments: Vec<_> = arguments.map(OsString::from).collect();
        run_program(tool.program(), &arguments, &env::temp_dir(), limits)
            .await
            .map_err(|error| {
                anyhow!("the recipes need ffmpeg and ffprobe, like those of version 9.1: {error}")
            })?;
    }
    Ok(())
}

/// Splits options that have no spaces in their values.
pub fn split(options: &str) -> Vec<OsString> {
    options.split_whitespace().map(OsString::from).collect()
}

/// The last number that ffmpeg has reported with `-progress`, for a name such as `frame`.
pub fn last_reported(reports: &str, name: &str) -> Option<f64> {
    let value = |line: &str| Some(line.strip_prefix(name)?.strip_prefix('=')?.to_owned());
    let value: f64 = reports.lines().rev().find_map(value)?.trim().parse().ok()?;
    value.is_finite().then_some(value)
}

async fn run_program(
    program: &str,
    arguments: &[OsString],
    directory: &Path,
    limits: Limits,
) -> Result<Vec<u8>, MediaError> {
    let command = sandbox::command(allowance(limits), directory, program)?;
    let mut child = Command::from(command)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let Ok(result) = timeout(limits.timeout, finish(&mut child)).await else {
        child.kill().await?;
        return Err(MediaError::Stopped(format!("{program} took too long")));
    };
    let (status, stdout, stderr) = result?;
    let messages = String::from_utf8_lossy(&stderr);

    if status.code() == Some(sandbox::NOT_STARTED) {
        // Safe to show, because the program has not seen the file yet.
        return Err(io::Error::other(messages.trim()).into());
    }
    // What it printed is not part of the error, because it can quote metadata of the file.
    if messages.contains(DISK_FULL) || status.code() == Some(DISK_FULL_STATUS) {
        return Err(io::Error::from(io::ErrorKind::StorageFull).into());
    }
    if OUT_OF_MEMORY
        .iter()
        .any(|message| messages.contains(message))
    {
        return Err(MediaError::Stopped(format!("{program} ran out of memory")));
    }
    if messages.contains(OUT_OF_THREADS) {
        let error = format!("{program} ran out of threads, or of memory for them");
        return Err(MediaError::Stopped(error));
    }
    if status.code().is_none() {
        return Err(MediaError::Stopped(format!("{program} ended, {status}")));
    }
    if !status.success() {
        return Err(MediaError::Failed(format!("{program} failed, {status}")));
    }
    if stdout.len() == MAX_STDOUT_BYTES {
        return Err(MediaError::Failed(format!("{program} printed too much")));
    }
    Ok(stdout)
}

fn allowance(limits: Limits) -> Allowance {
    // Twice what fits in the time limit, so only a program that outlived its node gets here.
    let cpus = thread::available_parallelism().map_or(1, |cpus| cpus.get() as u64);
    let cpu_seconds = (limits.timeout.as_secs() + 1).saturating_mul(2 * cpus);
    Allowance {
        memory_bytes: limits.memory_bytes,
        cpu_seconds,
        file_bytes: limits.max_file_bytes,
    }
}

async fn finish(child: &mut Child) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let stdout = child.stdout.take().expect("is piped");
    let stderr = child.stderr.take().expect("is piped");
    try_join!(
        child.wait(),
        read_start(stdout, MAX_STDOUT_BYTES),
        read_start(stderr, MAX_STDERR_BYTES),
    )
}

/// Reads everything, because a full pipe would stop the program, but keeps only the start.
async fn read_start(mut pipe: impl AsyncRead + Unpin, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    (&mut pipe)
        .take(max_bytes as u64)
        .read_to_end(&mut start)
        .await?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(start)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };
    use tempfile::TempDir;
    use tokio::time::sleep;

    use super::*;

    const LIMITS: Limits = Limits {
        timeout: Duration::from_secs(20),
        memory_bytes: 1 << 30,
        max_pixels: 0,
        max_file_bytes: 1 << 20,
        playback: None,
    };

    /// Runs until it is killed. The tests start only the shell, because the sandbox does not
    /// allow what tools such as `sleep` and `env` need in Ubuntu 26.04, where they are written
    /// in Rust.
    const ENDLESS: &str = "echo $$ > pid; while :; do :; done";

    async fn run_shell(
        script: &str,
        directory: &TempDir,
        limits: Limits,
    ) -> Result<String, MediaError> {
        let arguments = ["-c".into(), script.into()];
        let stdout = run_program("sh", &arguments, directory.path(), limits).await?;
        Ok(String::from_utf8(stdout).unwrap())
    }

    /// The error that a script leads to, which must not contain what it printed.
    async fn failure(script: &str) -> MediaError {
        let directory = tempfile::tempdir().unwrap();
        run_shell(script, &directory, LIMITS).await.unwrap_err()
    }

    /// Waits for a script to write its process ID.
    async fn process_of_script(directory: &TempDir) -> Pid {
        let read = async {
            loop {
                let id = fs::read_to_string(directory.path().join("pid")).unwrap_or_default();
                if id.ends_with('\n') {
                    return Pid::from_raw(id.trim().parse().unwrap()).unwrap();
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), read).await.unwrap()
    }

    /// Waits until a process is gone. One that has ended still exists until it is waited for.
    async fn wait_until_gone(process: Pid) {
        let wait = async {
            while test_kill_process(process) != Err(Errno::SRCH) {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), wait).await.unwrap();
    }

    #[tokio::test]
    async fn returns_the_output_of_a_program_in_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("file"), "content").unwrap();
        let output = run_shell(
            "read -r line < file; echo $line; echo noise >&2",
            &directory,
            LIMITS,
        )
        .await;
        assert_eq!(output.unwrap(), "content\n");
    }

    #[tokio::test]
    async fn passes_no_variable_of_the_server() {
        let directory = tempfile::tempdir().unwrap();
        // The shell adds the first ones, and macOS the last one.
        let script = "unset OLDPWD PWD SHLVL __CF_USER_TEXT_ENCODING; export -p";
        let output = run_shell(script, &directory, LIMITS).await.unwrap();
        let names: Vec<_> = output
            .lines()
            .map(|line| line.split([' ', '=']).nth(1).unwrap())
            .collect();
        assert_eq!(names, ["MALLOC_ARENA_MAX", "PATH"]);
    }

    #[tokio::test]
    async fn reports_a_program_that_cannot_start() {
        let directory = tempfile::tempdir().unwrap();
        let error = run_program("no-such-program", &[], directory.path(), LIMITS)
            .await
            .unwrap_err();
        assert!(matches!(error, MediaError::Environment(_)), "{error:?}");
        assert!(
            error.to_string().contains("cannot start no-such-program"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn reports_a_failure_without_what_was_printed() {
        for (script, expected) in [
            (
                "echo secret; echo secret >&2; exit 3",
                "sh failed, exit status: 3",
            ),
            ("printf '%2000000s'", "sh printed too much"),
        ] {
            let error = failure(script).await;
            assert!(matches!(error, MediaError::Failed(_)), "{error:?}");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn tells_a_lack_of_resources_from_a_bad_file() {
        for (script, expected) in [
            (
                "echo 'secret: Cannot allocate memory' >&2; exit 1",
                "sh ran out of memory",
            ),
            (
                "echo 'secret: Resource temporarily unavailable' >&2; exit 1",
                "sh ran out of threads",
            ),
            (
                "echo 'x264 [error]: malloc of size 28110768 failed' >&2; exit 187",
                "sh ran out of memory",
            ),
            ("ulimit -t 1; while :; do :; done", "sh ended, signal"),
        ] {
            let error = failure(script).await;
            assert!(matches!(error, MediaError::Stopped(_)), "{error:?}");
            assert!(error.to_string().starts_with(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn does_not_blame_the_file_for_a_full_disk() {
        for script in [
            "echo 'output: No space left on device' >&2; exit 1",
            "exit 228",
        ] {
            let error = failure(script).await;
            assert!(matches!(error, MediaError::Environment(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn kills_a_program_that_takes_too_long() {
        // Long enough for a busy computer to start the script.
        let limits = Limits {
            timeout: Duration::from_secs(5),
            ..LIMITS
        };
        let directory = tempfile::tempdir().unwrap();
        let result = run_shell(ENDLESS, &directory, limits).await;
        assert_eq!(result.unwrap_err().to_string(), "sh took too long");
        wait_until_gone(process_of_script(&directory).await).await;
    }

    #[tokio::test]
    async fn kills_a_program_when_the_run_is_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let process = tokio::select! {
            result = run_shell(ENDLESS, &directory, LIMITS) => panic!("{result:?}"),
            process = process_of_script(&directory) => process,
        };
        wait_until_gone(process).await;
    }
}

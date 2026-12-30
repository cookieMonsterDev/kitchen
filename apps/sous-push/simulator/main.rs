//! Simulated providers as a program, for benchmarks and for trying sous-push without accounts.
//!
//! ```sh
//! cargo run --release -p sous-push --example simulator -- --credentials /tmp/simulator
//! ```

// The tests use more of the simulated providers.
#![allow(dead_code)]

mod control;
mod setup;
mod sim;

use std::{env, net::SocketAddr, path::PathBuf, process::ExitCode, sync::Arc};

use anyhow::{Context, bail};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

use sim::{Place, Simulator, behaviour::Behaviour, credentials::Credentials, record::Keep};

const HELP: &str = "\
Simulated providers: Apple, Firebase and push services for the web

Usage: simulator --credentials <DIRECTORY> [OPTIONS]

Options:
  --credentials <DIRECTORY>  Where to write the keys of the simulated accounts and the CA. A VAPID
                             key that is there stays, because browsers are subscribed with it
  --listen <ADDRESS>         Have all services at one address, by the names of the real ones.
                             By default each has its own port on 127.0.0.1, and apps.toml in
                             the directory has an app that uses them
  --control <ADDRESS>        The API for counts and behaviour [default: 127.0.0.1:8081]
  --delay <DELAY>            Before each answer, such as 50ms or 20ms-80ms [default: 0ms]
  --streams <COUNT>          Concurrent streams of a connection [default: 100]
  --first-streams <COUNT>    Those of a connection to APNs before its first token [default: 1]
  --keep <COUNT>             How many requests to keep completely [default: 100]
";

struct Options {
    credentials: PathBuf,
    listen: Option<SocketAddr>,
    control: SocketAddr,
    keep: usize,
    behaviour: Behaviour,
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments: Vec<_> = env::args().skip(1).collect();
    if arguments.iter().any(|argument| argument == "--help") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match run(&arguments).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(arguments: &[String]) -> anyhow::Result<()> {
    let options = Options::parse(arguments)?;
    let mut credentials = Credentials::generate();
    setup::keep_vapid_key(&mut credentials, &options.credentials)
        .context("cannot use the VAPID key of the directory")?;
    let cannot_write = || format!("cannot write to {}", options.credentials.display());
    setup::write_credentials(&credentials, &options.credentials).with_context(cannot_write)?;
    let keep = Keep::First(options.keep);
    let mut simulator = Simulator::new(Arc::new(credentials), options.behaviour, keep);
    match options.listen {
        Some(address) => {
            let address = simulator.listen(address, Place::All).await?;
            println!("all services: {address}");
        }
        None => {
            let local = simulator.listen_locally().await?;
            let app = setup::write_app(&local, &options.credentials);
            println!("{}", app.with_context(cannot_write)?);
            let (all, http1) = (local.web_push, local.small_push_server);
            println!("push services: {all}, only HTTP/1.1: {http1}");
        }
    }
    let control = TcpListener::bind(options.control).await?;
    println!("control: http://{}", control.local_addr()?);

    let mut terminated = signal(SignalKind::terminate())?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    let router = control::router(Arc::new(simulator));
    axum::serve(control, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminated.recv() => {}
                _ = interrupted.recv() => {}
            }
        })
        .await?;
    Ok(())
}

impl Options {
    fn parse(arguments: &[String]) -> anyhow::Result<Self> {
        let mut credentials = None;
        let mut options = Self {
            credentials: PathBuf::new(),
            listen: None,
            control: "127.0.0.1:8081".parse()?,
            keep: 100,
            behaviour: Behaviour::default(),
        };
        let mut arguments = arguments.iter();
        while let Some(name) = arguments.next() {
            let value = arguments.next();
            let value = value.with_context(|| format!("{name} needs a value"))?;
            let invalid = || format!("{name} has the invalid value {value}");
            match name.as_str() {
                "--credentials" => credentials = Some(PathBuf::from(value)),
                "--listen" => options.listen = Some(value.parse().with_context(invalid)?),
                "--control" => options.control = value.parse().with_context(invalid)?,
                "--keep" => options.keep = value.parse().with_context(invalid)?,
                "--streams" => options.behaviour.streams = value.parse().with_context(invalid)?,
                "--first-streams" => {
                    options.behaviour.first_streams = value.parse().with_context(invalid)?;
                }
                "--delay" => {
                    let (from, to) = value.split_once('-').unwrap_or((value, value));
                    let [from, to] = [from, to].map(|delay| delay.strip_suffix("ms"));
                    let (from, to) = from.zip(to).with_context(invalid)?;
                    let from = from.parse().with_context(invalid)?;
                    let to = to.parse().with_context(invalid)?;
                    options.behaviour.delay_ms = from..=to;
                    if options.behaviour.delay_ms.is_empty() {
                        bail!(invalid());
                    }
                }
                _ => bail!("{name} is not known. --help shows the options"),
            }
        }
        options.credentials = credentials.context("--credentials is missing")?;
        Ok(options)
    }
}

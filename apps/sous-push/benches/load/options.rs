//! The command line of the load generator.

use std::{collections::BTreeMap, path::PathBuf, str::FromStr, time::Duration};

use anyhow::{Context, bail};
use serde_json::Value;

use crate::{devices::Provider, target::Target};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    Prepare,
    Run,
    Campaign,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub command: Command,
    pub target: Target,
    pub server: String,
    pub control: String,
    /// Of sous-push. Another one than that of the comparison can have messages that wait meanwhile.
    pub app: String,
    pub provider: Provider,
    pub devices: u64,
    pub connections: usize,
    pub messages: u64,
    pub recipients: u64,
    /// `None` sends as fast as the server takes the messages.
    pub rate: Option<u64>,
    pub total: u64,
    pub warm_up: u64,
    pub window: u64,
    pub urgent_rate: u64,
    /// Of a campaign, in devices for each minute.
    pub speed: Option<u32>,
    pub has_keys: bool,
    pub behaviour: Option<Value>,
    pub later_behaviours: Vec<(Duration, Value)>,
    /// The directories of cgroups by the role of their container.
    pub cgroups: BTreeMap<String, PathBuf>,
}

impl Options {
    pub fn from_arguments(mut arguments: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        let command = match arguments.next().as_deref() {
            Some("prepare") => Command::Prepare,
            Some("run") => Command::Run,
            Some("campaign") => Command::Campaign,
            _ => bail!("the first argument is `prepare`, `run` or `campaign`"),
        };
        let mut options = Self {
            command,
            target: Target::SousPush,
            server: "127.0.0.1:8080".to_owned(),
            control: "127.0.0.1:8081".to_owned(),
            app: "bench".to_owned(),
            provider: Provider::Apns,
            devices: 1_000_000,
            connections: 64,
            messages: 1,
            recipients: 1,
            rate: None,
            total: 100_000,
            warm_up: 0,
            window: 16_000,
            urgent_rate: if command == Command::Campaign { 100 } else { 0 },
            speed: None,
            has_keys: false,
            behaviour: None,
            later_behaviours: Vec::new(),
            cgroups: BTreeMap::new(),
        };
        while let Some(name) = arguments.next() {
            if name == "--keys" {
                options.has_keys = true;
                continue;
            }
            let value = arguments.next();
            let value = value.with_context(|| format!("{name} needs a value"))?;
            options.set(&name, value)?;
        }
        if options.deliveries_of_request() == 0 || options.connections == 0 {
            bail!("--messages, --recipients and --connections cannot be 0");
        }
        if options.devices < options.deliveries_of_request() {
            bail!("there are more recipients in a request than devices");
        }
        if options.command == Command::Campaign && options.target != Target::SousPush {
            bail!("only sous-push has campaigns");
        }
        if options.window < options.deliveries_of_request() {
            bail!("--window is smaller than one request");
        }
        Ok(options)
    }

    fn set(&mut self, name: &str, value: String) -> anyhow::Result<()> {
        match name {
            "--target" => self.target = value.parse()?,
            "--server" => self.server = value,
            "--control" => self.control = value,
            "--app" => self.app = value,
            "--provider" => self.provider = value.parse()?,
            "--devices" => self.devices = number(name, &value)?,
            "--connections" => self.connections = number(name, &value)?,
            "--messages" => self.messages = number(name, &value)?,
            "--recipients" => self.recipients = number(name, &value)?,
            "--rate" => {
                let rate = number(name, &value)?;
                self.rate = Some(rate).filter(|rate| *rate > 0);
            }
            "--total" => self.total = number(name, &value)?,
            "--warm-up" => self.warm_up = number(name, &value)?,
            "--window" => self.window = number(name, &value)?,
            "--urgent-rate" => self.urgent_rate = number(name, &value)?,
            "--speed" => self.speed = Some(number(name, &value)?),
            "--behaviour" => self.behaviour = Some(json(name, &value)?),
            "--later" => {
                let (seconds, value) = value.split_once('=').context("--later needs 30=<JSON>")?;
                let after = Duration::from_secs(number(name, seconds)?);
                self.later_behaviours.push((after, json(name, value)?));
            }
            "--cgroup" => {
                let (role, directory) = value.split_once('=').context("--cgroup needs a role")?;
                self.cgroups.insert(role.to_owned(), directory.into());
            }
            _ => bail!("unknown option {name}"),
        }
        Ok(())
    }

    pub fn deliveries_of_request(&self) -> u64 {
        self.messages * self.recipients
    }
}

fn number<T: FromStr>(name: &str, value: &str) -> anyhow::Result<T> {
    let number = value.parse().ok();
    number.with_context(|| format!("{name} needs a number"))
}

fn json(name: &str, value: &str) -> anyhow::Result<Value> {
    serde_json::from_str(value).with_context(|| format!("{name} needs JSON"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(arguments: &[&str]) -> anyhow::Result<Options> {
        Options::from_arguments(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    #[test]
    fn reads_the_options() {
        let options = parse(&[
            "run",
            "--target",
            "gorush-grpc",
            "--provider",
            "web-push",
            "--recipients",
            "500",
            "--rate",
            "10000",
            "--keys",
            "--later",
            "30={\"streams\":1}",
            "--cgroup",
            "server=/host/a=b",
        ]);
        let options = options.unwrap();
        assert_eq!(options.target, Target::GorushGrpc);
        assert_eq!(options.provider, Provider::WebPush);
        assert_eq!(options.deliveries_of_request(), 500);
        assert_eq!(options.rate, Some(10_000));
        assert!(options.has_keys);
        let later = (Duration::from_secs(30), json!({ "streams": 1 }));
        assert_eq!(options.later_behaviours, [later]);
        assert_eq!(options.cgroups["server"], PathBuf::from("/host/a=b"));
    }

    #[test]
    fn a_campaign_has_urgent_messages_next_to_it() {
        let options = parse(&["campaign", "--speed", "600000"]).unwrap();
        assert_eq!(options.command, Command::Campaign);
        assert_eq!(options.speed, Some(600_000));
        assert_eq!((options.devices, options.urgent_rate), (1_000_000, 100));
        assert_eq!(parse(&["run"]).unwrap().urgent_rate, 0);
    }

    #[test]
    fn refuses_what_cannot_work() {
        for arguments in [
            &[][..],
            &["measure"],
            &["run", "--unknown", "1"],
            &["run", "--rate"],
            &["run", "--rate", "fast"],
            &["run", "--recipients", "0"],
            &["run", "--recipients", "20", "--devices", "10"],
            &["run", "--recipients", "20", "--window", "10"],
            &["run", "--target", "other"],
            &["campaign", "--target", "gorush"],
            &["campaign", "--speed", "fast"],
            &["run", "--behaviour", "{"],
            &["run", "--later", "{}"],
        ] {
            assert!(parse(arguments).is_err(), "{arguments:?}");
        }
    }
}

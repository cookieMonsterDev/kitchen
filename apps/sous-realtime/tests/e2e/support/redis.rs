use std::{
    io::{Write, stderr},
    process::{Command, Stdio},
};

use redis::{Client, FromRedisValue, aio::MultiplexedConnection};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{
    server::{free_port, image},
    wait_until,
};

const DEFAULT_IMAGE: &str =
    "redis:8.12.2-alpine@sha256:7c001f908c1ff6b7cb87fabf75dce17abea4de0f4a4a1e26d94a43a7c2a4ddb2";

/// What Docker says when another container or another process has the port.
const PORT_IS_TAKEN: [&str; 2] = ["port is already allocated", "address already in use"];

/// A Redis or Valkey in a container, which a test can break. It keeps its data only as of the last
/// [`Self::save`].
pub struct Redis {
    container: String,
    port: u16,
}

/// Says why a test does nothing. The message is not captured like others of a test that passes.
fn skip(reason: &str) {
    let _ = writeln!(stderr(), "skipped: {reason}");
}

impl Redis {
    /// Returns `None` when the test has to be skipped.
    pub async fn start() -> Option<Self> {
        let named = std::env::var("TEST_REDIS_IMAGE");
        if named.is_err() && std::env::var("TEST_REDIS_URL").is_err() {
            skip("it breaks a Redis of its own, which needs TEST_REDIS_IMAGE or TEST_REDIS_URL");
            return None;
        }
        if image().is_some() {
            skip("it needs the processes of the servers, and TEST_IMAGE runs them in containers");
            return None;
        }
        let image = named.unwrap_or_else(|_| DEFAULT_IMAGE.to_owned());
        let redis = loop {
            let port = free_port();
            let redis = Self {
                container: format!("sous-realtime-failures-{}", Uuid::new_v4().simple()),
                port,
            };
            let publish = format!("--publish=127.0.0.1:{port}:6379");
            let mut run = vec!["run", "--detach", "--name", &redis.container, &publish];
            run.push(&image);
            run.extend(["--save", "", "--appendonly", "no"]);
            match try_docker(&run).await {
                Ok(()) => break redis,
                // Something else has taken it in the meantime.
                Err(message) if PORT_IS_TAKEN.iter().any(|text| message.contains(text)) => {}
                Err(message) => panic!("docker: {message}"),
            }
        };
        redis.wait_until_up().await;
        Some(redis)
    }

    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn url(&self) -> String {
        format!("redis://{}", self.address())
    }

    async fn connect(&self) -> redis::RedisResult<MultiplexedConnection> {
        let client = Client::open(self.url())?;
        client.get_multiplexed_async_connection().await
    }

    async fn wait_until_up(&self) {
        let answers = async || {
            let Ok(mut connection) = self.connect().await else {
                return false;
            };
            let answer = redis::cmd("PING").query_async(&mut connection).await;
            answer.is_ok_and(|answer: String| answer == "PONG")
        };
        wait_until("Redis answers", answers).await;
    }

    /// Sends a command, with spaces between its words.
    pub async fn command<T: FromRedisValue>(&self, command: &str) -> T {
        let mut words = command.split(' ');
        let mut command = redis::cmd(words.next().unwrap());
        for word in words {
            command.arg(word);
        }
        let mut connection = self.connect().await.unwrap();
        command.query_async(&mut connection).await.unwrap()
    }

    /// Writes the data to the disk.
    pub async fn save(&self) {
        self.command::<()>("SAVE").await;
    }

    /// Ends it at once.
    pub async fn kill(&self) {
        docker(&["kill", &self.container]).await;
    }

    /// Starts it after [`Self::kill`], with the data that it has saved.
    pub async fn start_again(&self) {
        docker(&["start", &self.container]).await;
        self.wait_until_up().await;
    }

    /// Lets it do nothing until [`Self::resume`], while its connections stay open.
    pub async fn pause(&self) {
        docker(&["pause", &self.container]).await;
    }

    pub async fn resume(&self) {
        docker(&["unpause", &self.container]).await;
    }

    /// Cuts the connections that bring messages to nodes.
    pub async fn cut_subscribers(&self) {
        self.command::<u32>("CLIENT KILL TYPE pubsub").await;
    }

    /// Cuts only the last of them that was opened.
    pub async fn cut_newest_subscriber(&self) {
        let clients: String = self.command("CLIENT LIST TYPE pubsub").await;
        let ids = clients.lines().map(|client| {
            let id = client.split(' ').next().unwrap();
            id.strip_prefix("id=").unwrap().parse::<u64>().unwrap()
        });
        let newest = ids.max().unwrap();
        self.command::<u32>(&format!("CLIENT KILL ID {newest}"))
            .await;
    }
}

impl Drop for Redis {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.container])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

async fn docker(arguments: &[&str]) {
    let result = try_docker(arguments).await;
    result.unwrap_or_else(|message| panic!("docker: {message}"));
}

/// Fails with what Docker says.
async fn try_docker(arguments: &[&str]) -> Result<(), String> {
    let arguments: Vec<_> = arguments.iter().map(|&each| each.to_owned()).collect();
    let run = move || Command::new("docker").args(&arguments).output().unwrap();
    let output = spawn_blocking(run).await.unwrap();
    if output.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&output.stderr).into_owned())
}

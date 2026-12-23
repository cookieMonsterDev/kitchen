//! Runs the server as users do: the built binary, or the Docker image named by
//! `TEST_IMAGE`.

use std::{
    net::TcpListener,
    process::{Child, Command, ExitStatus, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use tempfile::TempDir;

const START_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Server {
    process: Child,
    pub url: String,
    container: String,
    data: TempDir,
}

/// The two supported databases, each empty.
pub enum Database {
    Sqlite,
    Postgres,
}

impl Server {
    pub fn start(database: Database) -> Self {
        let data = tempfile::tempdir().unwrap();
        let port = free_port();
        let database_url = match database {
            Database::Sqlite => sqlite_url(&data),
            Database::Postgres => create_postgres_database(),
        };
        let process = server_command(port, &[("SOUS_FILES_DATABASE_URL", &database_url)])
            .spawn()
            .unwrap();
        let mut server = Self {
            process,
            url: format!("http://127.0.0.1:{port}"),
            container: container_name(port),
            data,
        };
        server.wait_until_ready();
        server
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + START_TIMEOUT;
        while status(&format!("{}/health/ready", self.url)) != Some(200) {
            assert!(Instant::now() < deadline, "the server did not become ready");
            if let Some(status) = self.process.try_wait().unwrap() {
                panic!("the server stopped during startup: {status}");
            }
            sleep(Duration::from_millis(50));
        }
    }

    /// Runs the container health probe against this server.
    pub fn healthcheck(&self) -> ExitStatus {
        if image().is_some() {
            return Command::new("docker")
                .args(["exec", &self.container, "sous-files", "healthcheck"])
                .status()
                .unwrap();
        }
        let address_file = self.data.path().join("listen-addr");
        std::fs::write(&address_file, self.url.trim_start_matches("http://")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_sous-files"))
            .arg("healthcheck")
            .env_clear()
            .env("SOUS_FILES_LISTEN_ADDR_FILE", address_file)
            .status()
            .unwrap()
    }

    /// Sends `SIGTERM` and waits for the exit.
    pub fn terminate(mut self) -> ExitStatus {
        send_sigterm(&self.process);
        self.process.wait().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.process.try_wait().unwrap().is_none() {
            send_sigterm(&self.process);
            self.process.wait().unwrap();
        }
    }
}

/// Runs the server with exactly these variables until it exits.
pub fn run_to_exit(variables: &[(&str, &str)]) -> Output {
    server_command(free_port(), variables)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

/// The status of a `GET`, or `None` when the server does not answer.
pub fn status(url: &str) -> Option<u16> {
    let output = Command::new("curl")
        .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", url])
        .output()
        .unwrap();
    let code: u16 = String::from_utf8(output.stdout).unwrap().parse().unwrap();
    (code != 0).then_some(code)
}

fn image() -> Option<String> {
    std::env::var("TEST_IMAGE").ok()
}

fn server_command(port: u16, variables: &[(&str, &str)]) -> Command {
    let Some(image) = image() else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sous-files"));
        command
            .env_clear()
            .env("SOUS_FILES_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .envs(variables.iter().copied());
        return command;
    };
    // An attached `docker run` forwards signals and returns the server's exit code.
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "--name", &container_name(port), "--publish"])
        .arg(format!("127.0.0.1:{port}:8080"))
        .arg("--add-host=host.docker.internal:host-gateway");
    for (name, value) in variables {
        command.arg("--env").arg(format!("{name}={value}"));
    }
    command.arg(image);
    command
}

fn container_name(port: u16) -> String {
    format!("sous-files-e2e-{port}")
}

fn sqlite_url(data: &TempDir) -> String {
    if image().is_some() {
        return "sqlite:///data/sous-files.db".to_owned();
    }
    format!("sqlite://{}/sous-files.db", data.path().display())
}

fn create_postgres_database() -> String {
    let name = format!("e2e_{}_{}", std::process::id(), free_port());
    let compose_file = concat!(env!("CARGO_MANIFEST_DIR"), "/compose.test.yaml");
    let created = Command::new("docker")
        .args(["compose", "-f", compose_file, "exec", "-T", "postgres"])
        .args(["createdb", "-U", "postgres", &name])
        .status()
        .unwrap();
    assert!(created.success(), "PostgreSQL of compose.test.yaml runs");
    let host = if image().is_some() {
        "host.docker.internal"
    } else {
        "127.0.0.1"
    };
    format!("postgres://postgres:postgres@{host}:55432/{name}")
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn send_sigterm(process: &Child) {
    let sent = Command::new("kill")
        .args(["-TERM", &process.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
}

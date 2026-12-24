//! What a hijacked ffmpeg could do. The sandbox starts any program, so Perl plays its part.
//! Each script also runs without the sandbox, to show that nothing else stops it.

use std::process::Output;

use crate::support::{Database, Server, WebhookReceiver, is_image_tested, start_server};

/// The directory of the job.
const DIRECTORY: &str = "/tmp/job";

const MEMORY_BYTES: &str = "500000000";
const CPU_SECONDS: &str = "60";
const FILE_BYTES: &str = "1000000";

/// The answer to a system call that the sandbox does not allow.
const NO_SUCH_CALL: &str = "Function not implemented";

struct Container {
    server: Server,
    receiver: WebhookReceiver,
    _database: Database,
}

impl Container {
    /// Starts a server in a container without any special options.
    async fn start() -> Self {
        let (_database, receiver, server) = start_server().await;
        let created = server.run_in_container(&["mkdir", DIRECTORY]);
        assert!(created.status.success(), "{created:?}");
        Self {
            server,
            receiver,
            _database,
        }
    }

    fn run(&self, script: &str) -> Output {
        self.run_perl(&[], script)
    }

    fn run_in_sandbox(&self, script: &str) -> Output {
        let sandbox = [
            "sous-files",
            "sandbox",
            MEMORY_BYTES,
            CPU_SECONDS,
            FILE_BYTES,
            DIRECTORY,
            "--",
        ];
        self.run_perl(&sandbox, script)
    }

    fn run_perl(&self, sandbox: &[&str], script: &str) -> Output {
        // Not with `perl -e`, which opens `/dev/null`.
        let write_file = ["sh", "-c", r#"echo "$1" > /tmp/job/script"#, "sh", script];
        let written = self.server.run_in_container(&write_file);
        assert!(written.status.success(), "{written:?}");
        let command = [sandbox, &["perl", "/tmp/job/script"]].concat();
        self.server.run_in_container(&command)
    }

    /// Expects that a script works, but fails with `error` in the sandbox.
    #[track_caller]
    fn assert_prevented(&self, script: &str, error: &str) {
        let output = self.run(script);
        assert!(output.status.success(), "{script}: {output:?}");
        let output = self.run_in_sandbox(script);
        assert!(!output.status.success(), "{script}: {output:?}");
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(message.contains(error), "{script}: {message}");
    }
}

/// Selects the number of a system call that Perl has no function for.
fn call_number(arm64: u32, x86_64: u32) -> u32 {
    if cfg!(target_arch = "aarch64") {
        arm64
    } else {
        x86_64
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn keeps_the_sandbox_from_the_network() {
    if !is_image_tested() {
        return; // Other systems than Linux have no such block.
    }
    let container = Container::start().await;
    let receiver_port = container.receiver.url.split([':', '/']).nth(4).unwrap();
    for (kind, host, port) in [
        ("SOCK_STREAM", "127.0.0.1", "8080"),
        ("SOCK_DGRAM", "127.0.0.1", "8080"),
        ("SOCK_STREAM", "host.docker.internal", receiver_port),
    ] {
        let script = format!(
            r#"use Socket; socket(my $socket, AF_INET, {kind}, 0) or die $!;
            connect($socket, sockaddr_in({port}, inet_aton("{host}"))) or die $!;"#
        );
        container.assert_prevented(&script, NO_SUCH_CALL);
    }
    let script = "use Socket; socket(my $local, AF_UNIX, SOCK_STREAM, 0) or die $!;";
    container.assert_prevented(script, NO_SUCH_CALL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn keeps_the_sandbox_from_the_server() {
    if !is_image_tested() {
        return;
    }
    let container = Container::start().await;
    let sched_setaffinity = call_number(122, 203);
    for script in [
        "kill(0, 1) or die $!;",
        &format!(
            "my $cpus = pack('Q', ~0); syscall({sched_setaffinity}, 1, 8, $cpus) == 0 or die $!;"
        ),
        // Both would outlive the time limit.
        "defined fork or die $!;",
        "defined shmget(0, 1, 0600) or die $!;",
    ] {
        container.assert_prevented(script, NO_SUCH_CALL);
    }

    let show_environment = |process: &str| {
        format!("open(my $file, '<', '/proc/{process}/environ') or die $!; print <$file>;")
    };
    let own = container.run(&show_environment("self"));
    assert!(
        String::from_utf8(own.stdout)
            .unwrap()
            .contains("SOUS_FILES_WEBHOOK_SECRETS=")
    );
    // The server protects itself, for kernels where the sandbox cannot.
    for output in [
        container.run(&show_environment("1")),
        container.run_in_sandbox(&show_environment("1")),
    ] {
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("Permission denied"), "{output:?}");
    }
}

/// Needs a kernel with Landlock, which Docker Desktop and the common distributions have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn keeps_the_sandbox_in_the_directory_of_its_job() {
    if !is_image_tested() {
        return;
    }
    let container = Container::start().await;
    // With PostgreSQL the server does not create it.
    let touched = container
        .server
        .run_in_container(&["touch", "/data/sous-files.db"]);
    assert!(touched.status.success(), "{touched:?}");
    for (mode, path) in [
        ("<", "/data/sous-files.db"),
        (">>", "/data/sous-files.db"),
        ("<", "/etc/passwd"),
        ("<", "/proc/1/status"),
        (">", "/tmp/outside"),
    ] {
        let script = format!("open(my $file, '{mode}', '{path}') or die $!;");
        container.assert_prevented(&script, "Permission denied");
    }

    // Landlock does not cover the attributes of files. This list of rights equals mode 600.
    let setxattr = call_number(5, 188);
    let script = format!(
        "my $path = '/data/sous-files.db'; my $name = 'system.posix_acl_access';
        my $rights = pack('V', 2) . pack('vvV' x 3, 1, 6, ~0, 4, 0, ~0, 32, 0, ~0);
        syscall({setxattr}, $path, $name, $rights, length $rights, 0) == 0 or die $!;"
    );
    container.assert_prevented(&script, NO_SUCH_CALL);
    let script = "sysopen(my $directory, '/tmp/job', 0) or die; chmod(0700, $directory) or die $!;";
    container.assert_prevented(script, NO_SUCH_CALL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_the_memory_and_the_files_of_the_sandbox() {
    if !is_image_tested() {
        return;
    }
    let container = Container::start().await;
    let script = "my $size = 600_000_000; my $text = 'x' x $size;";
    container.assert_prevented(script, "Out of memory");
    // Memory counts even when it is only reserved, or read-only.
    let mmap = call_number(222, 9);
    for protection in [0, 1] {
        let script = format!(
            "syscall({mmap}, 0, 600_000_000, {protection}, 0x4022, -1, 0) != -1 or die $!;"
        );
        container.assert_prevented(&script, "Cannot allocate memory");
    }
    // Shared memory can outlive the program.
    let script = format!("syscall({mmap}, 0, 4096, 3, 0x21, -1, 0) != -1 or die $!;");
    container.assert_prevented(&script, NO_SUCH_CALL);

    let write = |size: u32| {
        format!(
            "$SIG{{XFSZ}} = 'IGNORE'; open(my $file, '>', '/tmp/job/file') or die;
            print $file 'x' x {size}; close $file or die $!;"
        )
    };
    container.assert_prevented(&write(2_000_000), "File too large");
    let output = container.run_in_sandbox(&write(500_000));
    assert!(output.status.success(), "{output:?}");
}

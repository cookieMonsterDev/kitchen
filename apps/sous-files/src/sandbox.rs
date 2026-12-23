//! `sous-files sandbox`: limits this process, and then becomes the program that reads an
//! untrusted file. The program keeps its own directory and the system calls that conversions
//! need. This only takes rights away, so it may start any program.

use std::{
    convert::Infallible,
    env,
    ffi::OsString,
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Command},
};

use anyhow::{Context, ensure};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

#[cfg(target_os = "linux")]
pub use linux::can_confine_files;

/// The exit status when the program did not start. The dynamic loader uses the same one
/// when a library is missing, and ffmpeg never does.
pub const NOT_STARTED: i32 = 127;

const OPEN_FILES: u64 = 64;

/// Each thread gets a stack of this size. The usual 8 MiB count as memory even when unused,
/// which with a thread for each tile of a large photo leaves little for the file.
const STACK_BYTES: u64 = 1 << 20;

/// What the program may use.
#[derive(Clone, Copy, Debug)]
pub struct Allowance {
    /// Counts reserved memory too, and the program itself.
    pub memory_bytes: u64,
    /// Of all threads together.
    pub cpu_seconds: u64,
    /// For each file it writes.
    pub file_bytes: u64,
}

/// A command that runs `program` in `directory`, the only place where it may read and
/// write. Arguments added to it are those of the program.
pub fn command(allowance: Allowance, directory: &Path, program: &str) -> io::Result<Command> {
    let Allowance {
        memory_bytes,
        cpu_seconds,
        file_bytes,
    } = allowance;
    let mut command = Command::new(own_program()?);
    command
        .arg("sandbox")
        .args([memory_bytes, cpu_seconds, file_bytes].map(|limit| limit.to_string()))
        .arg(directory)
        .args(["--", program])
        .env_clear()
        // Otherwise the C library reserves 64 MiB for each thread.
        .env("MALLOC_ARENA_MAX", "1");
    if let Some(path) = env::var_os("PATH") {
        command.env("PATH", path);
    }
    Ok(command)
}

fn own_program() -> io::Result<PathBuf> {
    let program = env::current_exe()?;
    // Unit tests are a program of their own. Cargo puts the real one into a directory above.
    #[cfg(test)]
    let program = program
        .ancestors()
        .map(|directory| directory.join("sous-files"))
        .find(|program| program.is_file())
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(program)
}

/// Must run in a process with a single thread, because the limits of Linux apply to one.
pub fn run(arguments: impl Iterator<Item = OsString>) -> ! {
    let Err(error) = become_program(arguments);
    eprintln!("{error:#}");
    process::exit(NOT_STARTED)
}

fn become_program(mut arguments: impl Iterator<Item = OsString>) -> anyhow::Result<Infallible> {
    let mut next = || arguments.next().context("an argument is missing");
    let mut number = || -> anyhow::Result<u64> {
        let argument = next()?;
        let number = argument.to_str().and_then(|text| text.parse().ok());
        number.context("a limit is not a number")
    };
    let allowance = Allowance {
        memory_bytes: number()?,
        cpu_seconds: number()?,
        file_bytes: number()?,
    };
    let directory = PathBuf::from(next()?);
    ensure!(next()? == "--", "expected -- before the program");
    let program = next()?;

    env::set_current_dir(&directory)
        .with_context(|| format!("cannot enter {}", directory.display()))?;
    #[cfg(target_os = "linux")]
    linux::restrict()?;
    limit_resources(allowance).context("cannot limit resources")?;

    let error = Command::new(&program).args(arguments).exec();
    Err(error).with_context(|| format!("cannot start {}", program.display()))
}

fn limit_resources(allowance: Allowance) -> io::Result<()> {
    for (resource, limit) in [
        // macOS refuses to lower this one.
        #[cfg(target_os = "linux")]
        (Resource::As, allowance.memory_bytes),
        (Resource::Cpu, allowance.cpu_seconds),
        (Resource::Fsize, allowance.file_bytes),
        (Resource::Stack, STACK_BYTES),
        (Resource::Nofile, OPEN_FILES),
        (Resource::Core, 0),
    ] {
        let current_maximum = getrlimit(resource).maximum;
        let limit = Some(current_maximum.map_or(limit, |maximum| limit.min(maximum)));
        setrlimit(
            resource,
            Rlimit {
                current: limit,
                maximum: limit,
            },
        )?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn can_confine_files() -> bool {
    false
}

/// Landlock decides about files, and a filter of system calls about everything else.
#[cfg(target_os = "linux")]
mod linux {
    use std::{collections::BTreeMap, fs, os::fd::RawFd};

    use anyhow::Context;
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetError, make_bitflags, path_beneath_rules,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen,
        SeccompCmpOp::{Eq, Lt, MaskedEq},
        SeccompCondition, SeccompFilter, SeccompRule, apply_filter,
    };

    /// Where programs and their libraries are.
    const PROGRAM_PATHS: [&str; 4] = ["/usr", "/lib", "/lib64", "/etc/ld.so.cache"];

    /// What ffmpeg, its libraries and the C library need, with every version of them that is
    /// likely. Calls that conversions can do without are missing, such as naming a thread.
    const ALLOWED: &[i64] = &[
        // Starting and ending. `getpid` is for the shell that the tests run.
        libc::SYS_execve,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_getpid,
        libc::SYS_getrandom,
        libc::SYS_uname,
        // Memory. Without `mremap`, the C library copies.
        libc::SYS_brk,
        libc::SYS_madvise,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        // Threads.
        libc::SYS_futex,
        libc::SYS_rseq,
        libc::SYS_sched_getaffinity,
        libc::SYS_set_robust_list,
        libc::SYS_set_tid_address,
        // Files. Landlock decides which ones.
        libc::SYS_close,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_fstat,
        libc::SYS_lseek,
        libc::SYS_newfstatat,
        libc::SYS_openat,
        libc::SYS_pread64,
        libc::SYS_read,
        libc::SYS_readlinkat,
        libc::SYS_renameat,
        libc::SYS_statx,
        libc::SYS_write,
        libc::SYS_writev,
        // Landlock refuses new directories, but HLS needs the answer that one exists.
        libc::SYS_mkdirat,
        // Reacting to signals, but not sending any.
        libc::SYS_restart_syscall,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        // Time.
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_getrusage,
        libc::SYS_nanosleep,
    ];

    /// Older forms of these calls, which only x86-64 has.
    #[cfg(target_arch = "x86_64")]
    const ALLOWED_OLD: &[i64] = &[
        libc::SYS_access,
        libc::SYS_arch_prctl,
        libc::SYS_dup2,
        libc::SYS_gettimeofday,
        libc::SYS_lstat,
        libc::SYS_mkdir,
        libc::SYS_open,
        libc::SYS_readlink,
        libc::SYS_rename,
        libc::SYS_stat,
        libc::SYS_time,
    ];
    #[cfg(not(target_arch = "x86_64"))]
    const ALLOWED_OLD: &[i64] = &[];

    /// Leaves the program only the working directory.
    pub fn restrict() -> anyhow::Result<()> {
        close_inherited_files().context("cannot close inherited files")?;
        confine_files().context("cannot limit access to files")?;
        filter_system_calls().context("cannot filter system calls")
    }

    /// Whether the kernel can keep a program from the files outside its directory.
    pub fn can_confine_files() -> bool {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::ReadFile)
            .is_ok()
    }

    /// Leaves the program only its standard streams, whatever the server was started with.
    fn close_inherited_files() -> anyhow::Result<()> {
        let mut numbers = Vec::new();
        for file in fs::read_dir("/proc/self/fd")? {
            numbers.push(file?.file_name().to_string_lossy().parse::<RawFd>()?);
        }
        for number in numbers.into_iter().filter(|number| *number > 2) {
            // SAFETY: This process has just started, and none of its code owns an open file.
            // Safe code cannot close a file that it does not own.
            unsafe { libc::close(number) };
        }
        Ok(())
    }

    /// Does what the kernel supports, which can be nothing.
    fn confine_files() -> Result<(), RulesetError> {
        // Regular files only: the server opens what it finds in the directory, and a link
        // could lead it to its own files.
        let in_working_directory = make_bitflags!(AccessFs::{
            ReadFile | ReadDir | WriteFile | Truncate | MakeReg | RemoveFile
        });
        Ruleset::default()
            .handle_access(AccessFs::from_all(ABI::V10))?
            .create()?
            .add_rules(path_beneath_rules(
                PROGRAM_PATHS,
                AccessFs::from_read(ABI::V10),
            ))?
            .add_rules(path_beneath_rules(["."], in_working_directory))?
            .restrict_self()?;
        Ok(())
    }

    /// Every other call gets the answer of a kernel that does not know it, for which the C
    /// library is prepared. One of a foreign architecture, such as 32-bit x86, ends the process.
    fn filter_system_calls() -> anyhow::Result<()> {
        let calls = ALLOWED.iter().chain(ALLOWED_OLD);
        let mut rules: BTreeMap<_, _> = calls.map(|&call| (call, Vec::new())).collect();

        let memory_kind = libc::MAP_SHARED | libc::MAP_PRIVATE | libc::MAP_GROWSDOWN;
        for (call, argument, operator, value) in [
            // Another process would outlive this one.
            (
                libc::SYS_clone,
                0,
                MaskedEq(libc::CLONE_THREAD as u64),
                libc::CLONE_THREAD,
            ),
            // Shared memory and growing stacks do not count for the memory limit.
            (
                libc::SYS_mmap,
                3,
                MaskedEq(memory_kind as u64),
                libc::MAP_PRIVATE,
            ),
            // The limits of this process, which it can only lower.
            (libc::SYS_prlimit64, 0, Eq, 0),
            // From here on, commands can make the kernel send signals to another process.
            (libc::SYS_fcntl, 1, Lt, libc::F_SETOWN),
        ] {
            let condition =
                SeccompCondition::new(argument, SeccompCmpArgLen::Dword, operator, value as u64)?;
            rules.insert(call, vec![SeccompRule::new(vec![condition])?]);
        }

        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Errno(libc::ENOSYS as u32),
            SeccompAction::Allow,
            std::env::consts::ARCH.try_into()?,
        )?;
        // Also sets `no_new_privs`.
        apply_filter(&BpfProgram::try_from(filter)?)?;
        Ok(())
    }
}

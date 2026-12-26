//! The CPU time and memory of the server under test, from its cgroups (version 2).

use std::{
    fs,
    ops::{Add, AddAssign},
    path::{Path, PathBuf},
};

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub cpu: Cpu,
    pub memory: Memory,
}

/// In microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cpu {
    pub total: u64,
    pub user: u64,
    pub system: u64,
}

/// In bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Memory {
    /// Everything that the limit of the container counts, also cached files.
    pub current: u64,
    /// The memory of the process itself.
    pub anon: u64,
    /// The buffers of its sockets.
    pub sock: u64,
    /// The structures of the kernel for it, which include `slab`.
    pub kernel: u64,
    pub slab: u64,
}

impl Usage {
    /// Reads what all nodes of a server use together.
    pub fn of_all(cgroups: &[PathBuf]) -> anyhow::Result<Self> {
        let mut all = Self::default();
        for cgroup in cgroups {
            let Self { cpu, memory } = Self::read(cgroup)?;
            all.cpu += cpu;
            all.memory = all.memory.combine(memory, Add::add);
        }
        Ok(all)
    }

    pub fn read(cgroup: &Path) -> anyhow::Result<Self> {
        let read = |name: &str| {
            let path = cgroup.join(name);
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))
        };
        let (cpu, memory) = (read("cpu.stat")?, read("memory.stat")?);
        Ok(Self {
            cpu: Cpu {
                total: value(&cpu, "usage_usec")?,
                user: value(&cpu, "user_usec")?,
                system: value(&cpu, "system_usec")?,
            },
            memory: Memory {
                current: read("memory.current")?.trim().parse()?,
                anon: value(&memory, "anon")?,
                sock: value(&memory, "sock")?,
                kernel: value(&memory, "kernel")?,
                slab: value(&memory, "slab")?,
            },
        })
    }
}

impl AddAssign for Cpu {
    fn add_assign(&mut self, other: Self) {
        self.total += other.total;
        self.user += other.user;
        self.system += other.system;
    }
}

impl Cpu {
    /// The time used since an earlier reading, in seconds.
    pub fn since(self, earlier: Self) -> Value {
        let seconds = |now: u64, before: u64| (now - before) as f64 / 1e6;
        json!({
            "total": seconds(self.total, earlier.total),
            "user": seconds(self.user, earlier.user),
            "system": seconds(self.system, earlier.system),
        })
    }
}

impl Memory {
    /// Raises each value to that of another reading.
    pub fn raise_to(&mut self, other: Self) {
        *self = self.combine(other, u64::max);
    }

    fn combine(self, other: Self, combine: fn(u64, u64) -> u64) -> Self {
        Self {
            current: combine(self.current, other.current),
            anon: combine(self.anon, other.anon),
            sock: combine(self.sock, other.sock),
            kernel: combine(self.kernel, other.kernel),
            slab: combine(self.slab, other.slab),
        }
    }

    /// The growth since an earlier reading for each connection.
    pub fn per_connection(self, earlier: Self, connections: u64) -> Value {
        let share = |now: u64, before: u64| (now as f64 - before as f64) / connections as f64;
        json!({
            "current": share(self.current, earlier.current),
            "anon": share(self.anon, earlier.anon),
            "sock": share(self.sock, earlier.sock),
            "kernel": share(self.kernel, earlier.kernel),
            "slab": share(self.slab, earlier.slab),
        })
    }
}

fn value(table: &str, name: &str) -> anyhow::Result<u64> {
    let mut rows = table.lines().filter_map(|line| line.split_once(' '));
    let (_, value) = rows
        .find(|(key, _)| *key == name)
        .with_context(|| format!("the cgroup has no {name}"))?;
    Ok(value.parse()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_files_of_a_cgroup() {
        let cgroup = std::env::temp_dir().join(format!("load-cgroup-{}", std::process::id()));
        fs::create_dir_all(&cgroup).unwrap();
        let cpu = "usage_usec 30\nuser_usec 20\nsystem_usec 10\n";
        fs::write(cgroup.join("cpu.stat"), cpu).unwrap();
        let memory = "anon 1\nfile 9\nkernel 3\nsock 2\nslab_reclaimable 9\nslab 4\n";
        fs::write(cgroup.join("memory.stat"), memory).unwrap();
        fs::write(cgroup.join("memory.current"), "100\n").unwrap();
        let usage = Usage::read(&cgroup);
        let of_two = Usage::of_all(&[cgroup.clone(), cgroup.clone()]);
        fs::remove_dir_all(cgroup).unwrap();
        let (usage, of_two) = (usage.unwrap(), of_two.unwrap());
        assert_eq!((of_two.cpu.total, of_two.memory.anon), (60, 2));
        let mut highest = usage.memory;
        highest.raise_to(of_two.memory);
        highest.raise_to(usage.memory);
        assert_eq!(highest, of_two.memory);
        assert_eq!(
            (usage.cpu.total, usage.cpu.user, usage.cpu.system),
            (30, 20, 10)
        );
        let share = usage.memory.per_connection(Memory::default(), 4);
        assert_eq!(share["current"], 25.0);
        assert_eq!(share["slab"], 1.0);
        assert!(Usage::read(Path::new("/missing")).is_err());
    }
}

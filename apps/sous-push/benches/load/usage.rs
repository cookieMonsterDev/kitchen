//! The CPU time and memory of the containers of a run, from their cgroups (version 2).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Context;
use serde_json::{Value, json};
use tokio_util::task::AbortOnDropHandle;

/// The container of the generator itself.
const OWN_CGROUP: &str = "/sys/fs/cgroup";

const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);

/// Measures from its start to its end.
pub struct Meter {
    started_at: Instant,
    containers: Arc<Vec<Container>>,
    _samples: AbortOnDropHandle<()>,
}

struct Container {
    role: String,
    directory: PathBuf,
    cpus: u64,
    cpu_us_before: u64,
    peak: Mutex<Memory>,
}

/// In bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Memory {
    /// What the processes use, with the buffers of their sockets and the structures of the kernel for
    /// them. Without cached files, which the kernel drops when it needs the memory.
    used: u64,
    /// All that the limit of the container counts.
    current: u64,
}

impl Meter {
    /// Of these containers by their role, and of the generator if it runs in one.
    pub fn start(cgroups: &BTreeMap<String, PathBuf>) -> anyhow::Result<Self> {
        let mut directories = cgroups.clone();
        let own = Path::new(OWN_CGROUP);
        // The root cgroup of a host has no `memory.current`.
        if own.join("memory.current").exists() {
            directories.insert("generator".to_owned(), own.to_owned());
        }
        let containers = directories.into_iter().map(|(role, directory)| {
            anyhow::Ok(Container {
                role,
                cpus: cpus(&read(&directory, "cpuset.cpus.effective")?)?,
                cpu_us_before: cpu_us(&directory)?,
                peak: Mutex::new(Memory::read(&directory)?),
                directory,
            })
        });
        let containers = Arc::new(containers.collect::<anyhow::Result<Vec<_>>>()?);
        let samples = tokio::spawn(sample(Arc::clone(&containers)));
        Ok(Self {
            started_at: Instant::now(),
            containers,
            _samples: AbortOnDropHandle::new(samples),
        })
    }

    /// What each container used, and for each of so many deliveries.
    pub fn finish(self, deliveries: u64) -> anyhow::Result<Value> {
        let seconds = self.started_at.elapsed().as_secs_f64();
        let usage = self.containers.iter().map(|container| {
            let cpu_us = cpu_us(&container.directory)? - container.cpu_us_before;
            let cpu_seconds = cpu_us as f64 / 1e6;
            let peak = *container
                .peak
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let usage = json!({
                "cpu_seconds": cpu_seconds,
                "cpu_us_per_delivery": cpu_us as f64 / deliveries.max(1) as f64,
                "busy_share": cpu_seconds / seconds / container.cpus as f64,
                "peak_memory_bytes": peak.used,
                "peak_memory_with_files_bytes": peak.current,
            });
            Ok((container.role.clone(), usage))
        });
        Ok(Value::Object(usage.collect::<anyhow::Result<_>>()?))
    }
}

async fn sample(containers: Arc<Vec<Container>>) {
    loop {
        tokio::time::sleep(SAMPLE_INTERVAL).await;
        for container in containers.iter() {
            // A container that has ended fails the run elsewhere.
            if let Ok(memory) = Memory::read(&container.directory) {
                let mut peak = container
                    .peak
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                peak.used = peak.used.max(memory.used);
                peak.current = peak.current.max(memory.current);
            }
        }
    }
}

impl Memory {
    fn read(cgroup: &Path) -> anyhow::Result<Self> {
        let table = read(cgroup, "memory.stat")?;
        let mut used = 0;
        for name in ["anon", "kernel", "sock"] {
            used += value(&table, name)?;
        }
        Ok(Self {
            used,
            current: read(cgroup, "memory.current")?.trim().parse()?,
        })
    }
}

fn cpu_us(cgroup: &Path) -> anyhow::Result<u64> {
    value(&read(cgroup, "cpu.stat")?, "usage_usec")
}

fn read(cgroup: &Path, file: &str) -> anyhow::Result<String> {
    let path = cgroup.join(file);
    fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))
}

fn value(table: &str, name: &str) -> anyhow::Result<u64> {
    let mut rows = table.lines().filter_map(|line| line.split_once(' '));
    let row = rows.find(|(key, _)| *key == name);
    let (_, value) = row.with_context(|| format!("the cgroup has no {name}"))?;
    Ok(value.parse()?)
}

/// How many CPUs are in a list such as `0-1,4`.
fn cpus(list: &str) -> anyhow::Result<u64> {
    let mut count = 0;
    for part in list.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        count += last.parse::<u64>()? + 1 - first.parse::<u64>()?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(cgroup: &Path, cpu_us: u64, memory: u64) {
        let files = [
            ("cpu.stat", format!("usage_usec {cpu_us}\nuser_usec 1\n")),
            ("cpuset.cpus.effective", "0-1\n".to_owned()),
            ("memory.current", format!("{}\n", memory + 1000)),
            (
                "memory.stat",
                format!("anon {memory}\nfile 1000\nkernel 20\nsock 3\nslab 9\n"),
            ),
        ];
        for (name, content) in files {
            fs::write(cgroup.join(name), content).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn measures_only_what_happens_meanwhile() {
        let cgroup = tempfile::tempdir().unwrap();
        write(cgroup.path(), 5_000_000, 100);
        let cgroups = BTreeMap::from([("server".to_owned(), cgroup.path().to_owned())]);
        let meter = Meter::start(&cgroups).unwrap();
        write(cgroup.path(), 5_500_000, 400);
        tokio::time::sleep(SAMPLE_INTERVAL * 2).await;
        write(cgroup.path(), 6_000_000, 200);

        let usage = meter.finish(1000).unwrap();
        let server = &usage["server"];
        assert_eq!(server["cpu_seconds"], 1.0);
        assert_eq!(server["cpu_us_per_delivery"], 1000.0);
        assert_eq!(server["peak_memory_bytes"], 423);
        assert_eq!(server["peak_memory_with_files_bytes"], 1400);
    }

    #[tokio::test]
    async fn a_missing_container_is_an_error() {
        let cgroups = BTreeMap::from([("server".to_owned(), PathBuf::from("/missing"))]);
        assert!(Meter::start(&cgroups).is_err());
    }

    #[test]
    fn counts_the_cpus_of_a_list() {
        assert_eq!(cpus("0-1\n").unwrap(), 2);
        assert_eq!(cpus("0-2,5").unwrap(), 4);
        assert!(cpus("").is_err());
    }
}

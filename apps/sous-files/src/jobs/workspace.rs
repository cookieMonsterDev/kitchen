//! Temporary files, which are gone when their job ends and when their node crashed.

use std::{
    ffi::OsStr,
    fs::{self, File, TryLockError},
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::Path,
};

use rustix::process::geteuid;
use tempfile::TempDir;
use tracing::warn;

const PREFIX: &str = "sous-files-";

/// Locked by a node for as long as it lives, which tells others that its files are in use.
const LOCK: &str = "lock";

/// The directory of this node. Dropping it deletes it.
pub struct Workspace {
    directory: TempDir,
    _lock: File,
}

impl Workspace {
    /// Creates a directory in `parent`, and deletes those that crashed nodes have left there.
    pub fn create(parent: &Path) -> io::Result<Self> {
        delete_abandoned(parent)?;
        loop {
            if let Some(workspace) = Self::try_create(parent)? {
                return Ok(workspace);
            }
        }
    }

    /// Returns `None` when another starting node took the directory for an abandoned one,
    /// before it was locked.
    fn try_create(parent: &Path) -> io::Result<Option<Self>> {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir_in(parent)?;
        let path = directory.path().join(LOCK);
        let lock = match File::create_new(&path) {
            Ok(lock) => lock,
            // The kind of error for a deleted directory differs between systems.
            Err(_) if !directory.path().exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        Ok(path.exists().then_some(Self {
            directory,
            _lock: lock,
        }))
    }

    /// Creates a directory for one job. Dropping it deletes it.
    pub fn job_directory(&self) -> io::Result<TempDir> {
        tempfile::tempdir_in(self.directory.path())
    }
}

fn delete_abandoned(parent: &Path) -> io::Result<()> {
    for entry in fs::read_dir(parent)? {
        let path = entry?.path();
        let name = path.file_name().and_then(OsStr::to_str);
        if !name.is_some_and(|name| name.starts_with(PREFIX)) {
            continue;
        }
        // Others can put anything into a shared directory, such as a lock that never opens.
        let owner = fs::symlink_metadata(&path).map(|metadata| metadata.uid());
        if owner.ok() != Some(geteuid().as_raw()) {
            continue;
        }
        let lock = match File::open(path.join(LOCK)) {
            Ok(lock) => lock,
            Err(error) => {
                // Its node crashed before it created the lock, or is about to create it. In
                // the second case the node notices.
                if error.kind() == ErrorKind::NotFound {
                    let _ = fs::remove_dir(&path);
                }
                continue;
            }
        };
        if lock.try_lock().is_ok()
            && let Err(error) = fs::remove_dir_all(&path)
            && error.kind() != ErrorKind::NotFound
        {
            warn!(path = %path.display(), %error, "cannot delete old temporary files");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, thread};

    use tempfile::tempdir;

    use super::*;

    fn entries(directory: &Path) -> Vec<PathBuf> {
        let entries = fs::read_dir(directory).unwrap();
        entries.map(|entry| entry.unwrap().path()).collect()
    }

    /// Leaves everything behind but the lock, like a crash.
    fn crash(workspace: Workspace) -> PathBuf {
        let Workspace { directory, _lock } = workspace;
        directory.keep()
    }

    #[test]
    fn deletes_only_what_crashed_nodes_left() {
        let parent = tempdir().unwrap();
        let unrelated = parent.path().join("photos");
        fs::create_dir(&unrelated).unwrap();
        let [first, second, crashed] = [(); 3].map(|()| Workspace::create(parent.path()).unwrap());
        for workspace in [&first, &second, &crashed] {
            let job = workspace.job_directory().unwrap().keep();
            fs::write(job.join("input"), "a").unwrap();
        }
        let live = [&first, &second].map(|node| node.directory.path().to_owned());
        let crashed = crash(crashed);
        let without_lock = parent.path().join("sous-files-new");
        fs::create_dir(&without_lock).unwrap();

        let third = Workspace::create(parent.path()).unwrap();
        for deleted in [crashed, without_lock] {
            assert!(!deleted.exists(), "{}", deleted.display());
        }
        for kept in &live {
            assert_eq!(entries(kept).len(), 2, "the lock and one job");
        }
        assert!(unrelated.exists());

        drop((first, second, third));
        assert_eq!(entries(parent.path()), [unrelated]);
    }

    #[test]
    fn nodes_that_start_together_do_not_delete_each_other() {
        let parent = tempdir().unwrap();
        for _ in 0..20 {
            crash(Workspace::create(parent.path()).unwrap());
            let nodes: Vec<_> = thread::scope(|scope| {
                let start = || scope.spawn(|| Workspace::create(parent.path()).unwrap());
                let starting: Vec<_> = (0..8).map(|_| start()).collect();
                let started = starting.into_iter().map(|node| node.join().unwrap());
                started.collect()
            });
            for node in &nodes {
                assert!(node.directory.path().join(LOCK).exists());
                node.job_directory().unwrap();
            }
            assert_eq!(entries(parent.path()).len(), nodes.len());
        }
    }

    #[test]
    fn deletes_the_files_of_a_job_with_its_directory() {
        let parent = tempdir().unwrap();
        let workspace = Workspace::create(parent.path()).unwrap();
        let job = workspace.job_directory().unwrap();
        fs::write(job.path().join("input"), "a").unwrap();
        let path = job.path().to_owned();
        drop(job);
        assert!(!path.exists());
    }

    #[test]
    fn needs_an_existing_directory() {
        assert!(Workspace::create(Path::new("/missing")).is_err());
    }
}

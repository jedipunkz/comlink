//! Runtime directory: sockets, lock file (DESIGN.md §4.2).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use comlink_proto::paths::{DAEMON_LOCK, DAEMON_SOCKET, default_runtime_dir};
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::Uid;

/// Unix socket paths are limited to ~108 bytes on Linux.
const MAX_SOCKET_PATH: usize = 100;

#[derive(Debug, Clone)]
pub struct RuntimeDir {
    root: PathBuf,
}

impl RuntimeDir {
    pub fn resolve(explicit: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match explicit {
            Some(p) => p,
            None => default_runtime_dir()
                .context("cannot determine runtime directory: set XDG_RUNTIME_DIR or HOME")?,
        };
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn socket_path(&self) -> PathBuf {
        self.root.join(DAEMON_SOCKET)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join(DAEMON_LOCK)
    }

    /// Create the directory with mode 0700, or verify an existing one is
    /// owned by us and not accessible to others.
    pub fn ensure(&self) -> anyhow::Result<()> {
        if !self.root.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.root)
                .with_context(|| format!("create {}", self.root.display()))?;
            // `recursive` applies the mode to the last component only if it
            // was created by this call; enforce it explicitly.
            fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        }
        let meta = fs::symlink_metadata(&self.root)
            .with_context(|| format!("stat {}", self.root.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", self.root.display());
        }
        if meta.uid() != Uid::current().as_raw() {
            bail!("{} is not owned by the current user", self.root.display());
        }
        if meta.mode() & 0o077 != 0 {
            bail!(
                "{} is accessible by other users (mode {:o}); run `chmod 700` on it",
                self.root.display(),
                meta.mode() & 0o777
            );
        }
        let sock = self.socket_path();
        if sock.as_os_str().len() > MAX_SOCKET_PATH {
            bail!(
                "socket path {} is too long for a Unix socket; use --runtime-dir with a shorter path",
                sock.display()
            );
        }
        Ok(())
    }

    /// Take the daemon lock. Fails if another daemon holds it. The lock file
    /// contains the daemon's PID.
    pub fn lock(&self) -> anyhow::Result<DaemonLock> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.lock_path())
            .with_context(|| format!("open {}", self.lock_path().display()))?;
        let mut lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
            anyhow::anyhow!(
                "another comlink-agent daemon is running (lock {}): {e}",
                self.lock_path().display()
            )
        })?;
        lock.set_len(0)?;
        writeln!(&mut *lock, "{}", std::process::id())?;
        lock.flush()?;
        Ok(DaemonLock { _lock: lock })
    }
}

/// Held for the daemon's lifetime.
pub struct DaemonLock {
    _lock: Flock<File>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_private_dir_and_rejects_open_one() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = RuntimeDir::resolve(Some(tmp.path().join("rt"))).unwrap();
        rt.ensure().unwrap();
        let mode = fs::metadata(rt.root()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);

        fs::set_permissions(rt.root(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(rt.ensure().is_err());
    }

    #[test]
    fn second_lock_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = RuntimeDir::resolve(Some(tmp.path().join("rt"))).unwrap();
        rt.ensure().unwrap();
        let _first = rt.lock().unwrap();
        assert!(rt.lock().is_err());
        let pid = fs::read_to_string(rt.lock_path()).unwrap();
        assert_eq!(pid.trim(), std::process::id().to_string());
    }
}

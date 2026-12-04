//! Runtime directory: sockets, lock file (DESIGN.md §4.2).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use comlink_proto::paths::{DAEMON_LOCK, DAEMON_SOCKET, MAX_SOCKET_PATH, default_runtime_dir};
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::Uid;
use tokio::net::UnixListener;

/// Identity of a file: `(device, inode)`.
pub type FileId = (u64, u64);

fn file_id(meta: &fs::Metadata) -> FileId {
    (meta.dev(), meta.ino())
}

/// Identity of the file now at `path`, without following symlinks.
pub fn path_id(path: &Path) -> Option<FileId> {
    fs::symlink_metadata(path).ok().map(|m| file_id(&m))
}

#[derive(Debug, Clone)]
pub struct RuntimeDir {
    root: PathBuf,
}

impl RuntimeDir {
    pub fn resolve(explicit: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = explicit.unwrap_or_else(|| {
            default_runtime_dir(std::env::var_os("HOME").as_deref(), Uid::current().as_raw())
        });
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
        Ok(DaemonLock {
            path: self.lock_path(),
            lock,
        })
    }

    /// Bind the daemon socket, replacing a stale one. Call only while
    /// holding the lock. Returns the listener and the socket file's identity.
    pub fn bind(&self) -> anyhow::Result<(UnixListener, FileId)> {
        let sock = self.socket_path();
        // We hold the lock, so an existing socket is stale.
        match fs::remove_file(&sock) {
            Ok(()) => tracing::info!(path = %sock.display(), "removed stale socket"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", sock.display())),
        }
        let listener =
            UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
        let id = path_id(&sock).with_context(|| format!("stat {}", sock.display()))?;
        Ok((listener, id))
    }
}

/// Held for the daemon's lifetime.
pub struct DaemonLock {
    path: PathBuf,
    lock: Flock<File>,
}

impl DaemonLock {
    /// Whether the lock file at its path is still the file we hold locked.
    /// `false` once it was deleted or replaced (e.g. by a cleaner), after
    /// which another daemon could lock a new file there.
    pub fn is_current(&self) -> bool {
        match self.lock.metadata() {
            Ok(held) => path_id(&self.path) == Some(file_id(&held)),
            Err(_) => false,
        }
    }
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

    #[test]
    fn lock_notices_removed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = RuntimeDir::resolve(Some(tmp.path().join("rt"))).unwrap();
        rt.ensure().unwrap();
        let lock = rt.lock().unwrap();
        assert!(lock.is_current());
        fs::remove_file(rt.lock_path()).unwrap();
        assert!(!lock.is_current());
        // A new lock file can be taken: that is what the daemon prevents by
        // re-locking as soon as it notices.
        let again = rt.lock().unwrap();
        assert!(again.is_current());
    }
}

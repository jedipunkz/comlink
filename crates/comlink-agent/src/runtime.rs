//! Runtime directory: sockets, lock file (DESIGN.md §4.2, §7.3).
//!
//! The directory is validated once through a file descriptor opened with
//! `O_NOFOLLOW`; the lock file, the log and the socket are then reached
//! relative to that descriptor, so swapping a path component after the
//! check cannot redirect them (#7).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use comlink_proto::paths::{DAEMON_LOCK, DAEMON_SOCKET, MAX_SOCKET_PATH, default_runtime_dir};
use nix::fcntl::{AtFlags, Flock, FlockArg, OFlag, openat};
use nix::sys::stat::{FchmodatFlags, Mode, fchmodat, fstatat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, unlinkat};
use tokio::net::{UnixListener, UnixStream};

const DAEMON_LOG: &str = "daemon.log";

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

    pub fn log_path(&self) -> PathBuf {
        self.root.join(DAEMON_LOG)
    }

    /// Create the directory with mode 0700 if needed, then open and verify
    /// it: a real directory (not a symlink), owned by us, not accessible to
    /// others, and with no ancestor that another user could rename it out
    /// of.
    pub fn ensure(&self) -> anyhow::Result<OpenDir> {
        let root = &self.root;
        if fs::symlink_metadata(root).is_err() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)
                .with_context(|| format!("create {}", root.display()))?;
        }
        check_ancestors(root)?;
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
            .open(root)
            .with_context(|| {
                format!(
                    "open {} (it must be a directory, not a symlink)",
                    root.display()
                )
            })?;
        let meta = dir.metadata()?;
        if !meta.is_dir() {
            bail!("{} is not a directory", root.display());
        }
        if meta.uid() != Uid::current().as_raw() {
            bail!("{} is not owned by the current user", root.display());
        }
        if meta.mode() & 0o077 != 0 {
            bail!(
                "{} is accessible by other users (mode {:o}); run `chmod 700` on it",
                root.display(),
                meta.mode() & 0o777
            );
        }
        if self.socket_path().as_os_str().len() > MAX_SOCKET_PATH {
            bail!(
                "socket path {} is too long for a Unix socket; use --runtime-dir with a shorter path",
                self.socket_path().display()
            );
        }
        Ok(OpenDir {
            rt: self.clone(),
            fd: OwnedFd::from(dir),
        })
    }
}

/// Refuse a directory that another user could move or replace: every
/// ancestor must be owned by root or us, and not writable by others (or by
/// a group other than our own) unless it has the sticky bit, like /tmp.
fn check_ancestors(root: &Path) -> anyhow::Result<()> {
    let canonical =
        fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?;
    let uid = Uid::current().as_raw();
    let gid = Gid::current().as_raw();
    for dir in canonical.ancestors().skip(1) {
        let meta = fs::metadata(dir).with_context(|| format!("stat {}", dir.display()))?;
        let mode = meta.mode();
        let sticky = mode & 0o1000 != 0;
        let unsafe_reason = if meta.uid() != 0 && meta.uid() != uid {
            Some("is owned by another user")
        } else if mode & 0o002 != 0 && !sticky {
            Some("is writable by all users")
        } else if mode & 0o020 != 0 && !sticky && meta.gid() != gid {
            Some("is writable by a group")
        } else {
            None
        };
        if let Some(reason) = unsafe_reason {
            bail!(
                "unsafe runtime directory {}: ancestor {} {reason} (mode {:o}); choose another --runtime-dir",
                root.display(),
                dir.display(),
                mode & 0o7777
            );
        }
    }
    Ok(())
}

/// A validated runtime directory, held open.
pub struct OpenDir {
    rt: RuntimeDir,
    fd: OwnedFd,
}

impl OpenDir {
    pub fn runtime(&self) -> &RuntimeDir {
        &self.rt
    }

    /// Path of `name` inside the opened directory itself. On Linux this goes
    /// through `/proc/self/fd`, which refers to the directory we validated
    /// even if its path has been changed since.
    fn at(&self, name: &str) -> PathBuf {
        let via_fd = PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd()));
        if via_fd.is_dir() {
            via_fd.join(name)
        } else {
            self.rt.root.join(name)
        }
    }

    fn open_at(&self, name: &str, flags: OFlag) -> anyhow::Result<File> {
        let fd = openat(
            self.fd.as_fd(),
            name,
            flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .with_context(|| format!("open {}", self.rt.root.join(name).display()))?;
        Ok(File::from(fd))
    }

    /// Take the daemon lock. Fails if another daemon holds it. The lock file
    /// contains the daemon's PID.
    pub fn lock(&self) -> anyhow::Result<DaemonLock> {
        let file = self.open_at(DAEMON_LOCK, OFlag::O_RDWR | OFlag::O_CREAT)?;
        let mut lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
            anyhow::anyhow!(
                "another comlink-agent daemon is running (lock {}): {e}",
                self.rt.lock_path().display()
            )
        })?;
        lock.set_len(0)?;
        writeln!(&mut *lock, "{}", std::process::id())?;
        lock.flush()?;
        Ok(DaemonLock {
            path: self.rt.lock_path(),
            lock,
        })
    }

    /// The saved-state directory `state` inside this one (DESIGN.md §5.6).
    pub fn state(&self) -> anyhow::Result<crate::state::StateDir> {
        crate::state::StateDir::open(&self.fd)
    }

    /// Open the daemon log for appending.
    pub fn open_log(&self) -> anyhow::Result<File> {
        self.open_at(
            DAEMON_LOG,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_APPEND,
        )
    }

    /// Identity of the socket file in this directory.
    pub fn socket_id(&self) -> Option<FileId> {
        fstatat(self.fd.as_fd(), DAEMON_SOCKET, AtFlags::AT_SYMLINK_NOFOLLOW)
            .ok()
            // The field types differ between platforms.
            .map(|st| {
                #[allow(clippy::unnecessary_cast)]
                (st.st_dev as u64, st.st_ino as u64)
            })
    }

    /// Remove the socket if it is still the one identified by `id`.
    pub fn remove_socket(&self, id: FileId) {
        if self.socket_id() == Some(id) {
            let _ = unlinkat(self.fd.as_fd(), DAEMON_SOCKET, UnlinkatFlags::NoRemoveDir);
        }
    }

    /// Bind the daemon socket, replacing a stale one. Call only while
    /// holding the lock. Returns the listener and the socket file's identity.
    pub fn bind(&self) -> anyhow::Result<(UnixListener, FileId)> {
        let shown = self.rt.socket_path();
        // We hold the lock, so an existing socket is stale.
        match unlinkat(self.fd.as_fd(), DAEMON_SOCKET, UnlinkatFlags::NoRemoveDir) {
            Ok(()) => tracing::info!(path = %shown.display(), "removed stale socket"),
            Err(nix::errno::Errno::ENOENT) => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", shown.display())),
        }
        let listener = UnixListener::bind(self.at(DAEMON_SOCKET))
            .with_context(|| format!("bind {}", shown.display()))?;
        fchmodat(
            self.fd.as_fd(),
            DAEMON_SOCKET,
            Mode::from_bits_truncate(0o600),
            FchmodatFlags::FollowSymlink,
        )
        .with_context(|| format!("chmod {}", shown.display()))?;
        let id = self
            .socket_id()
            .with_context(|| format!("stat {}", shown.display()))?;
        Ok((listener, id))
    }

    /// Connect to the daemon socket and check that the daemon runs as the
    /// current user, so a socket planted by someone else is never used.
    pub async fn connect(&self) -> std::io::Result<UnixStream> {
        let stream = UnixStream::connect(self.at(DAEMON_SOCKET)).await?;
        let cred = stream.peer_cred()?;
        if cred.uid() != Uid::current().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is served by uid {}, not by the current user",
                    self.rt.socket_path().display(),
                    cred.uid()
                ),
            ));
        }
        Ok(stream)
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
    use std::os::unix::fs::PermissionsExt;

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
        let d = rt.ensure().unwrap();
        let _first = d.lock().unwrap();
        assert!(d.lock().is_err());
        let pid = fs::read_to_string(rt.lock_path()).unwrap();
        assert_eq!(pid.trim(), std::process::id().to_string());
    }

    #[test]
    fn lock_notices_removed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = RuntimeDir::resolve(Some(tmp.path().join("rt"))).unwrap();
        let d = rt.ensure().unwrap();
        let lock = d.lock().unwrap();
        assert!(lock.is_current());
        fs::remove_file(rt.lock_path()).unwrap();
        assert!(!lock.is_current());
        // A new lock file can be taken: that is what the daemon prevents by
        // re-locking as soon as it notices.
        let again = d.lock().unwrap();
        assert!(again.is_current());
    }

    #[test]
    fn rejects_symlinked_dir_and_unsafe_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        // Symlink in place of the directory.
        let real = tmp.path().join("real");
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = RuntimeDir::resolve(Some(link))
            .unwrap()
            .ensure()
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");

        // World-writable, non-sticky parent.
        let open = tmp.path().join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let err = RuntimeDir::resolve(Some(open.join("rt")))
            .unwrap()
            .ensure()
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("writable by all users"),
            "{err:#}"
        );

        // Sticky parent (like /tmp) is fine.
        fs::set_permissions(&open, fs::Permissions::from_mode(0o1777)).unwrap();
        RuntimeDir::resolve(Some(open.join("rt")))
            .unwrap()
            .ensure()
            .unwrap();
    }

    #[tokio::test]
    async fn bind_and_connect_through_the_directory_fd() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = RuntimeDir::resolve(Some(tmp.path().join("rt"))).unwrap();
        let d = rt.ensure().unwrap();
        let (listener, id) = d.bind().unwrap();
        assert_eq!(path_id(&rt.socket_path()), Some(id));
        let mode = fs::symlink_metadata(rt.socket_path()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let accept = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
        d.connect().await.unwrap();
        accept.await.unwrap().unwrap();
        d.remove_socket(id);
        assert!(!rt.socket_path().exists());
    }
}

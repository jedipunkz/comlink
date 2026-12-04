//! Saved state: what the daemon writes so that the next daemon can restore
//! its sessions (DESIGN.md §5.6).
//!
//! ```text
//! <runtime>/state/layout        SavedLayout
//! <runtime>/state/panes/<id>    SavedPane
//! ```
//!
//! Each file is a 4-byte big-endian format version followed by postcard.
//! Files are written to a temporary name and renamed, and reached relative
//! to the directory's descriptor, like the socket.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, bail};
use comlink_proto::{ExitInfo, Layout};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::{Uid, UnlinkatFlags, unlinkat};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Bumped on any incompatible change to the types below. Files of another
/// version are ignored (DESIGN.md §5.6.3).
pub const FORMAT_VERSION: u32 = 1;

const LAYOUT: &str = "layout";
const PANES: &str = "panes";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLayout {
    pub next_session: u64,
    pub next_window: u64,
    pub next_pane: u64,
    pub sessions: Vec<SavedSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub id: String,
    pub name: Option<String>,
    pub created_at: u64,
    pub active_window: String,
    pub windows: Vec<SavedWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub id: String,
    pub name: Option<String>,
    pub layout: Layout,
    pub active_pane: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPane {
    pub cols: u16,
    pub rows: u16,
    /// Raw bytes of the path (it need not be UTF-8).
    pub cwd: Option<Vec<u8>>,
    /// Shell command line to start instead of the shell (DESIGN.md §5.7).
    pub resume: Option<String>,
    pub exited: Option<ExitInfo>,
    /// Unix seconds.
    pub exited_at: Option<u64>,
    /// Snapshot data: screen and scrollback (DESIGN.md §5.2).
    pub screen: Vec<u8>,
}

/// IDs are decimal numbers; anything else would not be a safe file name.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

fn encode<T: Serialize>(value: &T) -> anyhow::Result<Vec<u8>> {
    let mut out = FORMAT_VERSION.to_be_bytes().to_vec();
    out.extend(postcard::to_stdvec(value)?);
    Ok(out)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    let Some((version, body)) = bytes.split_first_chunk::<4>() else {
        bail!("file too short");
    };
    let version = u32::from_be_bytes(*version);
    if version != FORMAT_VERSION {
        bail!("format version {version}, this agent reads {FORMAT_VERSION}");
    }
    Ok(postcard::from_bytes(body)?)
}

/// `<runtime>/state`, held open.
pub struct StateDir {
    root: OwnedFd,
    panes: OwnedFd,
}

/// Open (creating if needed) directory `name` in `parent`: mode 0700, ours,
/// not a symlink.
fn open_subdir(parent: impl AsFd, name: &str) -> anyhow::Result<OwnedFd> {
    match mkdirat(parent.as_fd(), name, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(e) => return Err(e).with_context(|| format!("create {name}")),
    }
    let fd = openat(
        parent.as_fd(),
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("open {name} (it must be a directory, not a symlink)"))?;
    let meta = File::from(fd.try_clone()?).metadata()?;
    if meta.uid() != Uid::current().as_raw() || meta.mode() & 0o077 != 0 {
        bail!("{name} must be owned by the current user with mode 0700");
    }
    Ok(fd)
}

impl StateDir {
    /// Open `state` inside the runtime directory `runtime`.
    pub fn open(runtime: impl AsFd) -> anyhow::Result<Self> {
        let root = open_subdir(runtime, "state")?;
        let panes = open_subdir(&root, PANES)?;
        Ok(Self { root, panes })
    }

    fn write(dir: &OwnedFd, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let tmp = format!(".{name}.tmp");
        let fd = openat(
            dir.as_fd(),
            tmp.as_str(),
            OFlag::O_WRONLY
                | OFlag::O_CREAT
                | OFlag::O_TRUNC
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .with_context(|| format!("create {tmp}"))?;
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        file.sync_data()?;
        renameat(dir.as_fd(), tmp.as_str(), dir.as_fd(), name)
            .with_context(|| format!("rename {tmp}"))?;
        Ok(())
    }

    fn read(dir: &OwnedFd, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let fd = match openat(
            dir.as_fd(),
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("open {name}")),
        };
        let mut bytes = Vec::new();
        File::from(fd).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub fn save_layout(&self, layout: &SavedLayout) -> anyhow::Result<()> {
        Self::write(&self.root, LAYOUT, &encode(layout)?)
    }

    /// `None` if nothing was saved.
    pub fn load_layout(&self) -> anyhow::Result<Option<SavedLayout>> {
        Self::read(&self.root, LAYOUT)?
            .map(|b| decode(&b))
            .transpose()
    }

    /// Move an unreadable layout file out of the way, so that it is kept
    /// but not overwritten (DESIGN.md §5.6.3).
    pub fn set_aside_layout(&self) {
        let aside = format!("{LAYOUT}.unreadable");
        if let Err(e) = renameat(self.root.as_fd(), LAYOUT, self.root.as_fd(), aside.as_str()) {
            tracing::warn!(error = %e, "cannot move the unreadable layout aside");
        }
    }

    pub fn save_pane(&self, id: &str, pane: &SavedPane) -> anyhow::Result<()> {
        if !valid_id(id) {
            bail!("invalid pane id {id:?}");
        }
        Self::write(&self.panes, id, &encode(pane)?)
    }

    pub fn load_pane(&self, id: &str) -> anyhow::Result<Option<SavedPane>> {
        if !valid_id(id) {
            bail!("invalid pane id {id:?}");
        }
        Self::read(&self.panes, id)?.map(|b| decode(&b)).transpose()
    }

    pub fn remove_pane(&self, id: &str) {
        if valid_id(id) {
            let _ = unlinkat(self.panes.as_fd(), id, UnlinkatFlags::NoRemoveDir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comlink_proto::SplitDirection;
    use std::os::unix::fs::PermissionsExt;

    fn open(tmp: &tempfile::TempDir) -> StateDir {
        StateDir::open(File::open(tmp.path()).unwrap()).unwrap()
    }

    #[test]
    fn roundtrip_and_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = open(&tmp);
        assert_eq!(dir.load_layout().unwrap(), None);
        let layout = SavedLayout {
            next_session: 3,
            next_window: 4,
            next_pane: 6,
            sessions: vec![SavedSession {
                id: "2".into(),
                name: Some("work".into()),
                created_at: 7,
                active_window: "3".into(),
                windows: vec![SavedWindow {
                    id: "3".into(),
                    name: None,
                    layout: Layout::Split {
                        direction: SplitDirection::Down,
                        children: vec![Layout::Pane("4".into()), Layout::Pane("5".into())],
                    },
                    active_pane: "5".into(),
                }],
            }],
        };
        dir.save_layout(&layout).unwrap();
        assert_eq!(dir.load_layout().unwrap(), Some(layout));
        let pane = SavedPane {
            cols: 80,
            rows: 24,
            cwd: Some(b"/tmp/\xff".to_vec()),
            resume: Some("claude --continue".into()),
            exited: None,
            exited_at: None,
            screen: b"\x1bchello".to_vec(),
        };
        dir.save_pane("4", &pane).unwrap();
        assert_eq!(dir.load_pane("4").unwrap(), Some(pane));
        assert_eq!(dir.load_pane("5").unwrap(), None);
        let mode = |p: &str| std::fs::metadata(tmp.path().join(p)).unwrap().mode() & 0o777;
        assert_eq!(mode("state"), 0o700);
        assert_eq!(mode("state/panes"), 0o700);
        assert_eq!(mode("state/layout"), 0o600);
        assert_eq!(mode("state/panes/4"), 0o600);
        dir.remove_pane("4");
        assert_eq!(dir.load_pane("4").unwrap(), None);
        // Reopening finds the files.
        assert!(open(&tmp).load_layout().unwrap().is_some());
    }

    #[test]
    fn other_versions_and_bad_ids_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = open(&tmp);
        std::fs::write(tmp.path().join("state/layout"), b"\0\0\0\x09junk").unwrap();
        let err = dir.load_layout().unwrap_err().to_string();
        assert!(err.contains("format version 9"), "{err}");
        std::fs::write(tmp.path().join("state/layout"), b"\0").unwrap();
        assert!(dir.load_layout().is_err());
        dir.set_aside_layout();
        assert_eq!(dir.load_layout().unwrap(), None);
        assert!(tmp.path().join("state/layout.unreadable").exists());
        assert!(dir.load_pane("../layout").is_err());
        assert!(
            dir.save_pane(
                "1/2",
                &SavedPane {
                    cols: 1,
                    rows: 1,
                    cwd: None,
                    resume: None,
                    exited: None,
                    exited_at: None,
                    screen: vec![],
                }
            )
            .is_err()
        );
    }

    #[test]
    fn symlinked_state_dir_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), tmp.path().join("state")).unwrap();
        assert!(StateDir::open(File::open(tmp.path()).unwrap()).is_err());
    }
}

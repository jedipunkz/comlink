//! End-to-end over a real OpenSSH server.
//!
//! Requires `sshd` and `ssh-keygen` (package `openssh-server`). Ignored by
//! default; run with `cargo test -- --include-ignored`.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use comlink_core::proto::ResumeMode;
use comlink_core::session::{self, SessionConfig, SessionEvent};
use comlink_core::ssh::{KnownHostsFile, SshAuth, SshConfig, SshError, UnknownHostPolicy};
use comlink_core::{Connection, Endpoint, Error};
use common::{DaemonReaper, agent_bin, wait_for};

const SSHD_CANDIDATES: &[&str] = &["/usr/sbin/sshd", "/usr/local/sbin/sshd", "/sbin/sshd"];

// Field order matters: the reaper must run before `dir` (which holds the
// daemon's lock file with its PID) is deleted.
struct Sshd {
    _reaper: DaemonReaper,
    _child: tokio::process::Child,
    dir: tempfile::TempDir,
    port: u16,
}

fn keygen(path: &Path) {
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "comlink-test", "-f"])
        .arg(path)
        .status()
        .expect("ssh-keygen not found (install openssh-client)");
    assert!(st.success());
}

fn current_user() -> String {
    nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .unwrap()
        .expect("current user has no passwd entry")
        .name
}

impl Sshd {
    async fn start() -> Sshd {
        let sshd = SSHD_CANDIDATES
            .iter()
            .find(|p| Path::new(p).exists())
            .expect("sshd not found (install openssh-server)");
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        keygen(&d.join("host_key"));
        keygen(&d.join("client_key"));
        std::fs::copy(d.join("client_key.pub"), d.join("authorized_keys")).unwrap();

        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\nPidFile {d}/sshd.pid\n\
             AuthorizedKeysFile {d}/authorized_keys\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\n\
             StrictModes no\nPermitRootLogin prohibit-password\nLogLevel ERROR\n",
            d = d.display()
        );
        std::fs::write(d.join("sshd_config"), config).unwrap();
        let mut child = tokio::process::Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(d.join("sshd_config"))
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut up = false;
        for _ in 0..100 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("sshd exited early ({status}); see its stderr above");
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                up = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(up, "sshd did not start listening on port {port}");
        let reaper = DaemonReaper(d.join("rt"));
        Sshd {
            _reaper: reaper,
            _child: child,
            dir,
            port,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self, key: &str, unknown: UnknownHostPolicy) -> SshConfig {
        SshConfig {
            host: "127.0.0.1".into(),
            port: self.port,
            user: current_user(),
            auth: vec![SshAuth::KeyFile {
                path: self.path(key),
                passphrase: None,
            }],
            agent_command: format!(
                "{} bridge --runtime-dir {}",
                agent_bin().display(),
                self.path("rt").display()
            ),
            host_keys: Arc::new(KnownHostsFile {
                path: self.path("known_hosts"),
            }),
            unknown_host: unknown,
        }
    }
}

fn accept_all() -> UnknownHostPolicy {
    UnknownHostPolicy::Ask(Arc::new(|_| true))
}

#[tokio::test]
#[ignore = "requires sshd; run with --include-ignored"]
async fn session_over_ssh_with_tofu_and_resume() {
    let sshd = Sshd::start().await;

    // Unknown host + Reject: refused, nothing learned.
    let ep = Endpoint::Ssh(Arc::new(
        sshd.config("client_key", UnknownHostPolicy::Reject),
    ));
    let err = Connection::connect(&ep, "test")
        .await
        .err()
        .expect("must fail");
    assert!(
        matches!(err, Error::Ssh(SshError::HostKeyUnknown { .. })),
        "{err}"
    );
    assert!(err.is_fatal());

    // Accept on first use: key is stored.
    let ep = Endpoint::Ssh(Arc::new(sshd.config("client_key", accept_all())));
    let mut c = Connection::connect(&ep, "test").await.unwrap();
    let id = c
        .create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id;
    c.close().await;
    assert!(sshd.path("known_hosts").exists());

    // Known host: Reject policy now succeeds. Full session through SSH.
    let ep = Endpoint::Ssh(Arc::new(
        sshd.config("client_key", UnknownHostPolicy::Reject),
    ));
    let (h, mut rx) = session::spawn(SessionConfig {
        endpoint: ep,
        client_name: "test".into(),
        session_id: id,
        cols: 80,
        rows: 24,
    });
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Connected { .. })).await;
    h.input(b"echo over_ssh_$((5*5))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("over_ssh_25")).await;

    // New SSH connection, incremental resume.
    h.reconnect_now();
    wait_for(&mut rx, |e, _| {
        matches!(
            e,
            SessionEvent::Connected {
                mode: ResumeMode::Incremental
            }
        )
    })
    .await;
    h.detach();
}

#[tokio::test]
#[ignore = "requires sshd; run with --include-ignored"]
async fn changed_host_key_is_refused() {
    let sshd = Sshd::start().await;
    // Record a different key for this host:port.
    keygen(&sshd.path("other_key"));
    let other = std::fs::read_to_string(sshd.path("other_key.pub")).unwrap();
    let mut parts = other.split_whitespace();
    let line = format!(
        "[127.0.0.1]:{} {} {}\n",
        sshd.port,
        parts.next().unwrap(),
        parts.next().unwrap()
    );
    std::fs::write(sshd.path("known_hosts"), line).unwrap();

    let ep = Endpoint::Ssh(Arc::new(sshd.config("client_key", accept_all())));
    let err = Connection::connect(&ep, "test")
        .await
        .err()
        .expect("must fail");
    assert!(
        matches!(err, Error::Ssh(SshError::HostKeyChanged { .. })),
        "{err}"
    );
    assert!(err.is_fatal());
}

#[tokio::test]
#[ignore = "requires sshd; run with --include-ignored"]
async fn unauthorized_key_is_rejected_and_fatal_for_session() {
    let sshd = Sshd::start().await;
    keygen(&sshd.path("stranger_key"));
    let ep = Endpoint::Ssh(Arc::new(sshd.config("stranger_key", accept_all())));
    let err = Connection::connect(&ep, "test")
        .await
        .err()
        .expect("must fail");
    assert!(
        matches!(err, Error::Ssh(SshError::AuthFailed { .. })),
        "{err}"
    );

    // The reconnecting driver gives up instead of retrying forever.
    let (_h, mut rx) = session::spawn(SessionConfig {
        endpoint: ep,
        client_name: "test".into(),
        session_id: "1".into(),
        cols: 80,
        rows: 24,
    });
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Fatal(_))).await;
}

#[tokio::test]
#[ignore = "requires sshd; run with --include-ignored"]
async fn missing_agent_binary_is_reported() {
    let sshd = Sshd::start().await;
    let mut cfg = sshd.config("client_key", accept_all());
    cfg.agent_command = "/nonexistent/comlink-agent bridge".into();
    let err = Connection::connect(&Endpoint::Ssh(Arc::new(cfg)), "test")
        .await
        .err()
        .expect("must fail");
    assert!(matches!(err, Error::ClosedDuringHandshake { .. }), "{err}");
    assert!(err.to_string().contains("/nonexistent/comlink-agent"));
}

/// A host key question answered after the connect timeout still connects
/// (#66): the time the user takes is not counted.
#[tokio::test]
#[ignore = "requires sshd; run with --include-ignored"]
async fn slow_host_key_answer_is_not_cut_off() {
    let sshd = Sshd::start().await;
    let slow = UnknownHostPolicy::Ask(Arc::new(|_| {
        std::thread::sleep(comlink_core::host::CONNECT_TIMEOUT + Duration::from_secs(2));
        true
    }));
    let ep = Endpoint::Ssh(Arc::new(sshd.config("client_key", slow)));
    let (host, _events) = comlink_core::HostClient::spawn(comlink_core::HostConfig {
        endpoint: ep,
        client_name: "test".into(),
    });
    let sessions = tokio::time::timeout(Duration::from_secs(30), host.list_sessions())
        .await
        .expect("connected after the slow answer")
        .unwrap();
    assert!(sessions.is_empty());
    assert!(sshd.path("known_hosts").exists());
}

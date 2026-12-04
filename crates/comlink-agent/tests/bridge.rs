//! `comlink-agent bridge` as a real process: auto-starts the daemon, relays
//! the protocol, and sessions outlive bridge processes.

mod common;

use comlink_core::proto::ResumeMode;
use comlink_core::session::{self, SessionConfig, SessionEvent};
use comlink_core::{Connection, Endpoint};
use common::{DaemonReaper, agent_bin, daemon_pid, wait_for};

#[tokio::test]
async fn bridge_starts_daemon_and_sessions_outlive_bridges() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let endpoint = Endpoint::Command(vec![
        agent_bin().display().to_string(),
        "bridge".into(),
        "--runtime-dir".into(),
        rt.display().to_string(),
    ]);

    // First bridge: daemon is not running yet and gets started.
    let mut c = Connection::connect(&endpoint, "test").await.unwrap();
    let id = c
        .create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id;
    c.close().await;
    let pid = daemon_pid(&rt).expect("daemon pid recorded");

    // Second bridge process, same daemon, same session.
    let (h, mut rx) = session::spawn(SessionConfig {
        endpoint: endpoint.clone(),
        client_name: "test".into(),
        session_id: id.clone(),
        cols: 80,
        rows: 24,
    });
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Connected { .. })).await;
    h.input(b"echo via_bridge_$((3*3))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("via_bridge_9")).await;

    // Reconnect spawns a third bridge; resume is incremental.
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
    assert_eq!(daemon_pid(&rt), Some(pid), "daemon must not be restarted");
    h.detach();
}

#[tokio::test]
async fn daemon_refuses_second_instance() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let mut first = tokio::process::Command::new(agent_bin())
        .args(["daemon", "--runtime-dir"])
        .arg(&rt)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Wait for the socket.
    for _ in 0..100 {
        if rt.join("daemon.sock").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let out = tokio::process::Command::new(agent_bin())
        .args(["daemon", "--runtime-dir"])
        .arg(&rt)
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another comlink-agent daemon is running"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    first.kill().await.unwrap();
}

/// The runtime directory vanishes under a running daemon (logind removing
/// `$XDG_RUNTIME_DIR`, a tmp cleaner): the daemon re-creates its socket and
/// lock, and the next bridge reaches the same daemon and its sessions
/// instead of starting a second daemon (#5).
#[tokio::test]
async fn daemon_recreates_removed_runtime_dir() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let mut daemon = tokio::process::Command::new(agent_bin())
        .args(["daemon", "--watchdog-ms", "200", "--runtime-dir"])
        .arg(&rt)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let sock = rt.join("daemon.sock");
    wait_until(|| sock.exists()).await;

    let endpoint = Endpoint::Command(vec![
        agent_bin().display().to_string(),
        "bridge".into(),
        "--runtime-dir".into(),
        rt.display().to_string(),
    ]);
    let mut c = Connection::connect(&endpoint, "test").await.unwrap();
    let id = c
        .create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id;
    c.close().await;

    std::fs::remove_dir_all(&rt).unwrap();
    wait_until(|| sock.exists() && daemon_pid(&rt).is_some()).await;
    assert_eq!(daemon_pid(&rt), Some(daemon.id().unwrap() as i32));

    let mut c = Connection::connect(&endpoint, "test").await.unwrap();
    let sessions = c.list_sessions().await.unwrap();
    assert!(sessions.iter().any(|s| s.id == id), "{sessions:?}");
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon must keep running"
    );
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    tokio::time::timeout(common::WAIT, async {
        while !cond() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("condition not reached");
}

/// A daemon auto-started by a bridge must not inherit the SSH connection's
/// environment, and sessions never see connection-bound variables (#6).
#[tokio::test]
async fn ssh_connection_environment_does_not_leak_into_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let endpoint = Endpoint::Command(vec![
        "/usr/bin/env".into(),
        "SSH_AUTH_SOCK=/tmp/forwarded-agent".into(),
        "SSH_CONNECTION=10.0.0.1 1 10.0.0.2 22".into(),
        "COMLINK_TEST_SECRET=hunter2".into(),
        agent_bin().display().to_string(),
        "bridge".into(),
        "--runtime-dir".into(),
        rt.display().to_string(),
    ]);
    let mut c = Connection::connect(&endpoint, "test").await.unwrap();
    let script = "echo \"A=${SSH_AUTH_SOCK-unset} C=${SSH_CONNECTION-unset} S=${COMLINK_TEST_SECRET-unset}\"; sleep 30";
    let id = c
        .create_session(
            None,
            200,
            24,
            Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
        )
        .await
        .unwrap()
        .id;
    c.close().await;

    let (h, mut rx) = session::spawn(SessionConfig {
        endpoint,
        client_name: "test".into(),
        session_id: id,
        cols: 200,
        rows: 24,
    });
    let text = wait_for(&mut rx, |_, t| t.contains("S=")).await;
    assert!(
        text.contains("A=unset C=unset S=unset"),
        "session saw connection environment: {text:?}"
    );
    h.detach();

    let pid = daemon_pid(&rt).unwrap();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    let environ = String::from_utf8_lossy(&environ);
    assert!(!environ.contains("SSH_AUTH_SOCK"), "{environ}");
    assert!(!environ.contains("COMLINK_TEST_SECRET"), "{environ}");
    if let Some(home) = std::env::var_os("HOME") {
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
        assert_eq!(cwd, std::path::PathBuf::from(home));
    }
}

/// A daemon started by hand from an SSH login still keeps the agent socket
/// out of sessions.
#[tokio::test]
async fn manually_started_daemon_strips_connection_variables() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let _daemon = tokio::process::Command::new(agent_bin())
        .args(["daemon", "--runtime-dir"])
        .arg(&rt)
        .env("SSH_AUTH_SOCK", "/tmp/forwarded-agent")
        .env("KEEP_ME", "yes")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let sock = rt.join("daemon.sock");
    wait_until(|| sock.exists()).await;
    let endpoint = Endpoint::Unix(sock);
    let mut c = Connection::connect(&endpoint, "test").await.unwrap();
    let script = "echo \"A=${SSH_AUTH_SOCK-unset} K=${KEEP_ME-unset}\"; sleep 30";
    let id = c
        .create_session(
            None,
            200,
            24,
            Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
        )
        .await
        .unwrap()
        .id;
    let (h, mut rx) = session::spawn(SessionConfig {
        endpoint,
        client_name: "test".into(),
        session_id: id,
        cols: 200,
        rows: 24,
    });
    let text = wait_for(&mut rx, |_, t| t.contains("K=")).await;
    assert!(text.contains("A=unset K=yes"), "{text:?}");
    h.detach();
}

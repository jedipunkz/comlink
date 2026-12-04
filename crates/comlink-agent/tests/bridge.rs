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

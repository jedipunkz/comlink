//! A stopped daemon's sessions come back with the next daemon (DESIGN.md
//! §5.6): windows, panes, screens, working directories, exit codes and
//! resume commands.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use comlink_core::proto::{ResumeMode, SessionInfo, SplitDirection};
use comlink_core::session::SessionEvent;
use comlink_core::{Endpoint, HostClient, HostConfig, HostEvent, TerminalMode};
use common::{DaemonReaper, agent_bin, wait_for};
use tokio::process::{Child, Command};

async fn start_daemon(rt: &Path, extra: &[&str]) -> (Child, HostClient) {
    let child = Command::new(agent_bin())
        .args(["daemon", "--shell", "/bin/sh", "--runtime-dir"])
        .arg(rt)
        .args(extra)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let sock = rt.join("daemon.sock");
    for _ in 0..200 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (host, mut events) = HostClient::spawn(HostConfig {
        endpoint: Endpoint::Unix(sock),
        client_name: "test".into(),
    });
    assert!(matches!(events.recv().await, Some(HostEvent::Connected(_))));
    (child, host)
}

async fn stop_daemon(mut child: Child) {
    let pid = nix::unistd::Pid::from_raw(child.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("daemon did not stop")
        .unwrap();
    assert!(status.success(), "{status}");
}

/// Screen text of a pane, from a fresh attach.
async fn screen(host: &HostClient, session: &str, pane: &str, until: &str) -> String {
    let (_s, mut rx) = host.attach_pane(session, Some(pane.into()), 80, 24, TerminalMode::Raw);
    wait_for(&mut rx, |_, t| t.contains(until)).await
}

async fn run_in(host: &HostClient, session: &str, pane: &str, input: &str, until: &str) {
    let (s, mut rx) = host.attach_pane(session, Some(pane.into()), 80, 24, TerminalMode::Raw);
    s.input(input.as_bytes().to_vec());
    wait_for(&mut rx, |_, t| t.contains(until)).await;
}

async fn only_session(host: &HostClient) -> SessionInfo {
    let mut list = host.list_sessions().await.unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    list.remove(0)
}

#[tokio::test]
async fn sessions_are_restored_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let work = dir.path().join("work dir");
    std::fs::create_dir(&work).unwrap();
    let _reaper = DaemonReaper(rt.clone());

    let (daemon, host) = start_daemon(&rt, &[]).await;
    let s = host
        .create_session(Some("proj".into()), 80, 24, None)
        .await
        .unwrap();
    let shell_pane = s.panes[0].id.clone();
    run_in(
        &host,
        &s.id,
        &shell_pane,
        &format!("cd '{}' && echo marker_$((20+1))\n", work.display()),
        "marker_21",
    )
    .await;
    // A program that asks to be resumed with another command.
    let (_, resumed_pane) = host
        .split_pane(&shell_pane, SplitDirection::Right, 40, 24, None)
        .await
        .unwrap();
    run_in(
        &host,
        &s.id,
        &resumed_pane,
        &format!(
            "'{}' resume-exec --resume 'echo resumed_$((6*7))' -- /bin/sh\necho started_$((1+2))\n",
            agent_bin().display()
        ),
        "started_3",
    )
    .await;
    // A pane whose program has exited.
    let (before, exited_pane) = host
        .create_window(
            &s.id,
            Some("done".into()),
            80,
            24,
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo bye; exit 3".into(),
            ]),
        )
        .await
        .unwrap();
    let (_e, mut rx) =
        host.attach_pane(&s.id, Some(exited_pane.clone()), 80, 24, TerminalMode::Raw);
    wait_for(&mut rx, |e, _| {
        matches!(e, SessionEvent::Exited { exit_code: Some(3) })
    })
    .await;
    // Kept attached across the restart.
    let (kept, mut kept_rx) =
        host.attach_pane(&s.id, Some(shell_pane.clone()), 80, 24, TerminalMode::Raw);
    wait_for(&mut kept_rx, |e, _| {
        matches!(e, SessionEvent::Connected { .. })
    })
    .await;

    stop_daemon(daemon).await;
    assert!(rt.join("state/layout").exists());

    let (_daemon, host2) = start_daemon(&rt, &[]).await;
    let after = only_session(&host2).await;
    assert_eq!(after.id, s.id);
    assert_eq!(after.name.as_deref(), Some("proj"));
    assert_eq!(after.windows, before.windows);
    assert_eq!(after.active_window, before.active_window);
    let ids = |s: &SessionInfo| s.panes.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&after), ids(&before));
    let exited = after.pane(&exited_pane).unwrap();
    assert_eq!(exited.exited.as_ref().unwrap().exit_code, Some(3));
    assert!(after.pane(&shell_pane).unwrap().exited.is_none());

    // The screen is back, followed by a new shell.
    let text = screen(&host2, &s.id, &shell_pane, "-- restored --").await;
    assert!(text.contains("marker_21"), "{text}");
    if cfg!(target_os = "linux") {
        run_in(&host2, &s.id, &shell_pane, "pwd\n", "work dir").await;
    }
    // The resume command ran, and left a shell behind.
    screen(&host2, &s.id, &resumed_pane, "resumed_42").await;
    run_in(
        &host2,
        &s.id,
        &resumed_pane,
        "echo shell_$((2+2))\n",
        "shell_4",
    )
    .await;
    screen(&host2, &s.id, &exited_pane, "bye").await;

    // The client that stayed attached is back on the same pane, with a
    // snapshot (offsets of the old PTY do not apply).
    wait_for(&mut kept_rx, |e, _| {
        matches!(
            e,
            SessionEvent::Connected {
                mode: ResumeMode::Snapshot
            }
        )
    })
    .await;
    kept.input(b"echo kept_$((3+3))\n".to_vec());
    wait_for(&mut kept_rx, |_, t| t.contains("kept_6")).await;

    // New IDs do not reuse old ones.
    let (_, new_pane) = host2
        .create_window(&s.id, None, 80, 24, None)
        .await
        .unwrap();
    let max_old = ids(&before)
        .iter()
        .map(|p| p.parse::<u64>().unwrap())
        .max()
        .unwrap();
    assert!(new_pane.parse::<u64>().unwrap() > max_old);
}

#[tokio::test]
async fn no_restore_neither_saves_nor_restores() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let (daemon, host) = start_daemon(&rt, &["--no-restore"]).await;
    host.create_session(None, 80, 24, None).await.unwrap();
    stop_daemon(daemon).await;
    assert!(!rt.join("state").exists());
    let (_daemon, host2) = start_daemon(&rt, &[]).await;
    assert!(host2.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn unreadable_state_is_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let rt: PathBuf = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let (daemon, host) = start_daemon(&rt, &[]).await;
    host.create_session(None, 80, 24, None).await.unwrap();
    stop_daemon(daemon).await;
    std::fs::write(rt.join("state/layout"), b"\0\0\0\x63garbage").unwrap();
    let (_daemon, host2) = start_daemon(&rt, &[]).await;
    assert!(host2.list_sessions().await.unwrap().is_empty());
    assert!(rt.join("state/layout.unreadable").exists());
}

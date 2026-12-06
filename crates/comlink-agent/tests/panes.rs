//! Windows and split panes: each pane is its own PTY, addressed by ID.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use comlink_agent::{SessionConfig as AgentConfig, SessionManager, serve};
use comlink_core::proto::{ErrorCode, Layout, SessionInfo, SplitDirection};
use comlink_core::session::SessionEvent;
use comlink_core::{Endpoint, Error, HostClient, HostConfig, TerminalMode};
use common::wait_for;

async fn start_agent(max_panes: usize) -> (HostClient, tempfile::TempDir) {
    let manager = Arc::new(SessionManager::new(AgentConfig {
        shell: PathBuf::from("/bin/sh"),
        scrollback_bytes: 1 << 20,
        snapshot_scrollback_lines: 100,
        max_panes,
    }));
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(serve(listener, manager));
    let (host, _events) = HostClient::spawn(HostConfig {
        endpoint: Endpoint::Unix(sock),
        client_name: "test".into(),
    });
    (host, dir)
}

fn sh() -> Option<Vec<String>> {
    Some(vec!["/bin/sh".into()])
}

async fn echo_in(host: &HostClient, session: &str, pane: &str, word: &str) {
    let (s, mut rx) = host.attach_pane(session, Some(pane.to_string()), 80, 24, TerminalMode::Raw);
    s.input(format!("echo {word}_$((1+1))\n").into_bytes());
    wait_for(&mut rx, |_, t| t.contains(&format!("{word}_2"))).await;
}

async fn session(host: &HostClient, id: &str) -> SessionInfo {
    host.list_sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .expect("session listed")
}

#[tokio::test]
async fn windows_and_splits_are_separate_ptys() {
    let (host, _dir) = start_agent(8).await;
    let s = host.create_session(None, 80, 24, sh()).await.unwrap();
    assert_eq!((s.windows.len(), s.panes.len()), (1, 1));
    let first = s.panes[0].id.clone();
    assert_eq!(s.active_pane(), Some(&first));

    let (s2, right) = host
        .split_pane(&first, SplitDirection::Right, 40, 24, sh())
        .await
        .unwrap();
    assert_eq!(
        s2.windows[0].layout,
        Layout::Split {
            direction: SplitDirection::Right,
            children: vec![Layout::Pane(first.clone()), Layout::Pane(right.clone())],
        }
    );
    // The new pane is active.
    assert_eq!(s2.active_pane(), Some(&right));

    let (s3, other) = host
        .create_window(&s.id, Some("logs".into()), 80, 24, sh())
        .await
        .unwrap();
    assert_eq!(s3.windows.len(), 2);
    assert_eq!(s3.windows[1].name.as_deref(), Some("logs"));
    assert_eq!(s3.active_window, s3.windows[1].id);
    assert_eq!(s3.panes.len(), 3);
    assert!(s3.panes.iter().all(|p| p.exited.is_none()));

    // Input goes to the pane it is sent to.
    echo_in(&host, &s.id, &first, "left").await;
    echo_in(&host, &s.id, &right, "right").await;
    echo_in(&host, &s.id, &other, "other").await;
    let (_a, mut rx) = host.attach_pane(&s.id, Some(right.clone()), 40, 24, TerminalMode::Raw);
    let screen = wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Reset(_))).await;
    assert!(
        screen.contains("right_2") && !screen.contains("left_2"),
        "{screen}"
    );

    // Attaching without a pane gets the active one.
    host.select_pane(&first).await.unwrap();
    assert_eq!(session(&host, &s.id).await.active_pane(), Some(&first));
    let (_b, mut rx) = host.attach(&s.id, 80, 24, TerminalMode::Raw);
    let screen = wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Reset(_))).await;
    assert!(screen.contains("left_2"), "{screen}");

    // Killing a pane collapses the split; the last pane of a window takes
    // the window with it.
    host.kill_pane(&right).await.unwrap();
    let s4 = session(&host, &s.id).await;
    assert_eq!(s4.windows[0].layout, Layout::Pane(first.clone()));
    host.kill_pane(&other).await.unwrap();
    let s5 = session(&host, &s.id).await;
    assert_eq!(s5.windows.len(), 1);
    assert_eq!(s5.active_window, s5.windows[0].id);

    // The last pane takes the session.
    host.kill_pane(&first).await.unwrap();
    assert!(host.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn pane_exit_and_session_exit() {
    let (host, _dir) = start_agent(8).await;
    let s = host
        .create_session(
            None,
            80,
            24,
            Some(vec!["/bin/sh".into(), "-c".into(), "exit 3".into()]),
        )
        .await
        .unwrap();
    let pane = s.panes[0].id.clone();
    let (_split, other) = host
        .split_pane(&pane, SplitDirection::Down, 80, 12, sh())
        .await
        .unwrap();
    let (_a, mut rx) = host.attach_pane(&s.id, Some(pane.clone()), 80, 24, TerminalMode::Raw);
    wait_for(&mut rx, |e, _| {
        matches!(e, SessionEvent::Exited { exit_code: Some(3) })
    })
    .await;
    // One pane exited: the session still runs, the pane stays listed.
    let info = session(&host, &s.id).await;
    assert!(info.exited.is_none());
    assert!(info.pane(&pane).unwrap().exited.is_some());
    // All exited: the session has exited, with the last exit.
    let (o, mut rx) = host.attach_pane(&s.id, Some(other), 80, 12, TerminalMode::Raw);
    o.input(b"exit 5\n".to_vec());
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Exited { .. })).await;
    let info = session(&host, &s.id).await;
    assert_eq!(info.exited.unwrap().exit_code, Some(5));
    host.kill_session(&s.id).await.unwrap();
    assert!(host.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn errors_name_the_missing_pane_and_the_limit() {
    let (host, _dir) = start_agent(2).await;
    let s = host.create_session(None, 80, 24, sh()).await.unwrap();
    let code = |e: Error| match e {
        Error::Agent { code, .. } => code,
        other => panic!("unexpected {other:?}"),
    };
    let e = host
        .split_pane("999", SplitDirection::Right, 80, 24, sh())
        .await
        .unwrap_err();
    assert_eq!(code(e), ErrorCode::PaneNotFound);
    let e = host
        .create_window("999", None, 80, 24, sh())
        .await
        .unwrap_err();
    assert_eq!(code(e), ErrorCode::SessionNotFound);
    host.create_window(&s.id, None, 80, 24, sh()).await.unwrap();
    let e = host
        .create_window(&s.id, None, 80, 24, sh())
        .await
        .unwrap_err();
    assert_eq!(code(e), ErrorCode::TooManyPanes);
    // A pane of another session is not attached through this one.
    let (_x, mut rx) = host.attach_pane(
        "999",
        Some(s.panes[0].id.clone()),
        80,
        24,
        TerminalMode::Raw,
    );
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Fatal(_))).await;
}

#[tokio::test]
async fn terminal_queries_are_answered_on_the_programs_input() {
    let (host, _dir) = start_agent(2).await;
    let s = host.create_session(None, 80, 24, sh()).await.unwrap();
    let (p, mut rx) = host.attach(&s.id, 80, 24, TerminalMode::Raw);
    // The answer arrives as typed input; the shell's line editor shows
    // its printable tail.
    p.input(b"printf '\\033[c'\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("62;22c")).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pane_commands_name_the_foreground_program() {
    let (host, _dir) = start_agent(8).await;
    let s = host.create_session(None, 80, 24, sh()).await.unwrap();
    let pane = s.panes[0].id.clone();
    let panes = host.pane_commands(&s.id).await.unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].pane_id, pane);
    assert_eq!(panes[0].command.as_deref(), Some("sh"));

    // The shell replaces itself with another program.
    let (stream, _rx) = host.attach_pane(&s.id, Some(pane.clone()), 80, 24, TerminalMode::Raw);
    stream.input(b"exec sleep 30\n".to_vec());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let panes = host.pane_commands(&s.id).await.unwrap();
        if panes[0].command.as_deref() == Some("sleep") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {:?}",
            panes[0].command
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let err = host.pane_commands("999").await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::Agent {
                code: ErrorCode::SessionNotFound,
                ..
            }
        ),
        "{err:?}"
    );
}

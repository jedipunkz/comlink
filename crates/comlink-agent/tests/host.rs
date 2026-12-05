//! `HostClient`: several sessions and requests share one connection, which
//! is re-established once for all of them.

mod common;

use std::path::Path;

use comlink_core::proto::ResumeMode;
use comlink_core::session::SessionEvent;
use comlink_core::{Endpoint, HostClient, HostConfig, HostEvent, TerminalMode};
use common::{DaemonReaper, agent_bin, wait_for};

/// A bridge endpoint that appends a line to `count` per connection.
fn counting_endpoint(rt: &Path, count: &Path) -> Endpoint {
    Endpoint::Command(vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "echo x >> '{}'; exec '{}' bridge --runtime-dir '{}'",
            count.display(),
            agent_bin().display(),
            rt.display()
        ),
    ])
}

fn connections(count: &Path) -> usize {
    std::fs::read_to_string(count)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

async fn connected(events: &mut tokio::sync::mpsc::UnboundedReceiver<HostEvent>) {
    match events.recv().await {
        Some(HostEvent::Connected(info)) => assert!(info.limits.max_input > 0),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn sessions_share_one_connection_across_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let count = dir.path().join("count");
    let _reaper = DaemonReaper(rt.clone());
    let (host, mut host_events) = HostClient::spawn(HostConfig {
        endpoint: counting_endpoint(&rt, &count),
        client_name: "test".into(),
    });
    connected(&mut host_events).await;

    let sh = Some(vec!["/bin/sh".into()]);
    let a = host
        .create_session(None, 80, 24, sh.clone())
        .await
        .unwrap()
        .id;
    let b = host.create_session(None, 80, 24, sh).await.unwrap().id;
    let (sa, mut ea) = host.attach(a.clone(), 80, 24, TerminalMode::Emulated);
    let (sb, mut eb) = host.attach(b.clone(), 80, 24, TerminalMode::Raw);
    assert!(sb.terminal().is_none());
    wait_for(&mut ea, |e, _| matches!(e, SessionEvent::Connected { .. })).await;
    wait_for(&mut eb, |e, _| matches!(e, SessionEvent::Connected { .. })).await;
    sa.input(b"echo in_a_$((1+1))\n".to_vec());
    sb.input(b"echo in_b_$((2+2))\n".to_vec());
    wait_for(&mut ea, |_, t| t.contains("in_a_2")).await;
    wait_for(&mut eb, |_, t| t.contains("in_b_4")).await;
    // Requests share the connection with attached streams.
    let list = host.list_sessions().await.unwrap();
    assert_eq!(list.iter().map(|s| s.attached_clients).sum::<u32>(), 2);
    assert_eq!(connections(&count), 1);

    // One reconnect for the whole host; both streams resume incrementally.
    host.reconnect_now();
    for ev in [&mut ea, &mut eb] {
        wait_for(ev, |e, _| {
            matches!(
                e,
                SessionEvent::Connected {
                    mode: ResumeMode::Incremental
                }
            )
        })
        .await;
    }
    connected(&mut host_events).await;
    assert_eq!(connections(&count), 2);
    sb.input(b"echo again_$((3+3))\n".to_vec());
    wait_for(&mut eb, |_, t| t.contains("again_6")).await;

    let screen = sa.terminal().unwrap().lock().unwrap().screen().contents();
    assert!(screen.contains("in_a_2"), "{screen}");

    // Detaching one stream leaves the other attached.
    sa.detach();
    assert!(
        wait_for_end(&mut ea).await,
        "event stream ends after detach"
    );
    sb.input(b"echo still_$((4+4))\n".to_vec());
    wait_for(&mut eb, |_, t| t.contains("still_8")).await;

    // Killing a session ends its stream with Exited.
    host.kill_session(&b).await.unwrap();
    wait_for(&mut eb, |e, _| matches!(e, SessionEvent::Exited { .. })).await;
}

async fn wait_for_end(rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionEvent>) -> bool {
    tokio::time::timeout(common::WAIT, async { while rx.recv().await.is_some() {} })
        .await
        .is_ok()
}

#[tokio::test]
async fn requests_wait_while_offline() {
    let dir = tempfile::tempdir().unwrap();
    // Nothing listens here: the host keeps retrying and reports it.
    let (host, mut events) = HostClient::spawn(HostConfig {
        endpoint: Endpoint::Unix(dir.path().join("none.sock")),
        client_name: "test".into(),
    });
    assert!(matches!(
        events.recv().await,
        Some(HostEvent::Disconnected { .. })
    ));
    let pending = tokio::spawn({
        let host = host.clone();
        async move { host.list_sessions().await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!pending.is_finished(), "request must wait while offline");
    pending.abort();
}

#[tokio::test]
async fn fatal_handshake_error_fails_requests_and_streams() {
    use comlink_core::proto::frame::{read_frame, write_frame};
    use comlink_core::proto::{ErrorBody, ErrorCode, ServerMsg, encode};

    // A fake agent that refuses every client's protocol version.
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let _ = read_frame(&mut s).await;
            let reply = ServerMsg::Error(ErrorBody::new(ErrorCode::VersionMismatch, "too old"));
            let _ = write_frame(&mut s, &encode(&reply).unwrap()).await;
        }
    });

    let (host, mut events) = HostClient::spawn(HostConfig {
        endpoint: Endpoint::Unix(sock),
        client_name: "test".into(),
    });
    let (_stream, mut stream_events) = host.attach("1", 80, 24, TerminalMode::Raw);
    let err = host.list_sessions().await.unwrap_err();
    assert!(err.is_fatal(), "{err}");
    assert!(err.to_string().contains("too old"), "{err}");
    assert!(matches!(events.recv().await, Some(HostEvent::Fatal(_))));
    wait_for(&mut stream_events, |e, _| {
        matches!(e, SessionEvent::Fatal(_))
    })
    .await;
}

#[tokio::test]
async fn pause_disconnects_until_resume_and_streams_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let count = dir.path().join("count");
    let _reaper = DaemonReaper(rt.clone());
    let (host, mut host_events) = HostClient::spawn(HostConfig {
        endpoint: counting_endpoint(&rt, &count),
        client_name: "test".into(),
    });
    connected(&mut host_events).await;
    let id = host
        .create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id;
    let (s, mut ev) = host.attach(id.clone(), 80, 24, TerminalMode::Emulated);
    wait_for(&mut ev, |e, _| matches!(e, SessionEvent::Connected { .. })).await;

    // Paused: the client disconnects (the agent sees no attached client)
    // and does not reconnect, even when asked to.
    host.pause();
    host.reconnect_now();
    let (observer, mut observer_events) = HostClient::spawn(HostConfig {
        endpoint: counting_endpoint(&rt, &dir.path().join("observer")),
        client_name: "observer".into(),
    });
    connected(&mut observer_events).await;
    let attached = || async {
        let list = observer.list_sessions().await.unwrap();
        list.iter().find(|i| i.id == id).unwrap().attached_clients
    };
    let deadline = tokio::time::Instant::now() + common::WAIT;
    while attached().await != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "still attached while paused"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(connections(&count), 1, "no reconnect while paused");
    assert_eq!(attached().await, 0);

    // Typed while paused: buffered and sent after the resume.
    s.input(b"echo paused_$((5+5))\n".to_vec());
    host.resume();
    wait_for(&mut ev, |e, _| {
        matches!(
            e,
            SessionEvent::Connected {
                mode: ResumeMode::Incremental
            }
        )
    })
    .await;
    wait_for(&mut ev, |_, t| t.contains("paused_10")).await;
    assert_eq!(connections(&count), 2);
    assert_eq!(attached().await, 1);
}

#[tokio::test]
async fn sessions_can_be_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let _reaper = DaemonReaper(rt.clone());
    let (host, mut host_events) = HostClient::spawn(HostConfig {
        endpoint: counting_endpoint(&rt, &dir.path().join("count")),
        client_name: "test".into(),
    });
    connected(&mut host_events).await;
    let id = host
        .create_session(Some("old".into()), 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id;

    // Stored normalized: control characters removed, trimmed.
    let renamed = host
        .rename_session(&id, Some("  new\x1b[31m name ".into()))
        .await
        .unwrap();
    assert_eq!(renamed.name.as_deref(), Some("new[31m name"));
    let list = host.list_sessions().await.unwrap();
    let listed = list.iter().find(|s| s.id == id).unwrap();
    assert_eq!(listed.name.as_deref(), Some("new[31m name"));

    // Blank removes the name.
    let cleared = host.rename_session(&id, Some("   ".into())).await.unwrap();
    assert_eq!(cleared.name, None);

    let err = host
        .rename_session("no-such-session", Some("x".into()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("SessionNotFound"), "{err}");
}

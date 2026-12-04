//! End-to-end tests: in-process agent + client core over a Unix socket and
//! real PTYs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use comlink_agent::{SessionConfig as AgentConfig, SessionManager, serve};
use comlink_core::proto::{ClientMsg, ResumeMode, ServerMsg};
use comlink_core::session::{self, SessionConfig, SessionEvent};
use comlink_core::{Connection, Endpoint};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

struct Agent {
    endpoint: Endpoint,
    _dir: tempfile::TempDir,
}

async fn start_agent(scrollback_bytes: usize) -> Agent {
    let manager = Arc::new(SessionManager::new(AgentConfig {
        shell: PathBuf::from("/bin/sh"),
        scrollback_bytes,
        snapshot_scrollback_lines: 100,
        max_sessions: 4,
    }));
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(serve(listener, manager));
    Agent {
        endpoint: Endpoint::Unix(sock),
        _dir: dir,
    }
}

async fn new_session(ep: &Endpoint) -> String {
    let mut c = Connection::connect(ep, "test").await.unwrap();
    c.create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id
}

fn cfg(ep: &Endpoint, id: &str) -> SessionConfig {
    SessionConfig {
        endpoint: ep.clone(),
        client_name: "test".into(),
        session_id: id.to_string(),
        cols: 80,
        rows: 24,
    }
}

/// Collect events until `pred` matches one; returns all text seen.
async fn wait_for(
    rx: &mut UnboundedReceiver<SessionEvent>,
    mut pred: impl FnMut(&SessionEvent, &str) -> bool,
) -> String {
    let mut text = String::new();
    timeout(WAIT, async {
        loop {
            let ev = rx.recv().await.expect("event stream ended");
            if let SessionEvent::Output(b) | SessionEvent::Reset(b) = &ev {
                text.push_str(&String::from_utf8_lossy(b));
            }
            if pred(&ev, &text) {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out; seen: {text:?}"));
    text
}

#[tokio::test]
async fn session_survives_reconnect_and_client_restart() {
    let agent = start_agent(1 << 20).await;
    let id = new_session(&agent.endpoint).await;

    // First client: run a command.
    let (h, mut rx) = session::spawn(cfg(&agent.endpoint, &id));
    wait_for(&mut rx, |e, _| {
        matches!(
            e,
            SessionEvent::Connected {
                mode: ResumeMode::Snapshot
            }
        )
    })
    .await;
    h.input(b"echo marker_$((40+2))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("marker_42")).await;

    // Network drop: resumes incrementally, no reset.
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
    h.input(b"echo again_$((1+1))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("again_2")).await;

    // App killed: drop the client entirely.
    h.detach();
    drop(h);
    drop(rx);

    // Fresh client without state gets a snapshot containing earlier output.
    let (h2, mut rx2) = session::spawn(cfg(&agent.endpoint, &id));
    wait_for(&mut rx2, |e, _| {
        matches!(
            e,
            SessionEvent::Connected {
                mode: ResumeMode::Snapshot
            }
        )
    })
    .await;
    wait_for(&mut rx2, |e, _| matches!(e, SessionEvent::Reset(_))).await;
    let screen = h2.terminal().lock().unwrap().screen().contents();
    assert!(screen.contains("marker_42"), "screen: {screen}");
    assert!(screen.contains("again_2"), "screen: {screen}");

    // Shell exit ends the session.
    h2.input(b"exit 3\n".to_vec());
    wait_for(&mut rx2, |e, _| {
        matches!(e, SessionEvent::Exited { exit_code: Some(3) })
    })
    .await;
}

#[tokio::test]
async fn stale_offset_falls_back_to_snapshot() {
    let agent = start_agent(1024).await;
    let id = new_session(&agent.endpoint).await;

    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
    c.send(&ClientMsg::Input {
        session_id: id.clone(),
        bytes:
            b"i=0; while [ $i -lt 400 ]; do echo line_$i; i=$((i+1)); done; echo done_$((1+1))\n"
                .to_vec(),
    })
    .await
    .unwrap();

    // Wait until the agent has produced well over the ring capacity.
    let mut attached = Connection::connect(&agent.endpoint, "test").await.unwrap();
    timeout(WAIT, async {
        loop {
            attached
                .send(&ClientMsg::Attach {
                    session_id: id.clone(),
                    last_offset: None,
                    cols: 80,
                    rows: 24,
                })
                .await
                .unwrap();
            loop {
                if let ServerMsg::Snapshot { snapshot, .. } = attached.recv().await.unwrap() {
                    if String::from_utf8_lossy(&snapshot.data).contains("done_2") {
                        return;
                    }
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("output never finished");

    // Offset 0 is long gone from a 1 KiB ring.
    c.send(&ClientMsg::Attach {
        session_id: id.clone(),
        last_offset: Some(0),
        cols: 80,
        rows: 24,
    })
    .await
    .unwrap();
    let mode = timeout(WAIT, async {
        loop {
            if let ServerMsg::Attached { mode, .. } = c.recv().await.unwrap() {
                return mode;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(mode, ResumeMode::Snapshot);
}

#[tokio::test]
async fn unknown_session_is_fatal() {
    let agent = start_agent(1024).await;
    let (_h, mut rx) = session::spawn(cfg(&agent.endpoint, "nope"));
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Fatal(_))).await;
}

#[tokio::test]
async fn requests_before_hello_are_rejected() {
    use comlink_core::proto::frame::{read_frame, write_frame};

    let agent = start_agent(1024).await;
    let Endpoint::Unix(path) = &agent.endpoint else {
        unreachable!()
    };
    let mut s = tokio::net::UnixStream::connect(path).await.unwrap();
    let bytes = comlink_core::proto::encode(&ClientMsg::ListSessions).unwrap();
    write_frame(&mut s, &bytes).await.unwrap();
    let frame = read_frame(&mut s).await.unwrap().unwrap();
    let reply = comlink_core::proto::decode::<ServerMsg>(&frame).unwrap();
    assert!(matches!(
        reply,
        ServerMsg::Error {
            code: comlink_core::proto::ErrorCode::HandshakeRequired,
            ..
        }
    ));
}

#[tokio::test]
async fn input_before_attach_is_buffered_and_delivered() {
    let agent = start_agent(1 << 20).await;
    let id = new_session(&agent.endpoint).await;
    let (h, mut rx) = session::spawn(cfg(&agent.endpoint, &id));
    // Sent before the agent confirmed Attach: must be buffered, not lost.
    h.input(b"echo early_$((2+3))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("early_5")).await;
}

#[tokio::test]
async fn offline_client_reports_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let dead = Endpoint::Unix(dir.path().join("nothing.sock"));
    let (_h, mut rx) = session::spawn(cfg(&dead, "1"));
    wait_for(&mut rx, |e, _| {
        matches!(e, SessionEvent::Disconnected { .. })
    })
    .await;
}

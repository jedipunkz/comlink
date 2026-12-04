//! End-to-end tests: in-process agent + client core over real WebSocket/PTY.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use comlink_agent::{SessionConfig as AgentConfig, SessionManager, serve};
use comlink_core::Connection;
use comlink_core::proto::{ClientMsg, ResumeMode, ServerMsg};
use comlink_core::session::{self, SessionConfig, SessionEvent};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

async fn start_agent(scrollback_bytes: usize) -> String {
    let manager = Arc::new(SessionManager::new(AgentConfig {
        shell: PathBuf::from("/bin/sh"),
        scrollback_bytes,
        snapshot_scrollback_lines: 100,
        max_sessions: 4,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(serve(listener, manager));
    url
}

async fn new_session(url: &str) -> String {
    let mut c = Connection::connect(url, "test").await.unwrap();
    c.create_session(None, 80, 24, Some(vec!["/bin/sh".into()]))
        .await
        .unwrap()
        .id
}

fn cfg(url: &str, id: &str) -> SessionConfig {
    SessionConfig {
        url: url.to_string(),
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
    let url = start_agent(1 << 20).await;
    let id = new_session(&url).await;

    // First client: run a command.
    let (h, mut rx) = session::spawn(cfg(&url, &id));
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
    let (h2, mut rx2) = session::spawn(cfg(&url, &id));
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
    let url = start_agent(1024).await;
    let id = new_session(&url).await;

    let mut c = Connection::connect(&url, "test").await.unwrap();
    c.send(&ClientMsg::Input {
        session_id: id.clone(),
        bytes:
            b"i=0; while [ $i -lt 400 ]; do echo line_$i; i=$((i+1)); done; echo done_$((1+1))\n"
                .to_vec(),
    })
    .await
    .unwrap();

    // Wait until the agent has produced well over the ring capacity.
    let mut attached = Connection::connect(&url, "test").await.unwrap();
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
    let url = start_agent(1024).await;
    let (_h, mut rx) = session::spawn(cfg(&url, "nope"));
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Fatal(_))).await;
}

#[tokio::test]
async fn requests_before_hello_are_rejected() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let url = start_agent(1024).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let bytes = comlink_core::proto::encode(&ClientMsg::ListSessions).unwrap();
    ws.send(Message::Binary(bytes.into())).await.unwrap();
    let reply = loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Binary(b) => break comlink_core::proto::decode::<ServerMsg>(&b).unwrap(),
            _ => continue,
        }
    };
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
    let url = start_agent(1 << 20).await;
    let id = new_session(&url).await;
    let (h, mut rx) = session::spawn(cfg(&url, &id));
    // Sent before the agent confirmed Attach: must be buffered, not lost.
    h.input(b"echo early_$((2+3))\n".to_vec());
    wait_for(&mut rx, |_, t| t.contains("early_5")).await;
}

#[tokio::test]
async fn offline_client_reports_disconnect() {
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("ws://{}", l.local_addr().unwrap())
    };
    let (_h, mut rx) = session::spawn(cfg(&dead, "1"));
    wait_for(&mut rx, |e, _| {
        matches!(e, SessionEvent::Disconnected { .. })
    })
    .await;
}

//! End-to-end tests: in-process agent + client core over a Unix socket and
//! real PTYs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use comlink_agent::{SessionConfig as AgentConfig, SessionManager, serve};
use comlink_core::proto::{ClientMsg, Reply, Request, ResumeMode, ServerMsg};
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
        max_panes: 4,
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

async fn attach(c: &mut Connection, id: &str, last_offset: Option<u64>) -> (u32, ResumeMode) {
    let req = Request::Attach {
        session_id: id.to_string(),
        pane_id: None,
        last_offset,
        cols: 80,
        rows: 24,
    };
    match c.request(req).await.unwrap() {
        Reply::Attached { ch, mode, .. } => (ch, mode),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn stale_offset_falls_back_to_snapshot() {
    let agent = start_agent(1024).await;
    let id = new_session(&agent.endpoint).await;

    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
    let (ch, _) = attach(&mut c, &id, None).await;
    c.send(&ClientMsg::Input {
        ch,
        bytes:
            b"i=0; while [ $i -lt 400 ]; do echo line_$i; i=$((i+1)); done; echo done_$((1+1))\n"
                .to_vec(),
    })
    .await
    .unwrap();

    // Wait until the agent has produced well over the ring capacity.
    let mut probe = Connection::connect(&agent.endpoint, "test").await.unwrap();
    timeout(WAIT, async {
        loop {
            let (ch, _) = attach(&mut probe, &id, None).await;
            loop {
                if let ServerMsg::Snapshot { ch: sch, snapshot } = probe.recv().await.unwrap()
                    && sch == ch
                {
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
    let (_, mode) = timeout(WAIT, attach(&mut c, &id, Some(0))).await.unwrap();
    assert_eq!(mode, ResumeMode::Snapshot);
}

#[tokio::test]
async fn responses_carry_request_ids_and_errors() {
    let agent = start_agent(1024).await;
    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
    assert!(c.info().limits.max_input > 0);
    c.send(&ClientMsg::Request {
        id: 41,
        body: Request::Attach {
            session_id: "nope".into(),
            pane_id: None,
            last_offset: None,
            cols: 80,
            rows: 24,
        },
    })
    .await
    .unwrap();
    c.send(&ClientMsg::Request {
        id: 42,
        body: Request::ListSessions,
    })
    .await
    .unwrap();
    match c.recv().await.unwrap() {
        ServerMsg::Response { id: 41, result } => assert_eq!(
            result.unwrap_err().code,
            comlink_core::proto::ErrorCode::SessionNotFound
        ),
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(
        c.recv().await.unwrap(),
        ServerMsg::Response {
            id: 42,
            result: Ok(Reply::SessionList { .. })
        }
    ));
    // Stream messages for an unknown channel fail on that channel only.
    c.send(&ClientMsg::Input {
        ch: 99,
        bytes: b"x".to_vec(),
    })
    .await
    .unwrap();
    match c.recv().await.unwrap() {
        ServerMsg::ChannelError { ch: 99, error } => {
            assert_eq!(error.code, comlink_core::proto::ErrorCode::UnknownChannel)
        }
        other => panic!("unexpected {other:?}"),
    }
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
    let bytes = comlink_core::proto::encode(&ClientMsg::Request {
        id: 1,
        body: Request::ListSessions,
    })
    .unwrap();
    write_frame(&mut s, &bytes).await.unwrap();
    let frame = read_frame(&mut s).await.unwrap().unwrap();
    let reply = comlink_core::proto::decode::<ServerMsg>(&frame).unwrap();
    assert!(matches!(
        reply,
        ServerMsg::Error(e) if e.code == comlink_core::proto::ErrorCode::HandshakeRequired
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

#[tokio::test]
async fn large_input_is_split_to_max_input() {
    let agent = start_agent(1 << 20).await;
    let file = agent_dir_file(&agent, "pasted");
    // 150 KiB in 100-byte lines: more than two Input messages.
    let total = 150 * 1024;
    let script = format!(
        "stty -echo; head -c {total} > {}; echo got_$((6*7))",
        file.display()
    );
    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
    assert!((c.info().limits.max_input as usize) < total / 2);
    let id = c
        .create_session(
            None,
            80,
            24,
            Some(vec!["/bin/sh".into(), "-c".into(), script]),
        )
        .await
        .unwrap()
        .id;
    let (h, mut rx) = session::spawn(cfg(&agent.endpoint, &id));
    wait_for(&mut rx, |e, _| matches!(e, SessionEvent::Connected { .. })).await;
    let line = [vec![b'a'; 99], vec![b'\n']].concat();
    h.input(line.repeat(total / line.len() + 1));
    wait_for(&mut rx, |_, t| t.contains("got_42")).await;
    assert_eq!(std::fs::metadata(&file).unwrap().len(), total as u64);
}

fn agent_dir_file(agent: &Agent, name: &str) -> PathBuf {
    agent._dir.path().join(name)
}

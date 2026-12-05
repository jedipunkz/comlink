//! Regression tests for sessions whose programs misbehave: processes that
//! ignore SIGHUP (#3) and programs that stop reading input (#4).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use comlink_agent::{SessionConfig as AgentConfig, SessionManager, serve};
use comlink_core::proto::{ClientMsg, ErrorCode, Reply, Request, ServerMsg};
use comlink_core::{Connection, Endpoint};
use tokio::time::timeout;

struct Agent {
    endpoint: Endpoint,
    dir: tempfile::TempDir,
}

async fn start_agent() -> Agent {
    let manager = Arc::new(SessionManager::new(AgentConfig {
        shell: PathBuf::from("/bin/sh"),
        scrollback_bytes: 1 << 20,
        snapshot_scrollback_lines: 100,
        max_panes: 4,
    }));
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(serve(listener, manager));
    Agent {
        endpoint: Endpoint::Unix(sock),
        dir,
    }
}

/// Alive and not a zombie.
fn alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let state = stat[stat.rfind(')').unwrap() + 1..]
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            state != "Z" && state != "X"
        }
        Err(_) => false,
    }
}

async fn read_pids(path: &std::path::Path) -> Vec<i32> {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(s) = std::fs::read_to_string(path) {
                let pids: Vec<i32> = s
                    .split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect();
                if pids.len() == 2 {
                    return pids;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("program did not record its PIDs")
}

#[tokio::test]
async fn kill_terminates_processes_that_ignore_sighup() {
    let agent = start_agent().await;
    let pids_file = agent.dir.path().join("pids");
    let script = format!(
        "trap '' HUP; sleep 300 & echo $$ $! > {}; wait",
        pids_file.display()
    );
    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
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
    let pids = read_pids(&pids_file).await;
    assert!(pids.iter().all(|&p| alive(p)));

    timeout(Duration::from_secs(15), c.kill_session(&id))
        .await
        .expect("kill did not finish")
        .unwrap();

    // The kernel may need a moment to reap.
    timeout(Duration::from_secs(5), async {
        while pids.iter().any(|&p| alive(p)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("processes survived kill: {pids:?}"));
    let sessions = c.list_sessions().await.unwrap();
    assert!(sessions.iter().all(|s| s.id != id), "{sessions:?}");
}

#[tokio::test]
async fn input_flood_to_a_program_not_reading_does_not_stall_the_connection() {
    let agent = start_agent().await;
    let mut c = Connection::connect(&agent.endpoint, "test").await.unwrap();
    let id = c
        .create_session(
            None,
            80,
            24,
            Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty raw -echo; sleep 300".into(),
            ]),
        )
        .await
        .unwrap()
        .id;
    let ch = match c
        .request(Request::Attach {
            session_id: id.clone(),
            pane_id: None,
            last_offset: None,
            cols: 80,
            rows: 24,
        })
        .await
        .unwrap()
    {
        Reply::Attached { ch, .. } => ch,
        other => panic!("unexpected {other:?}"),
    };
    // Let `stty raw` take effect.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 8 MiB, far beyond what the PTY and the agent's input budget accept.
    let chunk = vec![b'x'; 4096];
    timeout(Duration::from_secs(20), async {
        for _ in 0..2048 {
            c.send(&ClientMsg::Input {
                ch,
                bytes: chunk.clone(),
            })
            .await
            .unwrap();
        }
    })
    .await
    .expect("sending input stalled");

    c.send(&ClientMsg::Ping { nonce: 7 }).await.unwrap();
    let mut overflow = 0;
    timeout(Duration::from_secs(10), async {
        loop {
            match c.recv().await.unwrap() {
                ServerMsg::Pong { nonce: 7 } => return,
                ServerMsg::ChannelError { ch: c2, error }
                    if c2 == ch && error.code == ErrorCode::InputOverflow =>
                {
                    overflow += 1
                }
                // Snapshot of the attach, echo-free screen.
                ServerMsg::Snapshot { .. } | ServerMsg::Output { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    })
    .await
    .expect("no Pong: connection stalled");
    assert_eq!(overflow, 1, "overflow is reported once per episode");

    c.kill_session(&id).await.unwrap();
}

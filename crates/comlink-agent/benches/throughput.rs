//! Output throughput: a session writes `COMLINK_BENCH_MB` MiB (default 200)
//! and a client receives it over the daemon's Unix socket (#8, #9).
//!
//! Run with `cargo bench -p comlink-agent --bench throughput`. Prints wall
//! time, throughput, frames received and the process's CPU time (agent and
//! client run in this one process).

use std::sync::Arc;
use std::time::Instant;

use comlink_agent::{SessionConfig, SessionManager, serve};
use comlink_core::session::SessionEvent;
use comlink_core::{Endpoint, HostClient, HostConfig, HostEvent, TerminalMode};

fn cpu_time() -> f64 {
    let u = nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_SELF).unwrap();
    let t = |tv: nix::sys::time::TimeVal| tv.tv_sec() as f64 + tv.tv_usec() as f64 / 1e6;
    t(u.user_time()) + t(u.system_time())
}

#[tokio::main]
async fn main() {
    let mb: u64 = std::env::var("COMLINK_BENCH_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("bench.sock");
    let manager = Arc::new(SessionManager::new(SessionConfig {
        shell: "/bin/sh".into(),
        scrollback_bytes: 4 << 20,
        snapshot_scrollback_lines: 10_000,
        max_sessions: 4,
    }));
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(serve(listener, manager));

    let (host, mut host_events) = HostClient::spawn(HostConfig {
        endpoint: Endpoint::Unix(sock),
        client_name: "bench".into(),
    });
    assert!(matches!(
        host_events.recv().await,
        Some(HostEvent::Connected(_))
    ));
    // Wait for a newline on stdin so the client attaches first.
    let cmd = format!(
        "read _; yes 0123456789abcdefghijklmnopqrstuvwxyz | head -c {}",
        mb << 20
    );
    let id = host
        .create_session(
            None,
            200,
            50,
            Some(vec!["/bin/sh".into(), "-c".into(), cmd]),
        )
        .await
        .unwrap()
        .id;
    let (stream, mut events) = host.attach(id, 200, 50, TerminalMode::Raw);
    while !matches!(events.recv().await, Some(SessionEvent::Connected { .. })) {}

    let cpu0 = cpu_time();
    let start = Instant::now();
    stream.input(b"\n".to_vec());
    let (mut bytes, mut chunks) = (0u64, 0u64);
    loop {
        match events.recv().await {
            Some(SessionEvent::Output(b) | SessionEvent::Reset(b)) => {
                bytes += b.len() as u64;
                chunks += 1;
            }
            Some(SessionEvent::Exited { .. }) | None => break,
            Some(_) => {}
        }
    }
    let wall = start.elapsed().as_secs_f64();
    let cpu = cpu_time() - cpu0;
    println!(
        "{:.1} MiB in {wall:.2} s = {:.1} MiB/s, {chunks} output events ({:.1} KiB avg), CPU {cpu:.2} s",
        bytes as f64 / (1 << 20) as f64,
        bytes as f64 / (1 << 20) as f64 / wall,
        bytes as f64 / chunks.max(1) as f64 / 1024.0
    );
}

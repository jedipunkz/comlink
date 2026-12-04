//! The bindings against an in-process agent on a Unix socket.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use comlink_agent::{SessionConfig, SessionManager, serve};
use comlink_core::Endpoint;
use comlink_ffi::{ComlinkHost, HostListener, HostStatus, SessionListener, SessionStatus};

const WAIT: Duration = Duration::from_secs(15);

struct Collect<T>(std::sync::Mutex<Sender<T>>);

impl HostListener for Collect<HostStatus> {
    fn on_status(&self, status: HostStatus) {
        let _ = self.0.lock().unwrap().send(status);
    }
}

impl SessionListener for Collect<SessionStatus> {
    fn on_status(&self, status: SessionStatus) {
        let _ = self.0.lock().unwrap().send(status);
    }
}

fn collector<T>() -> (Arc<Collect<T>>, Receiver<T>) {
    let (tx, rx) = channel();
    (Arc::new(Collect(std::sync::Mutex::new(tx))), rx)
}

fn wait_for<T: std::fmt::Debug>(rx: &Receiver<T>, mut pred: impl FnMut(&T) -> bool) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = rx.recv_timeout(left).expect("timed out waiting for event");
        if pred(&ev) {
            return ev;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_through_the_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("agent.sock");
    let manager = Arc::new(SessionManager::new(SessionConfig {
        shell: "/bin/sh".into(),
        scrollback_bytes: 1 << 20,
        snapshot_scrollback_lines: 100,
        max_panes: 4,
    }));
    tokio::spawn(serve(
        tokio::net::UnixListener::bind(&sock).unwrap(),
        manager,
    ));

    let (host_listener, host_events) = collector();
    let host = ComlinkHost::connect_endpoint(Endpoint::Unix(sock), host_listener);
    let connected = wait_for(&host_events, |_| true);
    assert!(
        matches!(connected, HostStatus::Connected { .. }),
        "{connected:?}"
    );

    let created = host.create_session(Some("t".into()), 40, 10).await.unwrap();
    assert_eq!(created.name.as_deref(), Some("t"));
    assert_eq!(host.list_sessions().await.unwrap().len(), 1);

    let (listener, events) = collector();
    let session = host.attach(created.id.clone(), None, 40, 10, listener);
    wait_for(&events, |e| matches!(e, SessionStatus::Connected { .. }));
    session.input(b"echo ffi_$((6*7))\n".to_vec());

    // ScreenChanged is not repeated until the frame is taken.
    let deadline = Instant::now() + WAIT;
    let mut screen = String::new();
    while !screen.contains("ffi_42") {
        assert!(Instant::now() < deadline, "screen: {screen}");
        let _ = events.recv_timeout(Duration::from_millis(200));
        let frame = session.take_frame();
        assert_eq!((frame.cols, frame.rows), (40, 10));
        screen = session.screen_text();
    }

    // Panes: a split and a window, listed in layout order.
    let first = created.active_pane.clone().unwrap();
    let split = host.split_pane(first.clone(), true, 40, 5).await.unwrap();
    assert_eq!(split.session.active_pane.as_ref(), Some(&split.pane_id));
    let ids: Vec<&str> = split.session.windows[0]
        .panes
        .iter()
        .map(|p| p.id.as_str())
        .collect();
    assert_eq!(ids, [first.as_str(), split.pane_id.as_str()]);
    let window = host
        .create_window(created.id.clone(), Some("w2".into()), 40, 10)
        .await
        .unwrap();
    assert_eq!(window.session.windows.len(), 2);
    assert_eq!(window.session.active_window, window.session.windows[1].id);
    host.select_pane(first.clone()).await.unwrap();
    let listed = host.list_sessions().await.unwrap();
    assert_eq!(listed[0].active_pane.as_ref(), Some(&first));
    host.kill_pane(window.pane_id.clone()).await.unwrap();
    assert_eq!(host.list_sessions().await.unwrap()[0].windows.len(), 1);

    host.kill_session(created.id.clone()).await.unwrap();
    wait_for(&events, |e| matches!(e, SessionStatus::Exited { .. }));
    let list = host.list_sessions().await.unwrap();
    assert!(list.iter().all(|s| s.id != created.id || s.exited));
}

struct Never;

impl comlink_ffi::HostKeyVerifier for Never {
    fn trust_new_host(&self, _: comlink_ffi::HostKeyPromptInfo) -> bool {
        false
    }
}

#[test]
fn ssh_settings_are_validated_before_connecting() {
    let key = comlink_ffi::generate_ed25519_key("t".into()).unwrap();
    let settings = |port: u32, key: &str| comlink_ffi::HostSettings {
        host: "localhost".into(),
        port,
        user: "me".into(),
        agent_command: "comlink-agent bridge".into(),
        private_key_openssh: Some(key.into()),
        password: None,
        known_hosts_path: "/nonexistent/known_hosts".into(),
    };
    let connect = |s| ComlinkHost::connect(s, Arc::new(Never), collector().0).err();
    assert!(matches!(
        connect(settings(0, &key.private_key_openssh)),
        Some(comlink_ffi::ComlinkError::InvalidSettings(_))
    ));
    assert!(matches!(
        connect(settings(70000, &key.private_key_openssh)),
        Some(comlink_ffi::ComlinkError::InvalidSettings(_))
    ));
    assert!(matches!(
        connect(settings(22, "garbage")),
        Some(comlink_ffi::ComlinkError::InvalidKey(_))
    ));
    let neither = comlink_ffi::HostSettings {
        private_key_openssh: None,
        ..settings(22, "")
    };
    assert!(matches!(
        connect(neither),
        Some(comlink_ffi::ComlinkError::InvalidSettings(_))
    ));
}

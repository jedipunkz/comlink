//! UniFFI bindings of `comlink-core` for the Android app (DESIGN.md §4.4).
//!
//! - [`generate_ed25519_key`]: the device key. The app stores the private
//!   key encrypted with a key held in Android Keystore.
//! - [`ComlinkHost`]: one multiplexed SSH connection to a host
//!   (`HostClient`), with session requests and [`ComlinkHost::attach`].
//! - [`ComlinkSession`]: one attached pane. The UI is told when the
//!   screen changed and pulls the changed rows with
//!   [`ComlinkSession::take_frame`].
//!
//! All networking runs on a runtime owned by this library; listener
//! callbacks are invoked on its threads and must return quickly.

mod frame;
mod host;
mod key;

use std::sync::LazyLock;

pub use frame::{Frame, FrameLine, Span, TermColor};
pub use host::{
    ComlinkHost, ComlinkSession, HostKeyPromptInfo, HostKeyVerifier, HostListener, HostSettings,
    HostStatus, PaneCreated, PaneSummary, SessionListener, SessionStatus, SessionSummary,
    WindowSummary,
};
pub use key::{GeneratedKey, generate_ed25519_key, public_key_of};

uniffi::setup_scaffolding!();

/// Errors as Kotlin exceptions whose `message` is the text below.
#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum ComlinkError {
    #[error("invalid key: {0}")]
    InvalidKey(String),
    #[error("invalid settings: {0}")]
    InvalidSettings(String),
    /// A request failed; the connection may recover.
    #[error("{0}")]
    Request(String),
    /// The host connection stopped for good (host key, authentication,
    /// protocol version).
    #[error("{0}")]
    Fatal(String),
}

impl From<comlink_core::Error> for ComlinkError {
    fn from(e: comlink_core::Error) -> Self {
        if e.is_fatal() {
            ComlinkError::Fatal(e.to_string())
        } else {
            ComlinkError::Request(e.to_string())
        }
    }
}

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("comlink")
        .enable_all()
        .build()
        .expect("start tokio runtime")
});

/// Runs `f` on the library's runtime and waits for it without needing a
/// runtime in the caller (UniFFI polls futures on its own executor).
async fn on_runtime<F>(f: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match RUNTIME.spawn(f).await {
        Ok(v) => v,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

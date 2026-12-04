//! UniFFI bindings of `comlink-core` for the Android app (DESIGN.md §4.4).
//!
//! - [`generate_ed25519_key`]: the device key. The app stores the private
//!   key encrypted with a key held in Android Keystore.
//! - [`ComlinkHost`]: one multiplexed SSH connection to a host
//!   (`HostClient`), with session requests and [`ComlinkHost::attach`].
//! - [`ComlinkSession`]: one attached session. The UI is told when the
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
    HostStatus, SessionListener, SessionStatus, SessionSummary,
};
pub use key::{GeneratedKey, generate_ed25519_key, public_key_of};

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ComlinkError {
    #[error("invalid key: {message}")]
    InvalidKey { message: String },
    #[error("invalid settings: {message}")]
    InvalidSettings { message: String },
    /// A request failed. `fatal` is set when the host connection has
    /// stopped for good (host key, authentication, protocol version).
    #[error("{message}")]
    Request { message: String, fatal: bool },
}

impl From<comlink_core::Error> for ComlinkError {
    fn from(e: comlink_core::Error) -> Self {
        let fatal = e.is_fatal();
        ComlinkError::Request {
            message: e.to_string(),
            fatal,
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

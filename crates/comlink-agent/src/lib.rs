//! comlink agent: keeps PTY sessions alive and serves them over a Unix socket.

pub mod bridge;
pub mod daemon;
pub mod resume;
pub mod ring;
pub mod runtime;
pub mod server;
pub mod session;
pub mod state;
pub mod term;

pub use runtime::RuntimeDir;
pub use server::{handle_connection, serve};
pub use session::{SessionConfig, SessionManager};

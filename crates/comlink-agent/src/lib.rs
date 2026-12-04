//! comlink agent: keeps PTY sessions alive and serves them over WebSocket.

pub mod ring;
pub mod server;
pub mod session;
pub mod term;

pub use server::serve;
pub use session::{SessionConfig, SessionManager};

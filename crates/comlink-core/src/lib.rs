//! Platform-independent client core (DESIGN.md §4.3).
//!
//! - [`Connection`]: one WebSocket connection with handshake done.
//! - [`TerminalState`]: client-side terminal model + resume offset.
//! - [`session::spawn`]: a task that keeps a session attached across
//!   disconnects (reconnect, resume, input buffering, liveness).

mod backoff;
mod connection;
mod input;
pub mod session;
mod terminal;

pub use backoff::Backoff;
pub use connection::{ConnReceiver, ConnSender, Connection, Error};
pub use input::PendingInput;
pub use terminal::{Applied, TerminalState};

pub use comlink_proto as proto;

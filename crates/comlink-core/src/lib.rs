//! Platform-independent client core (DESIGN.md §4.3).
//!
//! - [`Connection`]: one connection (Unix socket, local command or SSH) with
//!   handshake done.
//! - [`HostClient`]: one multiplexed connection per host shared by all of
//!   its sessions and requests, with reconnect, resume, input buffering
//!   and liveness. [`SessionStream`] is one attached session.
//! - [`TerminalState`]: client-side terminal model with damage tracking;
//!   [`OffsetTracker`]: resume position.
//! - [`session::spawn`]: one session on a connection of its own.

mod backoff;
mod connection;
pub mod host;
mod input;
pub mod session;
pub mod ssh;
mod terminal;
pub mod wait;

pub use backoff::Backoff;
pub use connection::{AgentInfo, ConnReceiver, ConnSender, Connection, Endpoint, Error};
pub use host::{HostClient, HostConfig, HostEvent, SessionStream, TerminalMode};
pub use input::PendingInput;
pub use terminal::{Damage, OffsetTracker, TerminalState};

pub use comlink_proto as proto;

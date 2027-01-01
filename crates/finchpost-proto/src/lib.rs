//! What `finchpostd` and its clients share.

use serde::{Deserialize, Serialize};

#[cfg(not(unix))]
compile_error!("only the Unix transport exists, the Windows named pipe arrives in slice 1b");

#[cfg(unix)]
pub mod client;
pub mod paths;
pub mod rpc;
#[cfg(unix)]
#[path = "unix.rs"]
pub mod transport;

/// Raised on every change to the wire format.
pub const PROTOCOL: u32 = 1;

/// Exit code of `finchpostd` when another daemon already serves the data directory.
pub const EXIT_ALREADY_RUNNING: u8 = 10;

/// Result of the `ping` method.
#[derive(Debug, Serialize, Deserialize)]
pub struct Pong {
    pub pid: u32,
    pub version: String,
}

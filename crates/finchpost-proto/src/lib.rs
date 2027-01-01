//! What `finchpostd` and its clients share.

use serde::{Deserialize, Serialize};

pub mod client;
pub mod paths;
pub mod rpc;
pub mod spawn;
#[cfg_attr(unix, path = "unix.rs")]
#[cfg_attr(windows, path = "windows.rs")]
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

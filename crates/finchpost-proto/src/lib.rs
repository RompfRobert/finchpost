//! What `finchpostd` and its clients share.

// So that the derive's `::finchpost_proto` paths work in this crate too.
extern crate self as finchpost_proto;

pub mod actions;
pub mod client;
pub mod paths;
pub mod rpc;
pub mod spawn;
pub mod text;
#[cfg_attr(unix, path = "unix.rs")]
#[cfg_attr(windows, path = "windows.rs")]
pub mod transport;

/// Raised on every change to the wire format.
pub const PROTOCOL: u32 = 4;

/// Exit code of `finchpostd` when another daemon already serves the data directory.
pub const EXIT_ALREADY_RUNNING: u8 = 10;

pub use actions::{
    AccountAdd, AccountAdded, AccountStatus, Action, ActionMeta, AnyAction, AttachmentInfo,
    Autostart, AutostartDisable, AutostartEnable, Conversation, GetStatus, ListMail, Listing,
    MAX_LIST, Mail, Ping, Pong, ReadMail, Secret, ShowThread, Status, Summary, SyncMail, Synced,
    Tier,
};

// For what `actions!` expands to.
#[doc(hidden)]
pub use {clap, serde_json};

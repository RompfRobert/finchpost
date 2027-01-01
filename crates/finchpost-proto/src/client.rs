//! A connection to a running daemon.

use std::fmt;
use std::io::{self, ErrorKind};
use std::path::Path;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::BufReader;

use crate::rpc::{self, HelloReply, Request, Response, RpcError, Version};
use crate::{PROTOCOL, transport};

#[derive(Debug)]
pub enum Error {
    /// No daemon answered.
    Unavailable(io::Error),
    /// The daemon speaks another protocol.
    Mismatch(Version),
    /// The daemon answered a call with an error.
    Rpc(RpcError),
    /// Anything else, such as an unsafe data directory or a garbled reply.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unavailable(e) => write!(f, "finchpostd is not running ({e})"),
            Error::Mismatch(daemon) => {
                let advice = if daemon.protocol < PROTOCOL {
                    "finchpostd is outdated, restart or update it"
                } else {
                    "this client is outdated, restart or update it"
                };
                write!(
                    f,
                    "version mismatch: this client is {} (protocol {PROTOCOL}), finchpostd is {} \
                     (protocol {}): {advice}",
                    env!("CARGO_PKG_VERSION"),
                    daemon.version,
                    daemon.protocol
                )
            }
            Error::Rpc(e) => write!(f, "finchpostd: {} (code {})", e.message, e.code),
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

pub struct Client {
    stream: BufReader<transport::ClientStream>,
    next_id: u64,
}

impl Client {
    /// Connects to the daemon serving `dir` and exchanges `hello`.
    pub async fn connect(dir: &Path) -> Result<Client, Error> {
        let stream = transport::connect(dir).await.map_err(|e| {
            if no_daemon(&e) {
                Error::Unavailable(e)
            } else {
                Error::Io(e)
            }
        })?;
        let mut client = Client {
            stream: BufReader::new(stream),
            next_id: 0,
        };
        let params = serde_json::to_value(Version::current()).map_err(|e| Error::Io(e.into()))?;
        let reply: HelloReply = client.call("hello", params).await.map_err(|e| match e {
            // Gone before answering: nothing was done, so this counts as no daemon.
            Error::Io(e) if no_daemon(&e) => Error::Unavailable(e),
            e => e,
        })?;
        if reply.protocol != PROTOCOL {
            return Err(Error::Mismatch(Version {
                protocol: reply.protocol,
                version: reply.version,
            }));
        }
        Ok(client)
    }

    /// Sends one request and waits for its reply. It is never resent.
    pub async fn call<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, Error> {
        let request = Request::new(self.next_id, method, params);
        self.next_id += 1;
        rpc::write_message(&mut self.stream, &request)
            .await
            .map_err(Error::Io)?;
        let line = rpc::read_line(&mut self.stream)
            .await
            .map_err(Error::Io)?
            .ok_or_else(|| Error::Io(ErrorKind::UnexpectedEof.into()))?;
        let response: Response = serde_json::from_slice(&line).map_err(|e| Error::Io(e.into()))?;
        if let Some(error) = response.error {
            let daemon = (error.code == rpc::VERSION_MISMATCH)
                .then(|| error.data.clone())
                .flatten()
                .and_then(|data| serde_json::from_value(data).ok());
            return Err(match daemon {
                Some(daemon) => Error::Mismatch(daemon),
                None => Error::Rpc(error),
            });
        }
        serde_json::from_value(response.result.unwrap_or_default()).map_err(|e| Error::Io(e.into()))
    }
}

/// Windows only, and std gives it no kind of its own.
const ERROR_PIPE_NOT_CONNECTED: i32 = 233;

/// Whether no daemon took the connection, so that trying again is safe. Only for errors from
/// before the `hello` reply.
fn no_daemon(e: &io::Error) -> bool {
    use ErrorKind::*;
    matches!(
        e.kind(),
        NotFound
            | ConnectionRefused
            | ConnectionReset
            // The daemon died before its uid could be checked.
            | NotConnected
            | BrokenPipe
            | UnexpectedEof
            // A full backlog on Linux, a busy pipe on Windows.
            | WouldBlock
    ) || (cfg!(windows) && e.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only these are worth retrying. An access or owner problem never is.
    #[test]
    fn no_daemon_is_told_apart_from_other_failures() {
        use ErrorKind::*;
        for kind in [
            NotFound,
            ConnectionRefused,
            ConnectionReset,
            NotConnected,
            BrokenPipe,
            UnexpectedEof,
            // A full backlog on Linux, a busy pipe on Windows.
            WouldBlock,
        ] {
            assert!(no_daemon(&kind.into()), "{kind}");
        }
        for kind in [PermissionDenied, InvalidData, InvalidInput, Other] {
            assert!(!no_daemon(&kind.into()), "{kind}");
        }
        let raw = io::Error::from_raw_os_error(ERROR_PIPE_NOT_CONNECTED);
        assert_eq!(no_daemon(&raw), cfg!(windows));
    }
}

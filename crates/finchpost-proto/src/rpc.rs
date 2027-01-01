//! JSON-RPC 2.0, one JSON object per line.

use std::{fmt, io};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Longest request line, without its newline.
pub const MAX_LINE: usize = 1 << 20;
/// Longest reply line, without its newline. Only the client reads lines this long.
pub const MAX_REPLY: usize = 64 << 20;

/// The next line, or `None` on a clean end of stream. A line over `max` bytes is `InvalidData`.
pub async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let limit = max as u64 + 1;
    reader.take(limit).read_until(b'\n', &mut line).await?;
    if line.pop_if(|byte| *byte == b'\n').is_some() {
        Ok(Some(line))
    } else if line.is_empty() {
        Ok(None)
    } else if line.len() > max {
        Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"))
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

pub async fn write_message<W, T>(writer: &mut W, message: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    write_line(writer, serde_json::to_vec(message)?).await
}

/// `line` comes without its newline.
pub async fn write_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut line: Vec<u8>,
) -> io::Result<()> {
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
/// The action ran and failed, or its reply is over [`MAX_REPLY`].
pub const ACTION_FAILED: i64 = -32000;
/// The `hello` protocol numbers differ. `data` holds the daemon's [`Version`].
pub const VERSION_MISMATCH: i64 = -32001;
/// An unused daemon's reply to a `hello` with a newer protocol: it is exiting, so that the client
/// can start its own version. `data` holds the daemon's [`Version`]. Part of the frozen `hello`
/// contract: neither the code nor the shape may change.
pub const RETIRING: i64 = -32002;

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

// Not derived: `params` may hold a secret, here as a plain string.
impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("id", &self.id)
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl Request {
    pub fn new(id: u64, method: &str, params: Value) -> Request {
        Request {
            jsonrpc: "2.0".into(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }

    /// The error is the code and message to reply with, under a null id.
    pub fn parse(line: &[u8]) -> Result<Request, (i64, String)> {
        let value: Value =
            serde_json::from_slice(line).map_err(|e| (PARSE_ERROR, e.to_string()))?;
        Some(value)
            // serde would also fill the fields from an array.
            .filter(Value::is_object)
            .and_then(|value| serde_json::from_value::<Request>(value).ok())
            .filter(|request| request.jsonrpc == "2.0")
            .ok_or_else(|| (INVALID_REQUEST, "invalid request".into()))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn result(id: Value, result: impl Serialize) -> Response {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: Some(serde_json::to_value(result).expect("results serialise to JSON")),
            error: None,
        }
    }

    pub fn error(id: Value, code: i64, message: impl Into<String>) -> Response {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

// The `hello` shapes are frozen so that any two versions can talk this far.
// Unknown fields must stay ignored.

/// Parameters of `hello`, and the data of a [`VERSION_MISMATCH`] or [`RETIRING`] error.
#[derive(Debug, Serialize, Deserialize)]
pub struct Version {
    pub protocol: u32,
    pub version: String,
}

impl Version {
    pub fn current() -> Version {
        Version {
            protocol: crate::PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HelloReply {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn read(input: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        runtime.block_on(read_line(&mut &*input, MAX_LINE))
    }

    /// Params are on their way to a handler or the daemon, and may hold a password.
    #[test]
    fn a_request_is_printed_without_its_params() {
        let request = Request::new(0, "a_b", serde_json::json!({ "password": "hunter2" }));
        let debug = format!("{request:?}");
        assert!(debug.contains("a_b"), "{debug}");
        assert!(!debug.contains("hunter2"), "{debug}");
    }

    #[test]
    fn framing() {
        assert_eq!(read(b"").unwrap(), None);
        assert_eq!(read(b"a\nb\n").unwrap().unwrap(), b"a");
        assert_eq!(read(b"a").unwrap_err().kind(), ErrorKind::UnexpectedEof);

        let mut line = vec![b'a'; MAX_LINE];
        line.push(b'\n');
        assert_eq!(read(&line).unwrap().unwrap().len(), MAX_LINE);
        line.insert(0, b'a');
        assert_eq!(read(&line).unwrap_err().kind(), ErrorKind::InvalidData);
        // Rejected without waiting for a newline that may never come.
        line.pop();
        assert_eq!(read(&line).unwrap_err().kind(), ErrorKind::InvalidData);
    }
}

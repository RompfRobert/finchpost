//! The Finchpost daemon.
//!
//! It serves one data directory (`FINCHPOST_DIR`, or the platform default). Exit code 10
//! ([`EXIT_ALREADY_RUNNING`]) means another daemon already serves it, 1 is any other failure.

use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use finchpost_proto::rpc::{self, HelloReply, Request, Response, Version};
use finchpost_proto::transport::{self, Listener, ServerStream};
use finchpost_proto::{EXIT_ALREADY_RUNNING, PROTOCOL, Pong, paths};
use serde_json::Value;
use tokio::io::BufReader;
use tokio::time::{sleep, timeout};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    run().unwrap_or_else(|e| {
        log(format_args!("{e:#}"));
        ExitCode::FAILURE
    })
}

/// Unlike `eprintln!`, does not panic when stderr is gone.
fn log(message: std::fmt::Arguments) {
    let _ = writeln!(std::io::stderr(), "finchpostd: {message}");
}

fn run() -> anyhow::Result<ExitCode> {
    let dir = paths::data_dir()?;
    transport::prepare_data_dir(&dir)?;
    // Held until the process ends; the OS releases it after a crash.
    let Some(_lock) = lock(&dir)? else {
        log(format_args!("already running for {}", dir.display()));
        return Ok(ExitCode::from(EXIT_ALREADY_RUNNING));
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut listener = Listener::bind(&dir)?;
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    tokio::spawn(serve(stream));
                }
                // Usually out of file descriptors: wait, do not spin.
                Err(e) => {
                    log(format_args!("accept: {e}"));
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    })
}

/// `None` if another daemon holds the lock. The file is never deleted.
fn lock(dir: &Path) -> anyhow::Result<Option<File>> {
    let path = dir.join("finchpostd.lock");
    let context = || format!("locking {}", path.display());
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(context)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).with_context(context),
    }
}

/// One connection. Any failure ends this connection only.
async fn serve(stream: ServerStream) {
    let mut stream = BufReader::new(stream);
    if !matches!(timeout(HELLO_TIMEOUT, greet(&mut stream)).await, Ok(true)) {
        return;
    }
    while let Some(line) = next_line(&mut stream).await {
        let reply = match Request::parse(&line) {
            Ok(request) => handle(request),
            Err((code, message)) => Response::error(Value::Null, code, message),
        };
        if rpc::write_message(&mut stream, &reply).await.is_err() {
            return;
        }
    }
}

/// `None` once the connection is done for.
async fn next_line(stream: &mut BufReader<ServerStream>) -> Option<Vec<u8>> {
    match rpc::read_line(stream).await {
        Ok(line) => line,
        Err(e) => {
            if e.kind() == ErrorKind::InvalidData {
                // There is no telling where the next line starts, so the caller closes.
                let reply = Response::error(Value::Null, rpc::PARSE_ERROR, e.to_string());
                let _ = rpc::write_message(stream, &reply).await;
            }
            None
        }
    }
}

/// Answers the first line. `true` if it was a `hello` with our protocol.
async fn greet(stream: &mut BufReader<ServerStream>) -> bool {
    let Some(line) = next_line(stream).await else {
        return false;
    };
    let (reply, greeted) = match Request::parse(&line) {
        Ok(request) => hello(request),
        Err((code, message)) => (Response::error(Value::Null, code, message), false),
    };
    rpc::write_message(stream, &reply).await.is_ok() && greeted
}

fn hello(request: Request) -> (Response, bool) {
    let Request {
        id, method, params, ..
    } = request;
    if method != "hello" {
        let reply = Response::error(id, rpc::INVALID_REQUEST, "the first message must be hello");
        return (reply, false);
    }
    match serde_json::from_value::<Version>(params) {
        Err(e) => (
            Response::error(id, rpc::INVALID_PARAMS, e.to_string()),
            false,
        ),
        Ok(client) if client.protocol != PROTOCOL => {
            let mut reply = Response::error(id, rpc::VERSION_MISMATCH, "version mismatch");
            if let Some(error) = &mut reply.error {
                error.data = serde_json::to_value(Version::current()).ok();
            }
            (reply, false)
        }
        Ok(_) => {
            let Version { protocol, version } = Version::current();
            let reply = HelloReply {
                protocol,
                version,
                pid: std::process::id(),
            };
            (Response::result(id, reply), true)
        }
    }
}

fn handle(request: Request) -> Response {
    match request.method.as_str() {
        "ping" => {
            let pong = Pong {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").into(),
            };
            Response::result(request.id, pong)
        }
        _ => Response::error(request.id, rpc::METHOD_NOT_FOUND, "unknown method"),
    }
}

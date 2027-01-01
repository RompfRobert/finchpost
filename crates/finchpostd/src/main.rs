//! The Finchpost daemon.
//!
//! It serves one data directory (`FINCHPOST_DIR`, or the platform default). Exit code 10
//! ([`EXIT_ALREADY_RUNNING`]) means another daemon already serves it, 1 is any other failure.
//!
//! It exits with 0 when no connection has been open for 60 s (`FINCHPOST_IDLE_MS`), or to make
//! room for a newer version. Clients start it with `--background`.

use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use finchpost_proto::rpc::{self, HelloReply, Request, Response, Version};
use finchpost_proto::transport::{self, Listener, ServerStream};
use finchpost_proto::{Action, AnyAction, EXIT_ALREADY_RUNNING, PROTOCOL, Ping, Pong, paths};
use serde_json::Value;
use tokio::io::BufReader;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a retiring daemon waits for the client to close the connection.
const LINGER: Duration = Duration::from_secs(1);

/// What decides when the daemon exits.
#[derive(Default)]
struct State {
    /// Connections, with or without `hello`.
    open: usize,
    /// Connections past `hello`.
    greeted: usize,
    /// No more `hello` is answered.
    retiring: bool,
    /// The newer client has its answer, so exit now.
    retired: bool,
}

fn main() -> ExitCode {
    // Before anything can print or open a file.
    if std::env::args_os().any(|arg| arg == "--background") {
        transport::clear_std_handles();
    }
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
    let idle = idle_time()?;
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
        let listener = Listener::bind(&dir)?;
        let (state, mut changes) = watch::channel(State::default());
        let accepting = tokio::spawn(accept(listener, state));
        loop {
            let (open, retired) = {
                let state = changes.borrow_and_update();
                (state.open, state.retired)
            };
            if retired {
                break;
            }
            if open > 0 {
                changes.changed().await?;
            } else {
                match timeout(idle, changes.changed()).await {
                    // An error means `accept` is gone: fail, do not spin.
                    Ok(changed) => changed?,
                    Err(_) => break,
                }
            }
        }
        // One thread, so nothing was accepted since the decision. Closes the listener.
        accepting.abort();
        let _ = accepting.await;
        anyhow::Ok(())
    })?;
    // Still under the lock, so this cannot be the socket of a newer daemon.
    transport::remove_socket(&dir)?;
    Ok(ExitCode::SUCCESS)
}

fn idle_time() -> anyhow::Result<Duration> {
    let Some(value) = std::env::var_os("FINCHPOST_IDLE_MS") else {
        return Ok(IDLE_TIMEOUT);
    };
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
        .context("FINCHPOST_IDLE_MS must be a number of milliseconds")
}

async fn accept(mut listener: Listener, state: watch::Sender<State>) {
    loop {
        match listener.accept().await {
            Ok(stream) => {
                state.send_modify(|state| state.open += 1);
                tokio::spawn(serve(stream, state.clone()));
            }
            // Usually out of file descriptors: wait, do not spin.
            Err(e) => {
                log(format_args!("accept: {e}"));
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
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
async fn serve(stream: ServerStream, state: watch::Sender<State>) {
    let _open = Count(&state, |state| state.open -= 1);
    converse(BufReader::new(stream), &state).await;
}

/// Takes back a count when dropped, also when the task panics. A count left behind would keep
/// the daemon from ever exiting.
struct Count<'a>(&'a watch::Sender<State>, fn(&mut State));

impl Drop for Count<'_> {
    fn drop(&mut self) {
        self.0.send_modify(self.1);
    }
}

async fn converse(mut stream: BufReader<ServerStream>, state: &watch::Sender<State>) {
    // Only this wait is limited: a decision, once made, must be carried out.
    let Ok(Some(line)) = timeout(HELLO_TIMEOUT, next_line(&mut stream)).await else {
        return;
    };
    match hello(&line, state) {
        Hello::Welcome(reply) => {
            let _greeted = Count(state, |state| state.greeted -= 1);
            if rpc::write_message(&mut stream, &reply).await.is_ok() {
                requests(&mut stream).await;
            }
        }
        Hello::Refuse(reply) => {
            let _ = rpc::write_message(&mut stream, &reply).await;
        }
        Hello::Retire(reply) => {
            // The client closes once it has the reply. Exiting earlier could lose it.
            let delivered = async {
                rpc::write_message(&mut stream, &reply).await?;
                rpc::read_line(&mut stream).await
            };
            let _ = timeout(LINGER, delivered).await;
            state.send_modify(|state| state.retired = true);
        }
        Hello::Ignore => {}
    }
}

async fn requests(stream: &mut BufReader<ServerStream>) {
    while let Some(line) = next_line(stream).await {
        let reply = match Request::parse(&line) {
            Ok(request) => handle(request),
            Err((code, message)) => Response::error(Value::Null, code, message),
        };
        if rpc::write_message(stream, &reply).await.is_err() {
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

/// What to do about the first line.
enum Hello {
    /// Counted in `greeted`.
    Welcome(Response),
    Refuse(Response),
    /// Send this, then exit.
    Retire(Response),
    /// Close without a word, so that the client tries again.
    Ignore,
}

fn hello(line: &[u8], state: &watch::Sender<State>) -> Hello {
    let Request {
        id, method, params, ..
    } = match Request::parse(line) {
        Ok(request) => request,
        Err((code, message)) => return Hello::Refuse(Response::error(Value::Null, code, message)),
    };
    if method != "hello" {
        let message = "the first message must be hello";
        return Hello::Refuse(Response::error(id, rpc::INVALID_REQUEST, message));
    }
    let client: Version = match serde_json::from_value(params) {
        Ok(client) => client,
        Err(e) => return Hello::Refuse(Response::error(id, rpc::INVALID_PARAMS, e.to_string())),
    };
    let refusal = |id, code, message| {
        let mut reply = Response::error(id, code, message);
        if let Some(error) = &mut reply.error {
            error.data = serde_json::to_value(Version::current()).ok();
        }
        reply
    };
    // Decided and recorded in one step, so no other `hello` can get in between.
    let mut decision = Hello::Ignore;
    state.send_modify(|state| {
        // A retiring daemon must not say so twice to the same client, which would take that
        // for an outdated install.
        if state.retiring {
        } else if client.protocol == PROTOCOL {
            state.greeted += 1;
            let Version { protocol, version } = Version::current();
            let reply = HelloReply {
                protocol,
                version,
                pid: std::process::id(),
            };
            decision = Hello::Welcome(Response::result(id, reply));
        } else if client.protocol > PROTOCOL && state.greeted == 0 {
            state.retiring = true;
            decision = Hello::Retire(refusal(id, rpc::RETIRING, "retiring"));
        } else {
            decision = Hello::Refuse(refusal(id, rpc::VERSION_MISMATCH, "version mismatch"));
        }
    });
    decision
}

fn handle(request: Request) -> Response {
    // No wildcard arm: an action without a handler must not compile.
    match AnyAction::decode(&request.method, request.params) {
        Ok(AnyAction::Ping(action)) => respond(request.id, action, ping),
        Err((code, message)) => Response::error(request.id, code, message),
    }
}

/// Holds every handler to the output type of its action.
fn respond<A: Action>(id: Value, action: A, handler: fn(A) -> A::Output) -> Response {
    Response::result(id, handler(action))
}

fn ping(Ping {}: Ping) -> Pong {
    Pong {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

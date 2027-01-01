//! The Finchpost daemon.
//!
//! It serves one data directory (`FINCHPOST_DIR`, or the platform default). Exit code 10
//! ([`EXIT_ALREADY_RUNNING`]) means another daemon already serves it, 1 is any other failure.
//!
//! It exits with 0 when no connection has been open and no work busy for 60 s
//! (`FINCHPOST_IDLE_MS`), unless it is set to start at login ([`autostart`]), or to make room
//! for a newer version. Clients and a login start it with `--background`. With an account it syncs
//! from the start; waiting for new mail is not busy.
//!
//! Retiring does not wait for busy work: async work is cut at its next await, blocking work
//! gets [`SHUTDOWN_GRACE`], then the process exits. So all work must be safe to cut off.

mod autostart;

use std::fs::{File, TryLockError};
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use finchpost_core::engine::{Busy, Engine};
use finchpost_core::store::with_store;
use finchpost_proto::rpc::{self, HelloReply, Request, Response, Version};
use finchpost_proto::transport::{self, Listener};
use finchpost_proto::{
    AccountAdd, AccountAdded, Action, AnyAction, Autostart, AutostartDisable, AutostartEnable,
    Conversation, EXIT_ALREADY_RUNNING, GetStatus, ListMail, Listing, Mail, PROTOCOL, Ping, Pong,
    ReadMail, ShowThread, Status, SyncMail, Synced, paths, text,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a retiring daemon waits for the client to close the connection.
const LINGER: Duration = Duration::from_secs(1);
/// For blocking work still running at exit. A client gives a newer daemon 10 s to start.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// What decides when the daemon exits.
#[derive(Default)]
struct State {
    /// Connections, with or without `hello`.
    open: usize,
    /// Connections past `hello`, less those that hung up while a request was running.
    greeted: usize,
    /// Background work under way. Puts off the idle exit, not retirement.
    busy: usize,
    /// Started at login and kept running: no idle exit.
    stay: bool,
    /// No more `hello` is answered.
    retiring: bool,
    /// The newer client has its answer, so exit now.
    retired: bool,
}

/// What handlers share. Cheap to clone.
#[derive(Clone)]
struct Daemon {
    state: watch::Sender<State>,
    engine: Arc<Engine>,
    /// The data directory.
    dir: PathBuf,
}

impl Daemon {
    /// Opens the store in `dir`. Blocks.
    fn new(dir: &Path, state: watch::Sender<State>) -> anyhow::Result<Daemon> {
        let counted = state.clone();
        let hook: Busy = Arc::new(move || Box::new(busy(&counted)));
        let engine = Arc::new(Engine::open(dir, hook)?);
        let dir = dir.to_owned();
        Ok(Daemon { state, engine, dir })
    }

    /// Takes over what the settings say about the daemon itself.
    async fn restore(&self) -> anyhow::Result<()> {
        let setting = with_store(self.engine.store(), |store| {
            store.setting(autostart::SETTING)
        });
        let stay = autostart::enabled(setting.await?);
        self.state.send_modify(|state| state.stay = stay);
        Ok(())
    }
}

/// For background work, such as a sync, that runs whether or not a client waits for it. Keep the
/// guard as long as the work runs. Requests need none: their connection is counted.
fn busy(state: &watch::Sender<State>) -> Count {
    state.send_modify(|state| state.busy += 1);
    Count(state.clone(), |state| state.busy -= 1)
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
    let Some(lock) = lock(&dir)? else {
        log(format_args!("already running for {}", dir.display()));
        return Ok(ExitCode::from(EXIT_ALREADY_RUNNING));
    };
    // Before there is a runtime to hold up.
    let (state, changes) = watch::channel(State::default());
    let daemon = Daemon::new(&dir, state)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let served = runtime.block_on(async {
        let listener = Listener::bind(&dir)?;
        daemon.restore().await?;
        // With an account, its sync starts now and not with the first `sync`.
        daemon.engine.start().await;
        let mut accepting = tokio::spawn(accept(listener, daemon));
        tokio::select! {
            // It only ends by panicking: fail, do not stay around unreachable.
            ended = &mut accepting => {
                ended?;
                anyhow::bail!("stopped accepting connections");
            }
            end = lifetime(changes, idle) => end?,
        }
        // One thread, so nothing was accepted since the decision. Closes the listener.
        accepting.abort();
        let _ = accepting.await;
        anyhow::Ok(())
    });
    // Still under the lock, so this cannot be the socket of a newer daemon. Not after a failure,
    // which may mean that what is there is not ours.
    let served = served.and_then(|()| Ok(transport::remove_socket(&dir)?));
    // Dropping the runtime would wait for blocking work however long it takes.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    // Released by the exit, not before: blocking work left over may still be writing.
    std::mem::forget(lock);
    served.map(|()| ExitCode::SUCCESS)
}

/// Returns once the daemon should exit.
async fn lifetime(mut changes: watch::Receiver<State>, idle: Duration) -> anyhow::Result<()> {
    loop {
        let (active, retired) = {
            let state = changes.borrow_and_update();
            let active = state.open > 0 || state.busy > 0 || state.stay;
            (active, state.retired)
        };
        if retired {
            return Ok(());
        }
        if active {
            changes.changed().await?;
        } else {
            match timeout(idle, changes.changed()).await {
                Ok(changed) => changed?,
                Err(_) => return Ok(()),
            }
        }
    }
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

async fn accept(mut listener: Listener, daemon: Daemon) {
    loop {
        match listener.accept().await {
            Ok(stream) => connection(stream, daemon.clone(), handle),
            // Usually out of file descriptors: wait, do not spin.
            Err(e) => {
                log(format_args!("accept: {e}"));
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Serves one connection in a task of its own. `handler` is [`handle`], except in tests.
fn connection<S, H, F>(stream: S, daemon: Daemon, handler: H)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Fn(Daemon, Request) -> F + Send + 'static,
    F: Future<Output = Response> + Send + 'static,
{
    daemon.state.send_modify(|state| state.open += 1);
    let open = Count(daemon.state.clone(), |state| state.open -= 1);
    tokio::spawn(async move {
        let _open = open;
        converse(BufReader::new(stream), daemon, handler).await;
    });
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

/// Takes back a count when dropped, also when the task panics. A count left behind would keep
/// the daemon from ever exiting.
struct Count(watch::Sender<State>, fn(&mut State));

impl Drop for Count {
    fn drop(&mut self) {
        self.0.send_modify(self.1);
    }
}

/// Any failure ends this connection only.
async fn converse<S, H, F>(mut stream: BufReader<S>, daemon: Daemon, handler: H)
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: Fn(Daemon, Request) -> F,
    F: Future<Output = Response>,
{
    let state = &daemon.state;
    // Only this wait is limited: a decision, once made, must be carried out.
    let Ok(Some(line)) = timeout(HELLO_TIMEOUT, next_line(&mut stream)).await else {
        return;
    };
    match hello(&line, state) {
        Hello::Welcome(reply) => {
            let greeted = Count(state.clone(), |state| state.greeted -= 1);
            if rpc::write_message(&mut stream, &reply).await.is_ok() {
                requests(&mut stream, &daemon, handler, greeted).await;
            }
        }
        Hello::Refuse(reply) => {
            let _ = rpc::write_message(&mut stream, &reply).await;
        }
        Hello::Retire(reply) => {
            // The client closes once it has the reply. Exiting earlier could lose it.
            let delivered = async {
                rpc::write_message(&mut stream, &reply).await?;
                rpc::read_line(&mut stream, rpc::MAX_LINE).await
            };
            let _ = timeout(LINGER, delivered).await;
            state.send_modify(|state| state.retired = true);
        }
        Hello::Ignore => {}
    }
}

async fn requests<S, H, F>(stream: &mut BufReader<S>, daemon: &Daemon, handler: H, greeted: Count)
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: Fn(Daemon, Request) -> F,
    F: Future<Output = Response>,
{
    let mut greeted = Some(greeted);
    while let Some(line) = next_line(stream).await {
        let reply = match Request::parse(&line) {
            Ok(request) => {
                let mut work = std::pin::pin!(handler(daemon.clone(), request));
                tokio::select! {
                    reply = &mut work => reply,
                    // The work goes on, and a client that only stopped sending gets its reply.
                    // One that left must not stand in the way of retirement.
                    () = hung_up(stream) => {
                        greeted.take();
                        work.await
                    }
                }
            }
            Err((code, message)) => Response::error(Value::Null, code, message),
        };
        if send(stream, reply).await.is_err() {
            return;
        }
    }
}

/// Returns once the client has closed its end. Never if it has sent more already, which stays
/// unread: then a hang-up goes unnoticed until the request is done.
async fn hung_up<S: AsyncRead + Unpin>(stream: &mut BufReader<S>) {
    if stream.fill_buf().await.is_ok_and(|sent| !sent.is_empty()) {
        std::future::pending::<()>().await;
    }
}

/// A reply over the cap becomes an error, as the client would not read it.
async fn send<W: AsyncWrite + Unpin>(writer: &mut W, reply: Response) -> std::io::Result<()> {
    // ponytail: a reply near the cap is serialised on the only thread.
    let mut line = serde_json::to_vec(&reply)?;
    // Or a client that reads slowly pins the reply twice.
    drop(reply.result);
    if line.len() > rpc::MAX_REPLY {
        let message = format!(
            "reply too large: {} bytes, the limit is {}",
            line.len(),
            rpc::MAX_REPLY
        );
        let error = Response::error(reply.id, rpc::ACTION_FAILED, message);
        line = serde_json::to_vec(&error)?;
    }
    rpc::write_line(writer, line).await
}

/// `None` once the connection is done for.
async fn next_line<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut BufReader<S>,
) -> Option<Vec<u8>> {
    match rpc::read_line(stream, rpc::MAX_LINE).await {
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

async fn handle(daemon: Daemon, request: Request) -> Response {
    let id = request.id;
    // No wildcard arm: an action without a handler must not compile.
    match AnyAction::decode(&request.method, request.params) {
        Ok(AnyAction::Ping(action)) => respond(id, daemon, action, ping).await,
        Ok(AnyAction::AccountAdd(action)) => respond(id, daemon, action, account_add).await,
        Ok(AnyAction::SyncMail(action)) => respond(id, daemon, action, sync).await,
        Ok(AnyAction::GetStatus(action)) => respond(id, daemon, action, status).await,
        Ok(AnyAction::ListMail(action)) => respond(id, daemon, action, ls).await,
        Ok(AnyAction::ReadMail(action)) => respond(id, daemon, action, read).await,
        Ok(AnyAction::ShowThread(action)) => respond(id, daemon, action, thread).await,
        Ok(AnyAction::AutostartEnable(action)) => {
            respond(id, daemon, action, autostart_enable).await
        }
        Ok(AnyAction::AutostartDisable(action)) => {
            respond(id, daemon, action, autostart_disable).await
        }
        Err((code, message)) => Response::error(id, code, message),
    }
}

/// Holds every handler to the output type of its action.
async fn respond<A: Action, F>(
    id: Value,
    daemon: Daemon,
    action: A,
    handler: impl FnOnce(Daemon, A) -> F,
) -> Response
where
    F: Future<Output = anyhow::Result<A::Output>>,
{
    match handler(daemon, action).await {
        Ok(output) => Response::result(id, output),
        // It can hold what a mail server sent, and goes to a terminal.
        Err(e) => Response::error(id, rpc::ACTION_FAILED, text::line(&format!("{e:#}"))),
    }
}

/// Blocking work goes in `spawn_blocking`: the runtime has one thread.
async fn ping(_: Daemon, Ping {}: Ping) -> anyhow::Result<Pong> {
    Ok(Pong {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

async fn account_add(daemon: Daemon, add: AccountAdd) -> anyhow::Result<AccountAdded> {
    let added = daemon.engine.account_add(add).await;
    // Also after a failure, which can have stopped the task of the account there was.
    daemon.engine.start().await;
    added
}

async fn sync(daemon: Daemon, SyncMail {}: SyncMail) -> anyhow::Result<Synced> {
    daemon.engine.sync().await
}

async fn status(daemon: Daemon, GetStatus {}: GetStatus) -> anyhow::Result<Status> {
    daemon.engine.status().await
}

async fn ls(daemon: Daemon, list: ListMail) -> anyhow::Result<Listing> {
    daemon.engine.ls(list).await
}

async fn read(daemon: Daemon, read: ReadMail) -> anyhow::Result<Mail> {
    daemon.engine.read(read).await
}

async fn thread(daemon: Daemon, show: ShowThread) -> anyhow::Result<Conversation> {
    daemon.engine.thread(show).await
}

async fn autostart_enable(daemon: Daemon, _: AutostartEnable) -> anyhow::Result<Autostart> {
    autostart::set(daemon, true).await
}

async fn autostart_disable(daemon: Daemon, _: AutostartDisable) -> anyhow::Result<Autostart> {
    autostart::set(daemon, false).await
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;

    use finchpost_proto::rpc::RpcError;
    use tempfile::TempDir;
    use tokio::io::{AsyncWriteExt, DuplexStream};
    use tokio::sync::Notify;

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(30);

    /// What the fake actions wait for and leave behind.
    #[derive(Clone, Default)]
    struct Fake {
        release: Arc<Notify>,
        finished: Arc<Notify>,
    }

    impl Fake {
        /// The real actions, plus some that fail, are large, wait or panic.
        fn handler(
            &self,
        ) -> impl Fn(Daemon, Request) -> std::pin::Pin<Box<dyn Future<Output = Response> + Send>>
        + Clone
        + Send
        + 'static {
            let fake = self.clone();
            move |daemon, request| {
                let fake = fake.clone();
                Box::pin(async move {
                    let id = request.id.clone();
                    match request.method.as_str() {
                        "fail" => {
                            respond(id, daemon, Ping {}, |_, _| async {
                                Err(anyhow::anyhow!("no such mail").context("reading"))
                            })
                            .await
                        }
                        "hostile" => {
                            respond(id, daemon, Ping {}, |_, _| async {
                                Err(anyhow::anyhow!("a\u{1b}[2Jb\r\nc\u{202e}"))
                            })
                            .await
                        }
                        "huge" => Response::result(id, "a".repeat(rpc::MAX_REPLY)),
                        "wait" => {
                            fake.release.notified().await;
                            fake.finished.notify_one();
                            Response::result(id, "waited")
                        }
                        "panic" => {
                            let _busy = busy(&daemon.state);
                            panic!("a handler panicked, as the test asked")
                        }
                        _ => handle(daemon, request).await,
                    }
                })
            }
        }
    }

    /// With a store of its own. No test here runs an account action, so none reaches a keychain.
    fn daemon() -> (Daemon, watch::Receiver<State>, TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let (state, changes) = watch::channel(State::default());
        let daemon = Daemon::new(&tmp.path().join("data"), state).unwrap();
        (daemon, changes, tmp)
    }

    struct Peer(BufReader<DuplexStream>);

    impl Peer {
        fn connect(daemon: &Daemon, fake: &Fake) -> Peer {
            let (client, server) = tokio::io::duplex(1 << 16);
            connection(server, daemon.clone(), fake.handler());
            Peer(BufReader::new(client))
        }

        async fn greeted(daemon: &Daemon, fake: &Fake) -> Peer {
            let mut peer = Peer::connect(daemon, fake);
            peer.hello(PROTOCOL).await.unwrap();
            peer
        }

        async fn hello(&mut self, protocol: u32) -> Result<Value, RpcError> {
            let params = serde_json::json!({ "protocol": protocol, "version": "9.9.9" });
            self.send(&Request::new(0, "hello", params)).await;
            self.recv().await
        }

        async fn send(&mut self, request: &Request) {
            rpc::write_message(&mut self.0, request).await.unwrap();
        }

        async fn recv(&mut self) -> Result<Value, RpcError> {
            let line = timeout(DEADLINE, rpc::read_line(&mut self.0, rpc::MAX_REPLY))
                .await
                .expect("no reply")
                .unwrap()
                .expect("connection closed");
            let response: Response = serde_json::from_slice(&line).unwrap();
            match response.error {
                Some(error) => Err(error),
                None => Ok(response.result.unwrap()),
            }
        }

        async fn call(&mut self, id: u64, method: &str) -> Result<Value, RpcError> {
            self.send(&Request::new(id, method, Value::Null)).await;
            self.recv().await
        }
    }

    async fn until(changes: &mut watch::Receiver<State>, done: impl Fn(&State) -> bool) {
        timeout(DEADLINE, changes.wait_for(done))
            .await
            .expect("state never got there")
            .unwrap();
    }

    #[tokio::test]
    async fn a_handler_error_is_a_reply_and_the_connection_stays() {
        let (daemon, _changes, _tmp) = daemon();
        let mut peer = Peer::greeted(&daemon, &Fake::default()).await;
        let error = peer.call(1, "fail").await.unwrap_err();
        assert_eq!(error.code, rpc::ACTION_FAILED);
        assert_eq!(error.message, "reading: no such mail");
        assert_eq!(
            peer.call(2, "ping").await.unwrap()["pid"],
            std::process::id()
        );
    }

    /// A handler error can hold what a server sent.
    #[tokio::test]
    async fn a_handler_error_has_no_control_characters() {
        let (daemon, _changes, _tmp) = daemon();
        let mut peer = Peer::greeted(&daemon, &Fake::default()).await;
        let error = peer.call(1, "hostile").await.unwrap_err();
        assert_eq!(error.message, "a[2Jbc");
    }

    #[tokio::test]
    async fn a_reply_over_the_cap_is_an_error_and_the_connection_stays() {
        let (daemon, _changes, _tmp) = daemon();
        let mut peer = Peer::greeted(&daemon, &Fake::default()).await;
        let error = peer.call(1, "huge").await.unwrap_err();
        assert_eq!(error.code, rpc::ACTION_FAILED);
        assert!(error.message.contains("reply too large"), "{error:?}");
        assert!(peer.call(2, "ping").await.is_ok());
    }

    #[tokio::test]
    async fn a_slow_request_does_not_stop_others() {
        let (daemon, _changes, _tmp) = daemon();
        let fake = Fake::default();
        let mut slow = Peer::greeted(&daemon, &fake).await;
        slow.send(&Request::new(1, "wait", Value::Null)).await;
        let mut other = Peer::greeted(&daemon, &fake).await;
        assert!(other.call(1, "ping").await.is_ok());
        fake.release.notify_one();
        assert_eq!(slow.recv().await.unwrap(), "waited");
    }

    #[tokio::test]
    async fn a_request_sent_before_the_previous_reply_is_answered_after_it() {
        let (daemon, _changes, _tmp) = daemon();
        let fake = Fake::default();
        let mut peer = Peer::greeted(&daemon, &fake).await;
        peer.send(&Request::new(1, "wait", Value::Null)).await;
        peer.send(&Request::new(2, "ping", Value::Null)).await;
        fake.release.notify_one();
        assert_eq!(peer.recv().await.unwrap(), "waited");
        assert!(peer.recv().await.unwrap()["pid"].is_u64());
    }

    #[tokio::test]
    async fn a_running_request_is_not_retired_away() {
        let (daemon, _changes, _tmp) = daemon();
        let fake = Fake::default();
        let mut peer = Peer::greeted(&daemon, &fake).await;
        peer.send(&Request::new(1, "wait", Value::Null)).await;
        let mut newer = Peer::connect(&daemon, &fake);
        let refusal = newer.hello(PROTOCOL + 1).await.unwrap_err();
        assert_eq!(refusal.code, rpc::VERSION_MISMATCH);
        fake.release.notify_one();
        assert_eq!(peer.recv().await.unwrap(), "waited");
    }

    /// Retirement looks at `greeted`: a client that has left must not stand in its way.
    #[tokio::test]
    async fn a_client_that_leaves_lets_go_of_greeted_while_the_work_goes_on() {
        let (daemon, mut changes, _tmp) = daemon();
        let fake = Fake::default();
        let mut peer = Peer::greeted(&daemon, &fake).await;
        peer.send(&Request::new(1, "wait", Value::Null)).await;
        drop(peer);

        until(&mut changes, |state| state.greeted == 0).await;
        assert_eq!(changes.borrow().open, 1);
        fake.release.notify_one();
        timeout(DEADLINE, fake.finished.notified()).await.unwrap();
        until(&mut changes, |state| state.open == 0).await;
    }

    #[tokio::test]
    async fn a_client_that_only_stops_sending_still_gets_its_reply() {
        let (daemon, mut changes, _tmp) = daemon();
        let fake = Fake::default();
        let mut peer = Peer::greeted(&daemon, &fake).await;
        peer.send(&Request::new(1, "wait", Value::Null)).await;
        peer.0.shutdown().await.unwrap();

        until(&mut changes, |state| state.greeted == 0).await;
        fake.release.notify_one();
        assert_eq!(peer.recv().await.unwrap(), "waited");
    }

    #[tokio::test]
    async fn a_panicking_handler_ends_its_connection_and_releases_the_counts() {
        let (daemon, mut changes, _tmp) = daemon();
        let mut peer = Peer::greeted(&daemon, &Fake::default()).await;
        peer.send(&Request::new(1, "panic", Value::Null)).await;
        let read = rpc::read_line(&mut peer.0, rpc::MAX_REPLY);
        assert!(timeout(DEADLINE, read).await.unwrap().unwrap().is_none());
        until(&mut changes, |state| state.open + state.busy == 0).await;
    }

    #[tokio::test]
    async fn a_daemon_that_starts_at_login_has_no_idle_exit_but_still_retires() {
        let (daemon, changes, _tmp) = daemon();
        let idle = Duration::from_millis(20);
        daemon.state.send_modify(|state| state.stay = true);
        let mut end = std::pin::pin!(lifetime(changes.clone(), idle));
        assert!(timeout(idle * 10, &mut end).await.is_err());
        // Turned off while it waits.
        daemon.state.send_modify(|state| state.stay = false);
        timeout(DEADLINE, &mut end).await.unwrap().unwrap();

        daemon.state.send_modify(|state| state.stay = true);
        let mut newer = Peer::connect(&daemon, &Fake::default());
        let refusal = newer.hello(PROTOCOL + 1).await.unwrap_err();
        assert_eq!(refusal.code, rpc::RETIRING);
        drop(newer);
        timeout(DEADLINE, lifetime(changes, idle))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn busy_work_prevents_the_idle_exit_but_not_retirement() {
        let (daemon, changes, _tmp) = daemon();
        let idle = Duration::from_millis(20);
        let guard = busy(&daemon.state);
        let mut end = std::pin::pin!(lifetime(changes.clone(), idle));
        assert!(timeout(idle * 10, &mut end).await.is_err());
        drop(guard);
        timeout(DEADLINE, &mut end).await.unwrap().unwrap();

        let _busy = busy(&daemon.state);
        let mut newer = Peer::connect(&daemon, &Fake::default());
        let refusal = newer.hello(PROTOCOL + 1).await.unwrap_err();
        assert_eq!(refusal.code, rpc::RETIRING);
        drop(newer);
        timeout(DEADLINE, lifetime(changes, idle))
            .await
            .unwrap()
            .unwrap();
    }
}

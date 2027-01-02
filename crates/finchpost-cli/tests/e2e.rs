//! End to end: the real `finchpost` against a real (or fake) `finchpostd`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use finchpost_proto::client::Client;
use finchpost_proto::rpc::MAX_LINE;
use finchpost_proto::transport::{self, ClientStream, Listener};
use finchpost_proto::{EXIT_ALREADY_RUNNING, PROTOCOL};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::runtime::Runtime;
use tokio::time::timeout;

// Only debug builds have a keychain other than the real one, which no test may touch.
#[cfg(debug_assertions)]
mod account;
#[cfg(debug_assertions)]
#[path = "../../finchpost-core/tests/common/mod.rs"]
mod common;
#[cfg(debug_assertions)]
mod mail;

/// For reads, writes and waits in the tests. Longer than the deadline of the client.
const DEADLINE: Duration = Duration::from_secs(30);
/// An idle time no daemon reaches during a test.
const LONG_IDLE_MS: &str = "30000";

fn daemon_exe() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_finchpost"))
        .with_file_name(format!("finchpostd{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.exists(),
        "{} is missing, run `cargo build --workspace` first",
        path.display()
    );
    path
}

/// A temporary directory and the data directory inside it. Dropping it ends a daemon that a
/// client left running there, by claiming to be a newer client.
struct TestDir {
    tmp: TempDir,
    dir: PathBuf,
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let end = Instant::now() + Duration::from_secs(5);
        let runtime = runtime();
        while Instant::now() < end {
            match runtime.block_on(transport::connect(&self.dir)) {
                Ok(stream) => runtime.block_on(async {
                    let mut stream = BufReader::new(stream);
                    let line = format!("{}\n", hello(PROTOCOL + 1));
                    let _ = stream.get_mut().write_all(line.as_bytes()).await;
                    let mut reply = String::new();
                    let read = stream.read_line(&mut reply);
                    let _ = timeout(Duration::from_secs(1), read).await;
                }),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            // Also lets a closed Windows pipe finish closing.
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
        }
    }
}

fn data_dir_at(sub: &str) -> (TestDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(sub);
    let guard = TestDir {
        tmp,
        dir: dir.clone(),
    };
    (guard, dir)
}

/// A data directory that does not exist yet.
fn data_dir() -> (TestDir, PathBuf) {
    data_dir_at("d")
}

/// Held while a test starts a process or writes an executable. Otherwise a process started by
/// one test can inherit a handle of another (macOS pipes, `ETXTBSY` on Linux).
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_locked(command: &mut Command) -> Child {
    let _guard = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    command.spawn().unwrap()
}

/// `finchpost`, as a user would run it.
fn command(exe: impl AsRef<Path>, dir: impl AsRef<Path>) -> Command {
    let mut command = Command::new(exe.as_ref());
    command
        .env("FINCHPOST_DIR", dir.as_ref())
        .env("FINCHPOST_IDLE_MS", LONG_IDLE_MS)
        // The daemon it starts inherits this, and so stays away from the real keychain.
        .env("FINCHPOST_KEYCHAIN", "memory")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// `finchpost ping`.
fn ping_command(exe: impl AsRef<Path>, dir: impl AsRef<Path>) -> Command {
    let mut command = command(exe, dir);
    command.arg("ping");
    command
}

fn cli(dir: impl AsRef<Path>) -> Command {
    ping_command(env!("CARGO_BIN_EXE_finchpost"), dir)
}

/// Collects the output, and fails instead of hanging if something keeps the pipes open.
fn finish(child: Child) -> Output {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || sender.send(child.wait_with_output()));
    receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("finchpost, or something holding its output, is still running")
        .unwrap()
}

fn output(command: &mut Command) -> Output {
    finish(spawn_locked(command))
}

fn ping(dir: &Path, args: &[&str]) -> Output {
    output(cli(dir).args(args))
}

/// The pid in the reply to a successful `ping --json`.
fn pid_of(out: &Output) -> u64 {
    assert!(out.status.success(), "{}", stderr(out));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    reply["pid"].as_u64().unwrap()
}

fn ping_pid(dir: &Path) -> u64 {
    pid_of(&ping(dir, &["--json"]))
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A daemon this test started, killed and reaped on drop.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_with_idle(dir: &Path, idle_ms: &str) -> Daemon {
    Daemon(spawn_locked(
        Command::new(daemon_exe())
            .env("FINCHPOST_DIR", dir)
            .env("FINCHPOST_IDLE_MS", idle_ms)
            .env("FINCHPOST_KEYCHAIN", "memory")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    ))
}

fn spawn(dir: &Path) -> Daemon {
    spawn_with_idle(dir, LONG_IDLE_MS)
}

fn wait_exit(daemon: &mut Daemon) -> (Option<i32>, String) {
    let end = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            let mut err = String::new();
            daemon
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            return (status.code(), err);
        }
        assert!(Instant::now() < end, "daemon did not exit");
        sleep(Duration::from_millis(10));
    }
}

/// Starts a daemon and waits until it answers. Not with `ping`, which would start its own.
fn start(dir: &Path) -> Daemon {
    let mut daemon = spawn(dir);
    let end = Instant::now() + DEADLINE;
    let runtime = runtime();
    while runtime.block_on(transport::connect(dir)).is_err() {
        if daemon.0.try_wait().unwrap().is_some() {
            panic!("daemon exited early: {:?}", wait_exit(&mut daemon));
        }
        assert!(Instant::now() < end, "daemon did not become ready");
        sleep(Duration::from_millis(10));
    }
    let mut client = Raw::connect(dir);
    assert_eq!(client.hello(PROTOCOL)["result"]["pid"], daemon.0.id());
    client.close();
    daemon
}

/// Waits until no daemon holds the lock of `dir`.
fn wait_gone(dir: &Path) {
    let end = Instant::now() + DEADLINE;
    loop {
        let lock = File::options()
            .write(true)
            .open(dir.join("finchpostd.lock"));
        if lock.unwrap().try_lock().is_ok() {
            return;
        }
        assert!(Instant::now() < end, "daemon did not exit");
        sleep(Duration::from_millis(10));
    }
}

fn assert_no_socket(dir: &Path) {
    if cfg!(unix) {
        assert!(!dir.join("finchpostd.sock").exists(), "socket left behind");
    }
}

fn assert_ping(dir: &Path, daemon: &Daemon) {
    let out = ping(dir, &["--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        reply,
        json!({ "pid": daemon.0.id(), "version": env!("CARGO_PKG_VERSION") })
    );
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// One end of a connection, driven by hand. The stream comes first, to be dropped first.
struct Raw<S = ClientStream>(BufReader<S>, Arc<Runtime>);

impl Raw {
    fn connect(dir: &Path) -> Raw {
        Raw::connect_while(dir, |kind| kind == ErrorKind::WouldBlock)
    }

    /// For a daemon that may still be starting.
    fn wait_for(dir: &Path) -> Raw {
        Raw::connect_while(dir, |_| true)
    }

    fn connect_while(dir: &Path, retry: impl Fn(ErrorKind) -> bool) -> Raw {
        let runtime = Arc::new(runtime());
        let end = Instant::now() + DEADLINE;
        let stream = loop {
            match runtime.block_on(transport::connect(dir)) {
                Ok(stream) => break stream,
                // A busy Windows pipe, until the daemon has made the next instance.
                Err(e) if retry(e.kind()) && Instant::now() < end => {
                    sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("connect: {e}"),
            }
        };
        Raw(BufReader::new(stream), runtime)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Raw<S> {
    /// Drops the connection and lets the runtime finish closing it, which Windows needs.
    fn close(self) {
        let Raw(stream, runtime) = self;
        drop(stream);
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let stream = self.0.get_mut();
        self.1
            .block_on(async { timeout(DEADLINE, stream.write_all(bytes)).await })
            .expect("write timed out")
    }

    fn send(&mut self, line: &str) {
        self.write(format!("{line}\n").as_bytes()).unwrap();
    }

    /// The next line from the peer, or `None` once it has closed the connection.
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        let stream = &mut self.0;
        let read = self
            .1
            .block_on(async { timeout(DEADLINE, stream.read_line(&mut line)).await })
            .expect("read timed out");
        match read {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap()),
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
                None
            }
            Err(e) => panic!("read: {e}"),
        }
    }

    fn call(&mut self, line: &str) -> Value {
        self.send(line);
        self.recv().expect("connection closed without a reply")
    }

    fn hello(&mut self, protocol: u32) -> Value {
        self.call(&hello(protocol))
    }
}

fn hello(protocol: u32) -> String {
    json!({ "jsonrpc": "2.0", "id": 0, "method": "hello",
            "params": { "protocol": protocol, "version": "9.9.9", "added_later": true } })
    .to_string()
}

const PING: &str = r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{}}"#;

#[test]
fn ping_prints_pid_and_version_as_text_and_json() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    let out = ping(&dir, &[]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "finchpostd {} (pid {})\n",
            env!("CARGO_PKG_VERSION"),
            daemon.0.id()
        )
    );
    assert_ping(&dir, &daemon);
}

/// Also the handle inheritance test on Windows: a daemon that kept the pipes of its client open
/// would keep `output` waiting.
#[test]
fn ping_starts_a_daemon_that_outlives_it() {
    let (_tmp, dir) = data_dir();
    assert!(!dir.exists());

    let first = ping_pid(&dir);
    assert_eq!(ping_pid(&dir), first);
    #[cfg(unix)]
    {
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn a_relative_data_directory_works() {
    let (tmp, dir) = data_dir_at("rel/d");
    let out = output(cli("rel/d").arg("--json").current_dir(tmp.tmp.path()));
    assert_eq!(pid_of(&out), ping_pid(&dir));
}

#[test]
fn ten_clients_at_once_reach_one_daemon() {
    let (_tmp, dir) = data_dir();
    let clients: Vec<Child> = (0..10)
        .map(|_| spawn_locked(cli(&dir).arg("--json")))
        .collect();
    let pids: Vec<u64> = clients
        .into_iter()
        .map(|client| pid_of(&finish(client)))
        .collect();
    assert!(pids.iter().all(|pid| *pid == pids[0]), "{pids:?}");
}

#[test]
fn an_idle_daemon_exits_but_not_while_a_client_is_connected() {
    let (_tmp, dir) = data_dir();
    // Long enough that a busy runner connects before the daemon gives up.
    let mut daemon = spawn_with_idle(&dir, "2000");
    let mut greeted = Raw::wait_for(&dir);
    greeted.hello(PROTOCOL);

    sleep(Duration::from_millis(2500));
    assert!(daemon.0.try_wait().unwrap().is_none());
    assert_eq!(greeted.call(PING)["result"]["pid"], daemon.0.id());
    // A connection that has not said hello counts too, until its 5 s are up.
    let silent = Raw::connect(&dir);
    greeted.close();
    sleep(Duration::from_millis(2500));
    assert!(daemon.0.try_wait().unwrap().is_none());
    silent.close();

    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    assert_no_socket(&dir);
}

/// The daemon refuses, as a start at login would not know `FINCHPOST_DIR`. The home folder is
/// moved as well, and systemd cut off, so that a broken check could only write into the temporary
/// directory. Not on Windows, where nothing moves the `Run` key.
#[cfg(unix)]
#[test]
fn autostart_is_refused_for_a_data_directory_that_is_not_the_default() {
    let (tmp, dir) = data_dir();
    let home = tmp.tmp.path().join("home");
    for verb in ["enable", "disable"] {
        let out = output(
            command(env!("CARGO_BIN_EXE_finchpost"), &dir)
                .args(["autostart", verb])
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &home)
                .env("XDG_RUNTIME_DIR", &home)
                .env_remove("DBUS_SESSION_BUS_ADDRESS"),
        );
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        let error = stderr(&out);
        assert!(error.contains("default data directory"), "{error}");
    }
    assert!(!home.exists(), "something was written");
}

/// The setting is what `autostart enable` saves.
#[test]
fn a_daemon_that_starts_at_login_stays_until_a_newer_client_comes() {
    let (_tmp, dir) = data_dir();
    finchpost_core::store::Store::open(&dir)
        .unwrap()
        .set_setting("autostart", "1")
        .unwrap();
    let mut daemon = spawn_with_idle(&dir, "100");
    // Up, and then unused for ten idle times.
    Raw::wait_for(&dir).close();
    sleep(Duration::from_secs(1));
    assert!(daemon.0.try_wait().unwrap().is_none(), "the daemon left");
    retire(&dir).close();
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn a_daemon_nobody_connects_to_exits() {
    let (_tmp, dir) = data_dir();
    let (code, err) = wait_exit(&mut spawn_with_idle(&dir, "200"));
    assert_eq!(code, Some(0), "{err}");
    assert_no_socket(&dir);
}

#[test]
fn pings_around_the_idle_exit_never_fail() {
    let (_tmp, dir) = data_dir();
    let mut pids = HashSet::new();
    for i in 0..30 {
        let out = output(cli(&dir).arg("--json").env("FINCHPOST_IDLE_MS", "150"));
        pids.insert(pid_of(&out));
        // 120 to 180 ms, so the next ping arrives just before, during or after the exit.
        sleep(Duration::from_millis(120 + i * 23 % 61));
    }
    assert!(pids.len() > 1, "the daemon never went idle");
}

#[test]
fn a_daemon_that_fails_at_startup_is_reported_at_once() {
    let (_tmp, dir) = data_dir();
    let (code, err) = wait_exit(&mut spawn_with_idle(&dir, "soon"));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("FINCHPOST_IDLE_MS"), "{err}");

    let out = output(cli(&dir).env("FINCHPOST_IDLE_MS", "soon"));
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(": 1)"), "{err}");
    assert!(err.contains("in a terminal"), "{err}");
}

#[test]
fn without_a_finchpostd_binary_ping_names_the_missing_path() {
    let (_tmp, dir) = data_dir();
    let bin = tempfile::tempdir().unwrap();
    let exe = bin
        .path()
        .join(format!("finchpost{}", std::env::consts::EXE_SUFFIX));
    {
        let _guard = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        fs::copy(env!("CARGO_BIN_EXE_finchpost"), &exe).unwrap();
    }

    let out = output(&mut ping_command(&exe, &dir));
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let err = stderr(&out);
    let folder = bin.path().file_name().unwrap().to_str().unwrap();
    assert!(err.contains(folder) && err.contains("finchpostd"), "{err}");
}

/// macOS reports the path of the link, not of the program, as the running executable.
#[cfg(unix)]
#[test]
fn a_symlinked_finchpost_finds_its_finchpostd() {
    let (_tmp, dir) = data_dir();
    let bin = tempfile::tempdir().unwrap();
    let link = bin.path().join("finchpost");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_finchpost"), &link).unwrap();

    pid_of(&output(ping_command(&link, &dir).arg("--json")));
}

#[test]
fn a_second_daemon_exits_and_the_first_keeps_answering() {
    let (_tmp, dir) = data_dir();
    let first = start(&dir);

    let (code, err) = wait_exit(&mut spawn(&dir));
    assert_eq!(code, Some(EXIT_ALREADY_RUNNING.into()), "{err}");
    assert!(err.contains("already running"), "{err}");
    assert_ping(&dir, &first);
}

#[test]
fn a_new_daemon_works_after_a_hard_kill() {
    let (_tmp, dir) = data_dir();
    let mut daemon = start(&dir);
    let old = u64::from(daemon.0.id());
    // The handle stays until the end, so that Windows cannot give the pid to the next daemon.
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    #[cfg(unix)]
    assert!(
        dir.join("finchpostd.sock").exists(),
        "the socket should be stale"
    );
    assert_ne!(ping_pid(&dir), old);

    // The same with a client still connected to the killed daemon.
    let (_tmp, dir) = data_dir();
    let mut daemon = start(&dir);
    let old = u64::from(daemon.0.id());
    let mut client = Raw::connect(&dir);
    client.hello(PROTOCOL);
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    assert_ne!(ping_pid(&dir), old);
    assert!(client.recv().is_none());
}

/// The pipe name comes from the directory itself, not from how its path is written.
#[cfg(windows)]
#[test]
fn another_spelling_of_the_directory_finds_the_same_daemon() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    let upper = PathBuf::from(dir.to_str().unwrap().to_uppercase());
    assert_ping(&upper, &daemon);
    assert_ping(&dir.join("."), &daemon);
}

#[cfg(unix)]
#[test]
fn startup_preserves_a_regular_file_at_the_socket_path() {
    let (_tmp, dir) = data_dir();
    transport::prepare_data_dir(&dir).unwrap();
    let path = dir.join("finchpostd.sock");
    fs::write(&path, b"keep me").unwrap();

    let (code, err) = wait_exit(&mut spawn_with_idle(&dir, "100"));
    assert_eq!(fs::read(path).unwrap(), b"keep me");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("finchpostd.sock"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_data_directory_open_to_others_is_refused() {
    let (_tmp, dir) = data_dir();
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

    let (code, err) = wait_exit(&mut spawn(&dir));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("chmod 700"), "{err}");

    let out = ping(&dir, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("chmod 700"), "{}", stderr(&out));
    assert!(!dir.join("finchpostd.sock").exists());
}

#[cfg(unix)]
#[test]
fn a_data_directory_of_another_user_is_refused() {
    let (tmp, _) = data_dir();
    let dir = Path::new("/usr");
    if fs::metadata(dir).unwrap().uid() == fs::metadata(tmp.tmp.path()).unwrap().uid() {
        return; // running as root
    }

    let (code, err) = wait_exit(&mut spawn(dir));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("another user"), "{err}");

    let out = ping(dir, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("another user"), "{}", stderr(&out));
}

#[test]
fn a_closed_stdout_is_an_error_not_a_panic() {
    let (_tmp, dir) = data_dir();
    let _daemon = start(&dir);
    let child = {
        // Or a process started by another test could hold on to the reading end.
        let _guard = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        cli(&dir).stdout(writer).spawn().unwrap()
    };
    let out = finish(child);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[cfg(unix)]
#[test]
fn a_too_long_socket_path_is_a_clear_error() {
    let (_tmp, dir) = data_dir();
    let dir = dir.join("x".repeat(120));

    let (code, err) = wait_exit(&mut spawn(&dir));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("too long"), "{err}");

    let out = ping(&dir, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("too long"), "{}", stderr(&out));
}

/// `hello` from a client with another protocol, and the expected error.
fn refused(dir: &Path, protocol: u32, code: i64) -> Raw {
    let mut client = Raw::connect(dir);
    let reply = client.hello(protocol);
    assert_eq!(reply["error"]["code"], code, "{reply}");
    assert_eq!(
        reply["error"]["data"],
        json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") }),
        "{reply}"
    );
    client
}

const MISMATCH: i64 = -32001;
const RETIRING: i64 = -32002;

/// `hello` from a newer client to a daemon whose other clients have gone. It may not have noticed
/// that yet, and then it says "mismatch", so this asks again.
fn retire(dir: &Path) -> Raw {
    let end = Instant::now() + DEADLINE;
    loop {
        let mut client = Raw::connect(dir);
        let reply = client.hello(PROTOCOL + 1);
        if reply["error"]["code"] == MISMATCH && Instant::now() < end {
            client.close();
            continue;
        }
        assert_eq!(reply["error"]["code"], RETIRING, "{reply}");
        assert_eq!(
            reply["error"]["data"],
            json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") }),
            "{reply}"
        );
        return client;
    }
}

#[test]
fn an_unused_daemon_retires_for_a_newer_client() {
    let (_tmp, dir) = data_dir();
    let mut daemon = start(&dir);
    assert!(refused(&dir, PROTOCOL - 1, MISMATCH).recv().is_none());

    // Connections that are not past hello do not keep it.
    let mut late = Raw::connect(&dir);
    // Kept open: the daemon must not wait for it forever.
    let _newer = retire(&dir);
    // No second "retiring", which the same client would take for an outdated install. The write
    // fails if the daemon is gone already.
    let _ = late.write(format!("{}\n", hello(PROTOCOL + 1)).as_bytes());
    assert!(late.recv().is_none());

    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    assert_no_socket(&dir);
}

#[test]
fn a_busy_daemon_refuses_a_newer_client_and_keeps_serving() {
    let (_tmp, dir) = data_dir();
    let mut daemon = start(&dir);
    let mut holder = Raw::connect(&dir);
    holder.hello(PROTOCOL);

    for protocol in [PROTOCOL + 1, PROTOCOL - 1] {
        assert!(refused(&dir, protocol, MISMATCH).recv().is_none());
    }
    assert_ping(&dir, &daemon);
    assert_eq!(holder.call(PING)["result"]["pid"], daemon.0.id());

    // An older client never replaces it, also when it is unused.
    holder.close();
    assert!(refused(&dir, PROTOCOL - 1, MISMATCH).recv().is_none());
    let _newer = retire(&dir);
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    wait_gone(&dir);
}

fn reply_error(code: i64, protocol: u32) -> Value {
    json!({ "jsonrpc": "2.0", "id": 0, "error": {
        "code": code, "message": "refused",
        "data": { "protocol": protocol, "version": "7.7.7", "added_later": true } } })
}

fn reply_hello(protocol: u32) -> Value {
    json!({ "jsonrpc": "2.0", "id": 0,
        "result": { "protocol": protocol, "version": "7.7.7", "pid": 1, "added_later": true } })
}

fn assert_mismatch(replies: Vec<Vec<Value>>, text: &str) {
    let out = ping_fake_daemon(replies);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(text), "{err}");
    assert!(err.contains("7.7.7"), "{err}");
    assert!(err.contains(env!("CARGO_PKG_VERSION")), "{err}");
}

#[test]
fn a_daemon_that_stays_old_after_retiring_is_outdated() {
    let retiring = vec![reply_error(RETIRING, PROTOCOL - 1)];
    assert_mismatch(
        vec![retiring.clone(), retiring],
        "installed finchpostd is outdated",
    );
}

#[test]
fn after_retiring_the_client_connects_again() {
    let pong = json!({ "jsonrpc": "2.0", "id": 1, "result": { "pid": 42, "version": "7.7.7" } });
    let out = ping_fake_daemon(vec![
        vec![reply_error(RETIRING, PROTOCOL - 1)],
        vec![reply_hello(PROTOCOL), pong],
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stdout, b"finchpostd 7.7.7 (pid 42)\n");
}

#[test]
fn ping_rejects_replies_for_another_request_or_protocol() {
    let pong = json!({ "pid": 42, "version": "7.7.7" });
    for reply in [
        json!({ "jsonrpc": "2.0", "id": 0, "result": pong }),
        json!({ "jsonrpc": "1.0", "id": 1, "result": pong }),
    ] {
        let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL), reply]]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert!(out.stdout.is_empty());
    }
}

/// Requests are limited to [`MAX_LINE`], replies are not.
#[test]
fn a_reply_longer_than_a_request_may_be_is_read() {
    let version = "7".repeat(2 * MAX_LINE);
    let pong = json!({ "jsonrpc": "2.0", "id": 1, "result": { "pid": 42, "version": version } });
    let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL), pong]]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        out.stdout,
        format!("finchpostd {version} (pid 42)\n").as_bytes()
    );
}

#[test]
fn a_failed_action_exits_1_with_its_message() {
    let error = json!({ "code": -32000, "message": "no such mail" });
    let reply = json!({ "jsonrpc": "2.0", "id": 1, "error": error });
    let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL), reply]]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("no such mail"), "{}", stderr(&out));
}

/// The daemon answers a line it could not read under a null id.
#[test]
fn an_error_without_a_request_id_is_shown_but_a_result_is_not() {
    let error = json!({ "code": -32700, "message": "line too long" });
    let reply = json!({ "jsonrpc": "2.0", "id": null, "error": error });
    let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL), reply]]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("line too long"), "{}", stderr(&out));

    let pong = json!({ "pid": 42, "version": "7.7.7" });
    let reply = json!({ "jsonrpc": "2.0", "id": null, "result": pong });
    let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL), reply]]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[test]
fn a_too_long_request_is_refused_before_it_is_sent() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);
    runtime().block_on(async {
        let mut client = Client::connect(&dir).await.unwrap();
        let params = json!({ "ignored": "a".repeat(MAX_LINE) });
        let error = client.call::<Value>("ping", params).await.unwrap_err();
        assert!(error.to_string().contains("request too long"), "{error}");
        // Nothing was sent, so the connection still works.
        let pong: Value = client.call("ping", json!({})).await.unwrap();
        assert_eq!(pong["pid"], daemon.0.id());
    });
}

#[test]
fn ping_exits_4_on_a_version_mismatch() {
    assert_mismatch(
        vec![vec![reply_error(MISMATCH, PROTOCOL - 1)]],
        "close other Finchpost clients",
    );
    for reply in [
        reply_error(MISMATCH, PROTOCOL + 1),
        reply_hello(PROTOCOL + 1),
    ] {
        assert_mismatch(vec![vec![reply]], "this client is outdated");
    }
}

/// A connection lost before the `hello` reply is tried again. After it, nothing is resent.
#[test]
fn a_lost_connection_is_retried_before_hello_and_an_error_after() {
    let pong = json!({ "jsonrpc": "2.0", "id": 1, "result": { "pid": 42, "version": "7.7.7" } });
    let out = ping_fake_daemon(vec![vec![], vec![reply_hello(PROTOCOL), pong]]);
    assert!(out.status.success(), "{}", stderr(&out));

    let out = ping_fake_daemon(vec![vec![reply_hello(PROTOCOL)]]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

/// Holds the daemon lock, so a daemon that the client starts leaves the endpoint alone.
fn fake_daemon(dir: &Path) -> (File, Listener, Arc<Runtime>) {
    transport::prepare_data_dir(dir).unwrap();
    let lock = File::create(dir.join("finchpostd.lock")).unwrap();
    lock.try_lock().unwrap();
    let runtime = Arc::new(runtime());
    let listener = {
        let _guard = runtime.enter();
        Listener::bind(dir).unwrap()
    };
    (lock, listener, runtime)
}

/// Pings a fake daemon. For each connection, it answers one request with each reply, then reads
/// one more and closes.
fn ping_fake_daemon(connections: Vec<Vec<Value>>) -> Output {
    let (_tmp, dir) = data_dir();
    let (_lock, mut listener, runtime) = fake_daemon(&dir);
    let fake = thread::spawn(move || {
        for replies in connections {
            let stream = runtime
                .block_on(async { timeout(DEADLINE, listener.accept()).await })
                .expect("nothing connected")
                .unwrap();
            let mut client = Raw(BufReader::new(stream), runtime.clone());
            for reply in replies {
                client.recv().unwrap();
                client.send(&reply.to_string());
            }
            client.recv();
            client.close();
        }
    });

    let out = ping(&dir, &[]);
    fake.join().unwrap();
    out
}

/// The deadline covers the wait for the `hello` reply.
#[test]
fn a_daemon_that_never_answers_exits_3_at_the_deadline() {
    let (_tmp, dir) = data_dir();
    let _fake = fake_daemon(&dir);

    let started = Instant::now();
    let out = ping(&dir, &[]);
    let waited = started.elapsed();
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stderr(&out).contains("10 s"), "{}", stderr(&out));
    assert!(waited >= Duration::from_secs(9), "{waited:?}");
    assert!(waited < Duration::from_secs(15), "{waited:?}");
}

#[test]
fn the_daemon_survives_hostile_input() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    // Oversized line. The daemon may close while we are still writing.
    for greeted in [false, true] {
        let mut client = Raw::connect(&dir);
        if greeted {
            client.hello(PROTOCOL);
        }
        let _ = client.write(&vec![b'a'; 2 << 20]);
        assert_eq!(client.recv().unwrap()["error"]["code"], -32700);
        assert!(client.recv().is_none());
        assert_ping(&dir, &daemon);
    }

    // Anything but a valid hello first: an error, then the connection is closed.
    for first in [
        "{nonsense",
        PING,
        "[]",
        r#"{"jsonrpc":"2.0","id":0,"method":"hello"}"#,
    ] {
        let mut client = Raw::connect(&dir);
        assert!(client.call(first)["error"].is_object(), "{first}");
        assert!(client.recv().is_none(), "{first}");
        assert_ping(&dir, &daemon);
    }

    // After hello an error leaves the connection usable.
    let mut client = Raw::connect(&dir);
    assert_eq!(client.hello(PROTOCOL)["result"]["pid"], daemon.0.id());
    assert_eq!(client.call("{nonsense")["error"]["code"], -32700);
    assert_eq!(client.call(r#"{"id":1}"#)["error"]["code"], -32600);
    // A JSON array is not a request, even with the fields in order.
    let array = client.call(r#"["2.0",1,"ping",{}]"#);
    assert_eq!(array["error"]["code"], -32600, "{array}");
    let unknown = client.call(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#);
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(unknown["id"], 3);
    assert_eq!(client.call(PING)["result"]["pid"], daemon.0.id());
    assert_ping(&dir, &daemon);
}

#[test]
fn a_silent_connection_is_dropped() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    let opened = Instant::now();
    let mut silent = Raw::connect(&dir);
    // A Windows pipe is busy until the daemon has made the next instance.
    while cfg!(windows) && !ping(&dir, &[]).status.success() && opened.elapsed() < DEADLINE {
        sleep(Duration::from_millis(10));
    }
    assert_ping(&dir, &daemon);
    assert!(silent.recv().is_none());
    assert!(
        opened.elapsed() >= Duration::from_secs(4),
        "{:?}",
        opened.elapsed()
    );
    assert_ping(&dir, &daemon);
}

#[test]
fn help_lists_the_actions_with_their_help_text() {
    let out = output(
        Command::new(env!("CARGO_BIN_EXE_finchpost"))
            .arg("--help")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    let help = String::from_utf8_lossy(&out.stdout);
    let listed = help.lines().any(|line| {
        line.split_whitespace()
            .eq("ping Check that the daemon is running".split_whitespace())
    });
    assert!(out.status.success() && listed, "{help}");
}

#[test]
fn an_unknown_subcommand_or_none_is_a_usage_error() {
    for args in [&["nope"][..], &[]] {
        let out = output(
            Command::new(env!("CARGO_BIN_EXE_finchpost"))
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    }
}

#[test]
fn ping_with_bad_params_is_refused() {
    let (_guard, dir) = data_dir();
    let daemon = start(&dir);
    let mut client = Raw::connect(&dir);
    client.hello(PROTOCOL);
    let reply = client.call(r#"{"jsonrpc":"2.0","id":4,"method":"ping","params":[]}"#);
    assert_eq!(reply["error"]["code"], -32602);
    let reply = client.call(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#);
    assert_eq!(reply["result"]["pid"], daemon.0.id());
}

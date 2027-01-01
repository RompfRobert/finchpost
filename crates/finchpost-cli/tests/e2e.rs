//! End to end: the real `finchpost` against a real (or fake) `finchpostd`.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use finchpost_proto::{EXIT_ALREADY_RUNNING, PROTOCOL};
use serde_json::{Value, json};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(10);

fn daemon_exe() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_finchpost")).with_file_name("finchpostd");
    assert!(
        path.exists(),
        "{} is missing, run `cargo build --workspace` first",
        path.display()
    );
    path
}

/// A data directory that does not exist yet, inside its own temporary directory.
fn data_dir() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("d");
    (tmp, dir)
}

fn ping(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_finchpost"))
        .arg("ping")
        .args(args)
        .env("FINCHPOST_DIR", dir)
        .output()
        .unwrap()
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

fn spawn(dir: &Path) -> Daemon {
    Daemon(
        Command::new(daemon_exe())
            .env("FINCHPOST_DIR", dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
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

/// Starts a daemon and waits until it answers.
fn start(dir: &Path) -> Daemon {
    let mut daemon = spawn(dir);
    let end = Instant::now() + DEADLINE;
    loop {
        if ping(dir, &[]).status.success() {
            return daemon;
        }
        if daemon.0.try_wait().unwrap().is_some() {
            panic!("daemon exited early: {:?}", wait_exit(&mut daemon));
        }
        assert!(Instant::now() < end, "daemon did not become ready");
        sleep(Duration::from_millis(10));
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

struct Raw(BufReader<UnixStream>);

impl Raw {
    fn new(stream: UnixStream) -> Raw {
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        Raw(BufReader::new(stream))
    }

    fn connect(dir: &Path) -> Raw {
        Raw::new(UnixStream::connect(dir.join("finchpostd.sock")).unwrap())
    }

    fn send(&mut self, line: &str) {
        writeln!(self.0.get_mut(), "{line}").unwrap();
    }

    /// The next line from the peer, or `None` once it has closed the connection.
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.0.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap()),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => None,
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
    let mode = fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn without_a_daemon_ping_exits_3() {
    let (_tmp, dir) = data_dir();
    let out = ping(&dir, &[]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stderr(&out).contains("not running"), "{}", stderr(&out));
    assert!(out.stdout.is_empty());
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
fn a_new_daemon_works_after_sigkill() {
    let (_tmp, dir) = data_dir();
    drop(start(&dir));
    assert!(
        dir.join("finchpostd.sock").exists(),
        "the socket should be stale"
    );
    assert_eq!(ping(&dir, &[]).status.code(), Some(3));

    let daemon = start(&dir);
    assert_ping(&dir, &daemon);

    let mut client = Raw::connect(&dir);
    client.hello(PROTOCOL);
    drop(daemon);
    let daemon = start(&dir);
    assert_ping(&dir, &daemon);
    assert!(client.recv().is_none());
}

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

#[test]
fn a_data_directory_of_another_user_is_refused() {
    let (tmp, _) = data_dir();
    let dir = Path::new("/usr");
    if fs::metadata(dir).unwrap().uid() == fs::metadata(tmp.path()).unwrap().uid() {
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
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let out = Command::new(env!("CARGO_BIN_EXE_finchpost"))
        .arg("ping")
        .env("FINCHPOST_DIR", &dir)
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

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

#[test]
fn the_daemon_refuses_other_protocol_versions() {
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    for protocol in [PROTOCOL - 1, PROTOCOL + 1] {
        let mut client = Raw::connect(&dir);
        let reply = client.hello(protocol);
        assert_eq!(
            reply["error"]["data"],
            json!({ "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION") }),
            "{reply}"
        );
        assert!(client.recv().is_none());
    }
    assert_ping(&dir, &daemon);
}

#[test]
fn ping_exits_4_on_a_version_mismatch() {
    let error = |protocol: u32| {
        json!({ "jsonrpc": "2.0", "id": 0, "error": {
            "code": -32001, "message": "version mismatch",
            "data": { "protocol": protocol, "version": "7.7.7", "added_later": true } } })
    };
    let success = json!({ "jsonrpc": "2.0", "id": 0,
        "result": { "protocol": PROTOCOL + 1, "version": "7.7.7", "pid": 1, "added_later": true } });

    for reply in [error(PROTOCOL + 1), error(PROTOCOL - 1), success] {
        let out = ping_fake_daemon(vec![reply]);
        assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
        assert!(stderr(&out).contains("7.7.7"), "{}", stderr(&out));
    }
}

/// Only a connection lost before the `hello` reply counts as "no daemon".
#[test]
fn a_lost_connection_exits_3_before_hello_and_1_after() {
    let out = ping_fake_daemon(vec![]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));

    let hello = json!({ "jsonrpc": "2.0", "id": 0,
        "result": { "protocol": PROTOCOL, "version": "7.7.7", "pid": 1 } });
    let out = ping_fake_daemon(vec![hello]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

/// Pings a fake daemon that answers one request with each reply, then reads one more and closes.
fn ping_fake_daemon(replies: Vec<Value>) -> Output {
    let (_tmp, dir) = data_dir();
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(dir.join("finchpostd.sock")).unwrap();
    let fake = std::thread::spawn(move || {
        let mut client = Raw::new(listener.accept().unwrap().0);
        for reply in replies {
            client.recv().unwrap();
            client.send(&reply.to_string());
        }
        client.recv();
    });

    let out = ping(&dir, &[]);
    fake.join().unwrap();
    out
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
        let _ = client.0.get_mut().write_all(&vec![b'a'; 2 << 20]);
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
    assert_ping(&dir, &daemon);
    assert!(silent.recv().is_none());
    assert!(
        opened.elapsed() >= Duration::from_secs(4),
        "{:?}",
        opened.elapsed()
    );
    assert_ping(&dir, &daemon);
}

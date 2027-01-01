//! `account add`, `sync` and `status`. Those that need an IMAP server use the Dovecot of
//! `tests/dovecot/up.sh` and are skipped without it.

use std::io::Write;
use std::net::{SocketAddr, TcpListener};

use finchpost_core::store::{Login, Store};

use super::common::{self, PASSWORD};
use super::*;

const ANN: &str = "ann@example.org";

/// `finchpost <args>`.
pub(super) fn run(dir: &Path, args: &[&str]) -> Output {
    output(command(env!("CARGO_BIN_EXE_finchpost"), dir).args(args))
}

/// `finchpost account add`, with the password piped in.
pub(super) fn add(dir: &Path, address: &str, server: SocketAddr, password: &str) -> Output {
    let (host, port) = (server.ip().to_string(), server.port().to_string());
    let mut child = spawn_locked(
        command(env!("CARGO_BIN_EXE_finchpost"), dir)
            .args(["account", "add", address, "--host", &host])
            .args(["--port", &port, "--security", "plain"])
            .stdin(Stdio::piped()),
    );
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{password}\n").as_bytes()).unwrap();
    drop(stdin);
    finish(child)
}

pub(super) fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{}", stderr(out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// What the failed command said.
pub(super) fn failure(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(1), "{}", stderr(out));
    assert!(out.stdout.is_empty());
    stderr(out)
}

fn json_of(dir: &Path, action: &str) -> Value {
    serde_json::from_str(&stdout(&run(dir, &[action, "--json"]))).unwrap()
}

fn status(dir: &Path) -> Value {
    json_of(dir, "status")["account"].take()
}

/// A port that nothing listens on.
fn closed_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[test]
fn without_an_account_status_says_how_to_add_one() {
    let (_tmp, dir) = data_dir();
    assert!(stdout(&run(&dir, &["status"])).contains("finchpost account add"));
    assert_eq!(json_of(&dir, "status"), json!({ "account": null }));
    let error = failure(&run(&dir, &["sync"]));
    assert!(error.contains("finchpost account add"), "{error}");
}

#[test]
fn an_account_whose_login_fails_is_not_saved() {
    let (_tmp, dir) = data_dir();
    let error = failure(&add(&dir, ANN, closed_port(), "hunter2"));
    assert!(error.contains("cannot log in"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
    assert_eq!(status(&dir), Value::Null);
}

/// An account in the store whose password no daemon has.
fn seed_without_password(dir: &Path) {
    let login = Login {
        address: ANN.into(),
        host: "127.0.0.1".into(),
        port: closed_port().port(),
        user: ANN.into(),
        security: "plain".into(),
    };
    Store::open(dir).unwrap().save_account(&login).unwrap();
}

/// Asks for `status` until it shows this, without asking for a sync.
fn status_when(dir: &Path, there: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + DEADLINE;
    loop {
        let account = status(dir);
        if there(&account) {
            return account;
        }
        assert!(Instant::now() < end, "status never got there: {account}");
        sleep(Duration::from_millis(100));
    }
}

/// As after a daemon restart with the memory keychain, or a keychain entry that was removed.
/// The daemon tries at launch.
#[test]
fn an_account_without_a_password_shows_why_it_cannot_sync() {
    let (_tmp, dir) = data_dir();
    seed_without_password(&dir);
    let _daemon = start(&dir);

    status_when(&dir, |account| account["last_error"].is_string());
    let error = failure(&run(&dir, &["sync"]));
    assert!(error.contains("no password"), "{error}");
    let shown = stdout(&run(&dir, &["status"]));
    assert!(shown.contains("last sync: never"), "{shown}");
    assert!(
        shown.contains("last error: no password in the keychain"),
        "{shown}"
    );
}

#[test]
fn a_daemon_whose_sync_fails_still_exits_when_unused() {
    let (_tmp, dir) = data_dir();
    seed_without_password(&dir);
    let mut daemon = spawn_with_idle(&dir, "300");
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    let account = &Store::open(&dir).unwrap().accounts().unwrap()[0];
    assert!(account.last_error.is_some(), "no sync at launch");
}

/// Adding the account starts the task: it syncs, and then waits in `IDLE`.
#[test]
fn new_mail_arrives_by_itself_and_an_idling_daemon_retires() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = common::user("idle");
    let mut other = common::Client::login(server, &user);
    let mail = |subject| format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nHello.\r\n");
    other.append("INBOX", "", mail("one").as_bytes());
    let (_tmp, dir) = data_dir();
    let mut daemon = start(&dir);

    stdout(&add(&dir, &user, server, PASSWORD));
    status_when(&dir, |account| {
        account["last_sync"].is_i64() && account["messages"] == 1
    });
    // Long enough to be in `IDLE`, so that it is what brings the next one.
    sleep(Duration::from_millis(500));
    other.append("INBOX", "", mail("two").as_bytes());
    status_when(&dir, |account| account["messages"] == 2);

    retire(&dir).close();
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn a_daemon_that_idles_still_exits_when_unused() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let (_tmp, dir) = data_dir();
    // Long enough for the client below to come before the daemon leaves.
    let mut daemon = spawn_with_idle(&dir, "3000");
    stdout(&add(&dir, &common::user("unused"), server, PASSWORD));
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    let account = &Store::open(&dir).unwrap().accounts().unwrap()[0];
    assert!(account.last_sync.is_some(), "no sync after `account add`");
}

#[test]
fn an_account_is_added_synced_and_found_again_after_a_restart() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = common::user("account");
    let mut other = common::Client::login(server, &user);
    for subject in ["one", "two", "three"] {
        let mail = format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nHello.\r\n");
        other.append("INBOX", "", mail.as_bytes());
    }
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);

    let added = stdout(&add(&dir, &user, server, PASSWORD));
    assert!(added.contains("added"), "{added}");
    let account = status(&dir);
    assert_eq!(account["address"], user);
    assert_eq!(account["user"], user);

    // The pass that `account add` started may have fetched them already.
    let synced = json_of(&dir, "sync");
    assert!(synced["folders"].as_u64().unwrap() >= 1, "{synced}");
    let account = status(&dir);
    for (count, expected) in [("messages", 3), ("pending", 0), ("skipped", 0)] {
        assert_eq!(account[count], expected, "{account}");
    }
    assert!(account["last_sync"].is_i64(), "{account}");
    assert_eq!(account["last_error"], Value::Null);
    assert!(stdout(&run(&dir, &["sync"])).contains("0 new messages"));

    // A wrong password changes nothing.
    let error = failure(&add(&dir, &user, server, "not-the-password"));
    assert!(error.contains("cannot log in"), "{error}");
    assert!(!error.contains("not-the-password"), "{error}");
    stdout(&run(&dir, &["sync"]));

    let updated = stdout(&add(&dir, &user, server, PASSWORD));
    assert!(updated.contains("updated"), "{updated}");
    let error = failure(&add(&dir, &common::user("second"), server, PASSWORD));
    assert!(error.contains(&user), "{error}");

    // The memory keychain is gone with the daemon.
    drop(daemon);
    let _daemon = start(&dir);
    assert_eq!(status(&dir)["messages"], 3);
    let error = failure(&run(&dir, &["sync"]));
    assert!(error.contains("no password"), "{error}");
    let account = status(&dir);
    assert!(account["last_error"].is_string(), "{account}");
    stdout(&add(&dir, &user, server, PASSWORD));
    stdout(&run(&dir, &["sync"]));
    assert_eq!(status(&dir)["last_error"], Value::Null);
}

/// Enough mail that a sync is still writing it when the test acts.
const MANY: u64 = 400;

/// A daemon, its account with [`MANY`] messages to fetch, and a `sync` whose client is killed
/// once the first of them are stored.
fn abandoned_sync(server: SocketAddr, dir: &Path) -> (Daemon, String) {
    let user = common::user("abandoned");
    let mut other = common::Client::login(server, &user);
    for n in 0..MANY {
        let mail = format!("From: a@example.org\r\nSubject: {n}\r\n\r\nHello.\r\n");
        other.append("INBOX", "", mail.as_bytes());
    }
    let daemon = start(dir);
    stdout(&add(dir, &user, server, PASSWORD));
    let mut sync = spawn_locked(command(env!("CARGO_BIN_EXE_finchpost"), dir).arg("sync"));
    let end = Instant::now() + DEADLINE;
    while status(dir)["messages"] == 0 {
        assert!(Instant::now() < end, "nothing was synced");
        sleep(Duration::from_millis(10));
    }
    sync.kill().unwrap();
    sync.wait().unwrap();
    (daemon, user)
}

#[test]
fn a_sync_goes_on_after_its_client_is_killed() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let (_tmp, dir) = data_dir();
    let _daemon = abandoned_sync(server, &dir);

    let end = Instant::now() + DEADLINE;
    loop {
        let account = status(&dir);
        if account["last_sync"].is_i64() {
            assert_eq!(account["messages"], MANY, "{account}");
            return;
        }
        assert!(Instant::now() < end, "the sync did not finish: {account}");
        sleep(Duration::from_millis(100));
    }
}

/// A pass puts off the idle exit, not retirement, also in the middle of its blocking work.
#[test]
fn a_daemon_retires_during_a_sync_and_the_next_one_completes_it() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let (_tmp, dir) = data_dir();
    let (mut daemon, user) = abandoned_sync(server, &dir);

    // Closed at once: a retiring daemon waits a while for that, and the sync would go on.
    retire(&dir).close();
    let (code, err) = wait_exit(&mut daemon);
    assert_eq!(code, Some(0), "{err}");
    let store = Store::open(&dir).unwrap();
    let account = store.accounts().unwrap()[0].id;
    let left = store.counts(account).unwrap().pending;
    assert!(left > 0, "the sync was over before the daemon left");
    drop(store);

    let _daemon = start(&dir);
    stdout(&add(&dir, &user, server, PASSWORD));
    stdout(&run(&dir, &["sync"]));
    let account = status(&dir);
    assert_eq!(account["messages"], MANY, "{account}");
    assert_eq!(account["pending"], 0, "{account}");
}

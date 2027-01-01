//! IDLE and the task of the account against a scripted server, so that it runs on every system,
//! and once against the Dovecot of `tests/dovecot/up.sh`. With real but short intervals: sockets
//! and blocking work do not follow a paused clock.

// Only debug builds have a keychain other than the real one, which no test may touch.
#![cfg(debug_assertions)]

mod common;

use std::future::pending;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use finchpost_core::engine::{Busy, Engine, Intervals};
use finchpost_core::imap::{Connection, Error, TIMEOUT, default_tls};
use finchpost_core::secrets::Keychain;
use finchpost_core::store::{Login, Store};
use finchpost_proto::{AccountAdd, Secret};
use tempfile::TempDir;
use tokio::time::{Instant, sleep, timeout};

const DEADLINE: Duration = Duration::from_secs(20);
/// Longer than any test.
const NEVER: Duration = Duration::from_secs(3600);
const OFFERS: &str = "IMAP4rev1 IDLE CONDSTORE";

/// What the server does once it has said `+`.
#[derive(Clone, Copy, Default, PartialEq)]
enum OnIdle {
    #[default]
    Wait,
    /// Reports a change at once, every time.
    Change,
    Close,
    /// Completes the command instead of `+`.
    Over,
    /// Refuses the command instead of `+`.
    No,
    /// Says far more than there is to say.
    Flood,
    /// Never answers `DONE`.
    Mute,
}

#[derive(Default)]
struct State {
    /// The commands without their tags, and `DONE`.
    log: Vec<String>,
    /// When each of them came.
    times: Vec<Instant>,
    /// How long each `UID` command takes.
    slow: Duration,
    /// Answers `DONE` with `NO`.
    refuse_done: bool,
    offers: &'static str,
    on_idle: OnIdle,
    /// The response code with which a login is refused.
    refuse_login: Option<&'static str>,
    /// `LIST` has a third folder.
    third: bool,
    /// Closes the connection at the next `EXAMINE Other`, and refuses logins with this from then.
    cut_at_other: Option<Option<&'static str>>,
    /// Closes every connection without a greeting.
    gone: bool,
    connections: usize,
    modseq: u64,
    /// Mail arrives in `INBOX` while the pass is at the next folder.
    arrives_later: bool,
    /// The connection that idles now.
    idling: Option<TcpStream>,
}

#[derive(Clone)]
struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            offers: OFFERS,
            modseq: 5,
            ..State::default()
        }));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let state = shared.clone();
                thread::spawn(move || converse(stream.unwrap(), &state));
            }
        });
        Server { port, state }
    }

    fn set<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        change(&mut self.state.lock().unwrap())
    }

    fn log(&self) -> Vec<String> {
        self.set(|state| state.log.clone())
    }

    /// How many commands so far began like this.
    fn count(&self, command: &str) -> usize {
        let log = self.log();
        log.iter().filter(|line| line.starts_with(command)).count()
    }

    async fn wait_for(&self, command: &str, count: usize) {
        let there = async {
            while self.count(command) < count {
                sleep(Duration::from_millis(5)).await;
            }
        };
        if timeout(DEADLINE, there).await.is_err() {
            panic!("no {count} of {command}: {:#?}", self.log());
        }
    }

    /// Says this on the connection that idles.
    fn push(&self, line: &str) {
        self.set(|state| {
            let stream = state.idling.as_mut().expect("nothing idles");
            write!(stream, "{line}\r\n").unwrap();
        });
    }

    fn login(&self) -> Login {
        Login {
            address: "ann@example.org".into(),
            host: "127.0.0.1".into(),
            port: self.port,
            user: "ann@example.org".into(),
            security: "plain".into(),
        }
    }

    async fn connect(&self, limit: Duration) -> Connection {
        let (login, password) = (self.login(), Secret::new("secret".into()));
        let tls = default_tls().unwrap();
        Connection::connect(&login, &password, tls, limit)
            .await
            .unwrap()
    }
}

fn converse(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut out = stream;
    {
        let mut state = state.lock().unwrap();
        state.connections += 1;
        if state.gone {
            return;
        }
    }
    let _ = write!(
        out,
        "* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN SASL-IR] ready\r\n"
    );
    let mut idle_tag = String::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let mut state = state.lock().unwrap();
        let text = line.trim_end().to_owned();
        line.clear();
        if text == "DONE" {
            state.idling = None;
            state.log.push(text);
            state.times.push(Instant::now());
            if state.on_idle != OnIdle::Mute {
                let status = if state.refuse_done { "NO" } else { "OK" };
                let _ = write!(out, "{idle_tag} {status} done\r\n");
            }
            continue;
        }
        let (tag, command) = text.split_once(' ').unwrap();
        state.log.push(command.to_owned());
        state.times.push(Instant::now());
        let slow = match command.starts_with("UID") {
            true => state.slow,
            false => Duration::ZERO,
        };
        let offers = state.offers;
        let reply = match command.split(' ').next().unwrap() {
            "AUTHENTICATE" if state.refuse_login.is_some() => {
                let code = state.refuse_login.unwrap();
                format!("{tag} NO [{code}] no\r\n")
            }
            "AUTHENTICATE" => format!("{tag} OK [CAPABILITY {offers}] in\r\n"),
            "LIST" => {
                let third = match state.third {
                    true => "* LIST () \"/\" Third\r\n",
                    false => "",
                };
                format!(
                    "* LIST () \"/\" INBOX\r\n* LIST () \"/\" Other\r\n{third}{tag} OK done\r\n"
                )
            }
            "EXAMINE" => {
                if command.contains("Other")
                    && let Some(refusal) = state.cut_at_other.take()
                {
                    state.refuse_login = refusal;
                    let _ = out.shutdown(std::net::Shutdown::Both);
                    return;
                }
                let modseq = state.modseq;
                if command.contains("Other") && std::mem::take(&mut state.arrives_later) {
                    state.modseq += 1;
                }
                format!(
                    "* 0 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [UIDNEXT {modseq}] ok\r\n\
                     * OK [HIGHESTMODSEQ {modseq}] ok\r\n{tag} OK done\r\n"
                )
            }
            "IDLE" => {
                idle_tag = tag.to_owned();
                match state.on_idle {
                    OnIdle::Over => format!("{tag} OK done\r\n"),
                    OnIdle::No => format!("{tag} NO not now\r\n"),
                    OnIdle::Close => {
                        let _ = write!(out, "+ idling\r\n");
                        let _ = out.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    OnIdle::Change => "+ idling\r\n* 1 EXISTS\r\n".to_owned(),
                    OnIdle::Flood => {
                        format!("+ idling\r\n{}", "* OK still here\r\n".repeat(200_000))
                    }
                    OnIdle::Wait | OnIdle::Mute => {
                        state.idling = out.try_clone().ok();
                        "+ idling\r\n".to_owned()
                    }
                }
            }
            _ => format!("{tag} OK done\r\n"),
        };
        // Not while locked: a flood is only read as far as the client wants.
        drop(state);
        thread::sleep(slow);
        let _ = out.write_all(reply.as_bytes());
    }
}

struct Guard(Arc<AtomicUsize>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct World {
    engine: Arc<Engine>,
    busy: Arc<AtomicUsize>,
    server: Server,
    // Last: Windows cannot remove open files.
    _tmp: TempDir,
}

/// Nothing happens by itself unless a test shortens it.
fn intervals() -> Intervals {
    Intervals {
        idle: NEVER,
        retry: NEVER,
        retry_max: NEVER,
        gap: Duration::ZERO,
        settled: NEVER,
    }
}

impl World {
    /// With the account added. Its task is not started.
    async fn new(intervals: Intervals) -> World {
        let server = Server::start();
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("data")).unwrap();
        let busy = Arc::new(AtomicUsize::new(0));
        let count = busy.clone();
        let hook: Busy = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Box::new(Guard(count.clone()))
        });
        let mut engine = Engine::new(store, Keychain::Memory(Default::default()), hook);
        engine.intervals = intervals;
        let world = World {
            engine: Arc::new(engine),
            busy,
            server,
            _tmp: tmp,
        };
        world.engine.account_add(world.add()).await.unwrap();
        world.server.set(|state| {
            state.log.clear();
            state.times.clear();
            state.connections = 0;
        });
        world
    }

    async fn last_error(&self) -> String {
        let account = self.engine.status().await.unwrap().account.unwrap();
        account.last_error.expect("no error in status")
    }

    fn add(&self) -> AccountAdd {
        AccountAdd {
            address: "ann@example.org".into(),
            host: "127.0.0.1".into(),
            port: self.server.port,
            user: None,
            security: "plain".into(),
            password: Secret::new("secret".into()),
        }
    }

    async fn not_busy(&self) {
        let idle = async {
            while self.busy.load(Ordering::SeqCst) > 0 {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(DEADLINE, idle).await.expect("still busy");
    }

    async fn sync(&self) -> anyhow::Result<finchpost_proto::Synced> {
        timeout(DEADLINE, self.engine.sync())
            .await
            .expect("the sync did not answer")
    }
}

/// The commands after the first `DONE`.
fn after_done(log: &[String]) -> &[String] {
    let done = log.iter().position(|line| line == "DONE").expect("no DONE");
    &log[done + 1..]
}

fn first_words(log: &[String]) -> Vec<String> {
    log.iter()
        .map(|line| {
            let mut words = line.split(' ');
            let first = words.next().unwrap();
            match first {
                "EXAMINE" => format!("{first} {}", words.next().unwrap()),
                _ => first.to_owned(),
            }
        })
        .collect()
}

#[tokio::test]
async fn without_an_account_there_is_nothing_to_start() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("data")).unwrap();
    let busy: Busy = Arc::new(|| panic!("a pass began"));
    let engine = Engine::new(store, Keychain::Memory(Default::default()), busy);
    engine.start().await;
    sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn the_started_task_syncs_and_then_idles_on_inbox_without_being_busy() {
    let world = World::new(intervals()).await;
    world.engine.start().await;
    // Nothing more on a second start.
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    world.not_busy().await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        first_words(&world.server.log()),
        [
            "AUTHENTICATE",
            "LIST",
            "EXAMINE INBOX",
            "UID",
            "EXAMINE Other",
            "UID",
            "EXAMINE INBOX",
            "IDLE",
        ]
    );
    assert!(
        world
            .engine
            .status()
            .await
            .unwrap()
            .account
            .unwrap()
            .last_sync
            .is_some()
    );
}

#[tokio::test]
async fn a_change_during_idle_syncs_inbox_only_and_a_keepalive_does_nothing() {
    let world = World::new(intervals()).await;
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    world.server.push("* OK Still here");
    sleep(Duration::from_millis(200)).await;
    assert_eq!(world.server.count("DONE"), 0);

    world.server.push("* 1 EXISTS");
    world.server.wait_for("IDLE", 2).await;
    assert_eq!(
        first_words(after_done(&world.server.log())),
        // The changes since the last sync, and the UIDs, to see what is gone.
        [
            "LIST",
            "EXAMINE INBOX",
            "UID",
            "UID",
            "EXAMINE INBOX",
            "IDLE"
        ]
    );
}

#[tokio::test]
async fn a_sync_request_ends_idle_and_gets_a_full_pass() {
    let world = World::new(intervals()).await;
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    let synced = world.sync().await.unwrap();
    assert_eq!(synced.folders, 2);
    let log = world.server.log();
    assert_eq!(
        first_words(after_done(&log))[..5],
        ["LIST", "EXAMINE INBOX", "UID", "UID", "EXAMINE Other"]
    );
    // And back to waiting.
    world.server.wait_for("IDLE", 2).await;
}

#[tokio::test]
async fn the_wait_ends_with_another_full_pass() {
    let idle = Duration::from_millis(100);
    let world = World::new(Intervals {
        idle,
        ..intervals()
    })
    .await;
    world.engine.start().await;
    world.server.wait_for("EXAMINE Other", 3).await;
    assert!(world.server.count("DONE") >= 2);
}

#[tokio::test]
async fn without_idle_it_polls() {
    let idle = Duration::from_millis(100);
    let world = World::new(Intervals {
        idle,
        ..intervals()
    })
    .await;
    world
        .server
        .set(|state| state.offers = "IMAP4rev1 CONDSTORE");
    let started = Instant::now();
    world.engine.start().await;
    world.server.wait_for("EXAMINE Other", 3).await;
    assert!(started.elapsed() >= idle * 2);
    assert_eq!(world.server.count("IDLE"), 0);
}

#[tokio::test]
async fn a_server_that_refuses_idle_is_polled() {
    let idle = Duration::from_millis(100);
    let world = World::new(Intervals {
        idle,
        ..intervals()
    })
    .await;
    world.server.set(|state| state.on_idle = OnIdle::No);
    let started = Instant::now();
    world.engine.start().await;
    // Without backing off, which would take for ever here.
    world.server.wait_for("EXAMINE Other", 3).await;
    assert!(started.elapsed() >= idle * 2);
}

#[tokio::test]
async fn mail_that_arrived_during_the_pass_is_synced_before_idling() {
    let world = World::new(intervals()).await;
    world.server.set(|state| state.arrives_later = true);
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    let log = first_words(&world.server.log());
    // After the pass: a look at INBOX, which has changed, its sync, and another look.
    assert_eq!(
        log[6..],
        [
            "EXAMINE INBOX",
            "LIST",
            "EXAMINE INBOX",
            "UID",
            "UID",
            "EXAMINE INBOX",
            "IDLE"
        ],
        "{log:?}"
    );
}

/// As after one message expunged and one delivered: only `UIDNEXT` tells.
#[tokio::test]
async fn without_modseqs_new_mail_during_the_pass_is_seen_by_its_uid() {
    let world = World::new(intervals()).await;
    world.server.set(|state| {
        (state.offers, state.arrives_later) = ("IMAP4rev1 IDLE", true);
    });
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    assert_eq!(world.server.count("LIST"), 2, "{:#?}", world.server.log());
}

#[tokio::test]
async fn a_server_that_keeps_reporting_changes_is_not_hammered() {
    let gap = Duration::from_millis(300);
    let world = World::new(Intervals { gap, ..intervals() }).await;
    world.server.set(|state| state.on_idle = OnIdle::Change);
    world.engine.start().await;
    sleep(gap * 4).await;
    let idles = world.server.count("IDLE");
    assert!((2..=6).contains(&idles), "{idles} in four gaps");
    assert_eq!(world.server.count("EXAMINE Other"), 1);
    // The gap does not hold up a request.
    assert_eq!(world.sync().await.unwrap().folders, 2);
}

/// A sync that takes longer than the gap is still followed by one.
#[tokio::test]
async fn the_gap_between_syncs_of_inbox_counts_from_the_end_of_one() {
    let gap = Duration::from_millis(300);
    let slow = Duration::from_millis(200);
    let world = World::new(Intervals { gap, ..intervals() }).await;
    world.server.set(|state| {
        (state.on_idle, state.slow) = (OnIdle::Change, slow);
    });
    world.engine.start().await;
    // The list of the full pass, and of two syncs of INBOX.
    world.server.wait_for("LIST", 3).await;
    let (log, times) = world.server.set(|s| (s.log.clone(), s.times.clone()));
    let second = (0..log.len())
        .filter(|&n| log[n].starts_with("LIST"))
        .nth(2);
    let second = second.unwrap();
    let before = (0..second).rfind(|&n| log[n].starts_with("UID")).unwrap();
    let pause = times[second] - times[before];
    assert!(pause >= slow + gap, "{pause:?}: {log:#?}");
}

/// `IDLE` that ends at once must not be asked again at once.
#[tokio::test]
async fn an_idle_that_fails_at_once_backs_off() {
    let retry = Duration::from_millis(100);
    for on_idle in [OnIdle::Close, OnIdle::Over] {
        let world = World::new(Intervals {
            retry,
            ..intervals()
        })
        .await;
        world.server.set(|state| state.on_idle = on_idle);
        world.engine.start().await;
        // After 0, 100, 300, 700 and 1500 ms. The passes that work in between reset nothing.
        sleep(retry * 16).await;
        let idles = world.server.count("IDLE");
        assert!((2..=5).contains(&idles), "{idles}");
    }
}

#[tokio::test]
async fn a_wait_that_lasted_starts_the_pauses_anew() {
    let world = World::new(Intervals {
        retry: Duration::from_millis(10),
        settled: Duration::ZERO,
        ..intervals()
    })
    .await;
    world.server.set(|state| state.on_idle = OnIdle::Close);
    world.engine.start().await;
    // Doubling without a reset would take over 5 s.
    let started = Instant::now();
    world.server.wait_for("IDLE", 10).await;
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn a_server_that_is_gone_is_retried_with_growing_pauses_up_to_a_limit() {
    let retry = Duration::from_millis(50);
    let world = World::new(Intervals {
        retry,
        retry_max: retry * 4,
        ..intervals()
    })
    .await;
    world.server.set(|state| state.gone = true);
    world.engine.start().await;
    // After 0, 50, 150 ms and then every 200 ms.
    sleep(retry * 24).await;
    let tries = world.server.set(|state| state.connections);
    assert!((3..=9).contains(&tries), "{tries}");
    world.not_busy().await;
}

/// Pauses that are over at once, so that anything retried on a timer shows.
fn hasty() -> Intervals {
    Intervals {
        retry: Duration::from_millis(10),
        retry_max: Duration::from_millis(20),
        ..intervals()
    }
}

/// Again and again, a wrong password gets accounts locked and addresses banned.
#[tokio::test]
async fn a_refused_login_is_only_tried_again_when_asked() {
    let world = World::new(hasty()).await;
    world
        .server
        .set(|state| state.refuse_login = Some("AUTHENTICATIONFAILED"));
    world.engine.start().await;
    world.server.wait_for("AUTHENTICATE", 1).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(world.server.count("AUTHENTICATE"), 1);
    world.not_busy().await;
    let error = world.last_error().await;
    assert!(error.starts_with("IMAP AUTHENTICATE"), "{error}");

    assert!(world.sync().await.is_err());
    sleep(Duration::from_millis(300)).await;
    assert_eq!(world.server.count("AUTHENTICATE"), 2);

    world.server.set(|state| state.refuse_login = None);
    world.engine.account_add(world.add()).await.unwrap();
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
}

#[tokio::test]
async fn a_login_refused_for_now_is_tried_again() {
    for code in ["UNAVAILABLE", "inuse"] {
        let world = World::new(hasty()).await;
        world.server.set(|state| state.refuse_login = Some(code));
        world.engine.start().await;
        world.server.wait_for("AUTHENTICATE", 3).await;
    }
}

/// Every read of a real keychain can prompt the user.
#[tokio::test]
async fn without_a_password_only_a_request_asks_the_keychain_again() {
    let server = Server::start();
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(&tmp.path().join("data")).unwrap();
    store.save_account(&server.login()).unwrap();
    let passes = Arc::new(AtomicUsize::new(0));
    let count = passes.clone();
    let hook: Busy = Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Box::new(())
    });
    let mut engine = Engine::new(store, Keychain::Memory(Default::default()), hook);
    engine.intervals = hasty();
    engine.start().await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(passes.load(Ordering::SeqCst), 1);
    let account = engine.status().await.unwrap().account.unwrap();
    assert!(account.last_error.unwrap().contains("no password"));

    let asked = timeout(DEADLINE, engine.sync()).await.unwrap();
    assert!(asked.unwrap_err().to_string().contains("no password"));
    sleep(Duration::from_millis(300)).await;
    assert_eq!(passes.load(Ordering::SeqCst), 2);
    assert_eq!(server.set(|state| state.connections), 0);
}

/// A pass that loses its connection logs in again for the folders that are left.
#[tokio::test]
async fn a_login_refused_in_the_middle_of_a_pass_is_not_tried_again() {
    let world = World::new(hasty()).await;
    world.server.set(|state| {
        (state.third, state.cut_at_other) = (true, Some(Some("AUTHENTICATIONFAILED")));
    });
    world.engine.start().await;
    world.server.wait_for("AUTHENTICATE", 2).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(world.server.count("AUTHENTICATE"), 2);
    // Not the folder that the connection was lost at: this is why nothing happens now.
    let error = world.last_error().await;
    assert!(error.starts_with("IMAP AUTHENTICATE"), "{error}");
}

/// A folder can break the connection every time it is opened, and may be the last one.
#[tokio::test]
async fn a_connection_lost_at_the_last_folder_still_ends_in_idle() {
    let world = World::new(intervals()).await;
    world.server.set(|state| state.cut_at_other = Some(None));
    world.engine.start().await;
    world.server.wait_for("IDLE", 1).await;
    assert_eq!(world.server.count("AUTHENTICATE"), 2);
}

#[tokio::test]
async fn a_login_refused_after_the_last_folder_is_not_tried_again() {
    let world = World::new(hasty()).await;
    world
        .server
        .set(|state| state.cut_at_other = Some(Some("AUTHENTICATIONFAILED")));
    world.engine.start().await;
    world.server.wait_for("AUTHENTICATE", 2).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(world.server.count("AUTHENTICATE"), 2);
    let error = world.last_error().await;
    assert!(error.starts_with("IMAP AUTHENTICATE"), "{error}");
}

#[tokio::test]
async fn idle_ends_with_done_and_leaves_the_session_usable() {
    let server = Server::start();
    let mut connection = server.connect(TIMEOUT).await;
    assert!(connection.can_idle());
    let stopped = connection.idle(NEVER, sleep(Duration::from_millis(50)));
    assert_eq!(timeout(DEADLINE, stopped).await.unwrap(), Ok(false));
    let over = connection.idle(Duration::from_millis(50), pending());
    assert_eq!(timeout(DEADLINE, over).await.unwrap(), Ok(false));

    server.set(|state| state.on_idle = OnIdle::Change);
    let changed = connection.idle(NEVER, pending());
    assert_eq!(timeout(DEADLINE, changed).await.unwrap(), Ok(true));

    server.set(|state| state.on_idle = OnIdle::No);
    let refused = connection.idle(NEVER, pending()).await;
    assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");

    connection.folders().await.unwrap();
    assert_eq!(server.count("DONE"), 3);

    // A refusal of `DONE` is not one of `IDLE`: the change it came with must not get lost.
    server.set(|state| (state.on_idle, state.refuse_done) = (OnIdle::Change, true));
    let refused = connection.idle(NEVER, pending()).await;
    assert!(matches!(refused, Err(Error::Failed(_))), "{refused:?}");

    server.set(|state| state.offers = "IMAP4rev1");
    assert!(!server.connect(TIMEOUT).await.can_idle());
}

#[tokio::test]
async fn a_server_that_is_silent_after_done_is_given_up_on() {
    let server = Server::start();
    server.set(|state| state.on_idle = OnIdle::Mute);
    let mut connection = server.connect(Duration::from_millis(300)).await;
    // Longer than the timeout, which does not apply to the wait itself.
    let started = Instant::now();
    let over = connection.idle(Duration::from_millis(900), pending()).await;
    assert!(matches!(over, Err(Error::Failed(_))), "{over:?}");
    assert!(started.elapsed() >= Duration::from_millis(1200));
    assert!(started.elapsed() < DEADLINE);
    assert!(connection.folders().await.is_err());
}

#[tokio::test]
async fn a_flood_during_idle_is_cut_off() {
    let server = Server::start();
    server.set(|state| state.on_idle = OnIdle::Flood);
    let mut connection = server.connect(TIMEOUT).await;
    let flooded = timeout(DEADLINE, connection.idle(NEVER, pending())).await;
    let error = flooded.unwrap().unwrap_err();
    assert!(error.to_string().contains("too much"), "{error}");
}

/// A real server: waiting is quiet, however often a change could be synced, and new mail ends it.
#[tokio::test]
async fn on_dovecot_new_mail_is_synced_once_and_a_quiet_inbox_is_left_alone() {
    let Some(addr) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = common::user("idle-engine");
    let mut other = common::Client::login(addr, &user);
    let mail = |subject| format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nHello.\r\n");
    other.append("INBOX", "", mail("one").as_bytes());

    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("data")).unwrap();
    // Each full pass and each sync of INBOX is busy once.
    let passes = Arc::new(AtomicUsize::new(0));
    let count = passes.clone();
    let hook: Busy = Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Box::new(())
    });
    let mut engine = Engine::new(store, Keychain::Memory(Default::default()), hook);
    engine.intervals = intervals();
    let add = AccountAdd {
        address: user.clone(),
        host: addr.ip().to_string(),
        port: addr.port(),
        user: None,
        security: "plain".into(),
        password: Secret::new(common::PASSWORD.into()),
    };
    engine.account_add(add).await.unwrap();
    engine.start().await;

    let messages = async |count| {
        let there = async {
            while engine.status().await.unwrap().account.unwrap().messages != count {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(DEADLINE, there)
            .await
            .expect("the mail did not come");
    };
    messages(1).await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(passes.load(Ordering::SeqCst), 1);
    other.append("INBOX", "", mail("two").as_bytes());
    messages(2).await;
    sleep(Duration::from_secs(1)).await;
    let passes = passes.load(Ordering::SeqCst);
    // Dovecot may report one arrival in two steps.
    assert!((2..=3).contains(&passes), "{passes}");
}

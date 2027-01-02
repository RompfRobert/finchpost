//! Random changes on the server, mixed with sync passes and cut connections, against Dovecot (see
//! `tests/dovecot/up.sh`), in each of the three ways a server can tell what changed. After every
//! pass without errors the store equals the server.
//!
//! A failure prints the shortest sequence found; `run(addr, mode, &[..])` replays it.
//! `PROPTEST_CASES` sets the number of sequences per mode:
//!
//! `PROPTEST_CASES=500 cargo test -p finchpost-core --test convergence -- --nocapture`

mod common;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use common::{Client, PASSWORD, proxy::Proxy, server, user};
use finchpost_core::imap::{Capabilities, default_tls};
use finchpost_core::store::{Login, SharedStore, Store};
use finchpost_core::sync::{REJECTED, Syncer, UNREADABLE};
use finchpost_proto::Secret;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

/// Sequences per mode, so that the file takes well under a minute.
const CASES: u32 = 64;

const NAMES: [&str; 4] = ["INBOX", "Work", "Work/Sub", "Other"];
const FLAGS: [&str; 7] = [
    "\\Seen",
    "\\Flagged",
    "\\Answered",
    "\\Deleted",
    "\\Draft",
    "$Label1",
    "custom",
];
/// Few messages, so that the same bytes end up in several places. The large ones give a cut
/// something to land in.
const SIZES: [usize; 8] = [0, 0, 0, 0, 200, 2_000, 9_000, 40_000];

/// Which messages of a folder.
#[derive(Clone, Copy, Debug)]
enum Pick {
    One(u8),
    Newest,
    All,
}

/// Numbers pick among what the server has when the step runs. One that finds nothing does
/// nothing.
#[derive(Clone, Copy, Debug)]
enum Op {
    Append {
        folder: u8,
        mail: u8,
        flags: u8,
    },
    Flag {
        folder: u8,
        which: Pick,
        flag: u8,
        add: bool,
    },
    Expunge {
        folder: u8,
        which: Pick,
    },
    Copy {
        from: u8,
        which: Pick,
        to: u8,
    },
    Move {
        from: u8,
        which: Pick,
        to: u8,
    },
    Create {
        folder: u8,
    },
    Delete {
        folder: u8,
    },
    /// A new UIDVALIDITY, with UIDs that overlap the old ones.
    Recreate {
        folder: u8,
        mails: u8,
    },
    /// A pass, cut once the server has sent this many bytes.
    Sync {
        cut: Option<u32>,
    },
    /// The connection the syncer keeps between passes is lost.
    Disconnect,
}

use Op::*;

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let n = || any::<u8>();
    let which = || {
        prop_oneof![
            6 => n().prop_map(Pick::One),
            2 => Just(Pick::Newest),
            1 => Just(Pick::All),
        ]
    };
    // A pass over these folders receives between a few hundred bytes and some ten thousand.
    let cut = prop_oneof![0..2_000u32, 0..10_000u32, 0..100_000u32];
    let op = prop_oneof![
        4 => (n(), n(), n()).prop_map(|(folder, mail, flags)| Append { folder, mail, flags }),
        3 => (n(), which(), n(), any::<bool>())
            .prop_map(|(folder, which, flag, add)| Flag { folder, which, flag, add }),
        3 => (n(), which()).prop_map(|(folder, which)| Expunge { folder, which }),
        1 => (n(), which(), n()).prop_map(|(from, which, to)| Copy { from, which, to }),
        2 => (n(), which(), n()).prop_map(|(from, which, to)| Move { from, which, to }),
        1 => n().prop_map(|folder| Create { folder }),
        1 => n().prop_map(|folder| Delete { folder }),
        2 => (n(), 0..4u8).prop_map(|(folder, mails)| Recreate { folder, mails }),
        4 => Just(Sync { cut: None }),
        5 => cut.prop_map(|cut| Sync { cut: Some(cut) }),
        1 => Just(Disconnect),
    ];
    prop::collection::vec(op, 1..24)
}

fn mail(n: u8) -> Vec<u8> {
    let n = usize::from(n) % SIZES.len();
    let filler = "0123456789abcdef\r\n".repeat(SIZES[n] / 18);
    format!(
        "From: a@example.org\r\nSubject: mail {n}\r\nMessage-ID: <{n}@example.org>\r\n\r\n\
         Hello.\r\n{filler}"
    )
    .into_bytes()
}

#[derive(PartialEq)]
struct Msg {
    flags: Vec<String>,
    raw: Vec<u8>,
}

impl Msg {
    fn new(mut flags: Vec<String>, raw: Vec<u8>) -> Msg {
        flags.sort();
        Msg { flags, raw }
    }
}

// Short, so that a mismatch can be read.
impl fmt::Debug for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = String::from_utf8_lossy(&self.raw);
        let subject = text.lines().nth(1).unwrap_or_default();
        write!(f, "{subject:?} {} bytes {:?}", self.raw.len(), self.flags)
    }
}

#[derive(Debug, PartialEq)]
struct Folder {
    uidvalidity: u32,
    messages: BTreeMap<u32, Msg>,
}

/// What a mailbox holds: every folder that can be opened, by name.
type Mailbox = BTreeMap<String, Folder>;

struct World {
    /// Straight to the server, as another mail client would change it.
    other: Client,
    proxy: Proxy,
    syncer: Syncer,
    store: SharedStore,
    account: i64,
    /// Passes that a cut broke.
    broken: usize,
    // Last: Windows cannot remove open files.
    _tmp: TempDir,
}

impl World {
    fn new(addr: SocketAddr, allowed: Capabilities) -> World {
        let user = user("converge");
        let other = Client::login(addr, &user);
        let proxy = Proxy::start(addr);
        let login = Login {
            address: user.clone(),
            host: proxy.addr.ip().to_string(),
            port: proxy.addr.port(),
            user,
            security: "plain".into(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(&tmp.path().join("data")).unwrap();
        let account = store.save_account(&login).unwrap();
        let store = SharedStore::new(store.into());
        let password = Secret::new(PASSWORD.into());
        let tls = default_tls().unwrap();
        let mut syncer = Syncer::new(store.clone(), account, login, password, tls);
        syncer.allowed = allowed;
        World {
            other,
            proxy,
            syncer,
            store,
            account,
            broken: 0,
            _tmp: tmp,
        }
    }

    /// The names of the folders that can be opened.
    fn folders(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self
            .other
            .cmd("LIST \"\" \"*\"")
            .iter()
            .filter(|line| !line.contains("\\Noselect") && !line.contains("\\NonExistent"))
            .map(|line| {
                let name = line.split_once("\"/\" ").expect(line).1;
                name.trim_matches('"').to_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// The folders that the steps change. The server has more of its own, such as `Trash`, which
    /// are only compared.
    fn used(&mut self) -> Vec<&'static str> {
        let existing = self.folders();
        let mut names = NAMES.to_vec();
        names.retain(|name| existing.iter().any(|found| found == name));
        names
    }

    fn pick_folder(&mut self, n: u8) -> &'static str {
        let mut folders = self.used();
        folders.swap_remove(usize::from(n) % folders.len())
    }

    /// Opens a folder and names the picked messages, unless there is none.
    fn select(&mut self, folder: &str, which: Pick) -> Option<String> {
        self.other.cmd(&format!("SELECT {folder}"));
        let found = self.other.cmd("UID SEARCH ALL");
        let uids: Vec<&str> = found
            .iter()
            .find_map(|line| line.strip_prefix("* SEARCH"))
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let uid = match which {
            _ if uids.is_empty() => return None,
            Pick::One(n) => uids[usize::from(n) % uids.len()],
            Pick::Newest => uids[uids.len() - 1],
            Pick::All => "1:*",
        };
        Some(uid.to_owned())
    }

    /// Dovecot drops a session whose open folder is deleted.
    fn unselect(&mut self) {
        self.other.cmd("UNSELECT");
    }

    fn append(&mut self, folder: &str, n: u8, flags: u8) {
        let flags = match flags % 4 {
            0 => FLAGS[usize::from(flags / 4) % FLAGS.len()],
            _ => "",
        };
        self.other.append(folder, flags, &mail(n));
    }

    async fn apply(&mut self, op: Op) {
        match op {
            Append {
                folder,
                mail,
                flags,
            } => {
                let folder = self.pick_folder(folder);
                self.append(folder, mail, flags);
            }
            Flag {
                folder,
                which,
                flag,
                add,
            } => {
                let folder = self.pick_folder(folder);
                if let Some(set) = self.select(folder, which) {
                    let sign = if add { '+' } else { '-' };
                    let flag = FLAGS[usize::from(flag) % FLAGS.len()];
                    self.other
                        .cmd(&format!("UID STORE {set} {sign}FLAGS ({flag})"));
                }
                self.unselect();
            }
            Expunge { folder, which } => {
                let folder = self.pick_folder(folder);
                if let Some(set) = self.select(folder, which) {
                    self.other
                        .cmd(&format!("UID STORE {set} +FLAGS (\\Deleted)"));
                    self.other.cmd(&format!("UID EXPUNGE {set}"));
                }
                self.unselect();
            }
            Copy { from, which, to } => self.transfer("COPY", from, which, to),
            Move { from, which, to } => self.transfer("MOVE", from, which, to),
            Create { folder } => {
                let existing = self.used();
                let mut missing = NAMES.to_vec();
                missing.retain(|name| !existing.contains(name));
                if !missing.is_empty() {
                    let name = missing[usize::from(folder) % missing.len()];
                    self.other.cmd(&format!("CREATE {name}"));
                }
            }
            Delete { folder } => {
                if let Some(name) = self.pick_other(folder) {
                    self.other.cmd(&format!("DELETE {name}"));
                }
            }
            Recreate { folder, mails } => {
                if let Some(name) = self.pick_other(folder) {
                    self.other.cmd(&format!("DELETE {name}"));
                    self.other.cmd(&format!("CREATE {name}"));
                    for n in 0..mails {
                        self.append(name, folder.wrapping_add(n), n);
                    }
                }
            }
            Sync { cut } => self.sync(cut).await,
            Disconnect => self.proxy.cut(),
        }
    }

    /// A folder that may be deleted: not `INBOX`.
    fn pick_other(&mut self, n: u8) -> Option<&'static str> {
        let mut folders = self.used();
        folders.retain(|name| *name != "INBOX");
        let len = folders.len();
        (len > 0).then(|| folders.swap_remove(usize::from(n) % len))
    }

    fn transfer(&mut self, verb: &str, from: u8, which: Pick, to: u8) {
        let (from, to) = (self.pick_folder(from), self.pick_folder(to));
        if let Some(set) = self.select(from, which) {
            self.other.cmd(&format!("UID {verb} {set} {to}"));
        }
        self.unselect();
    }

    fn remote(&mut self) -> Mailbox {
        let mut mailbox = Mailbox::new();
        for name in self.folders() {
            let opened = self.other.cmd(&format!("EXAMINE {name}"));
            let uidvalidity = opened
                .iter()
                .find_map(|line| line.split_once("[UIDVALIDITY ")?.1.split_once(']'))
                .unwrap()
                .0
                .parse()
                .unwrap();
            let messages = self
                .other
                .messages()
                .into_iter()
                .map(|(uid, flags, raw)| (uid, Msg::new(flags, raw)))
                .collect();
            self.unselect();
            let folder = Folder {
                uidvalidity,
                messages,
            };
            mailbox.insert(name, folder);
        }
        mailbox
    }

    /// What is listed locally. With it, what is not: pending generations and skipped messages.
    async fn local(&self) -> (Mailbox, Vec<String>) {
        let store = self.store.lock().await;
        let mut mailbox = Mailbox::new();
        let mut unfinished = Vec::new();
        for folder in store.folders(self.account).unwrap() {
            let name = folder.name;
            let uidvalidity = folder.uidvalidity.unwrap_or(0);
            let messages: BTreeMap<u32, Msg> = store
                .list(folder.id, false, u32::MAX)
                .unwrap()
                .into_iter()
                .map(|l| {
                    let raw = store.blob(&l.message.hash).unwrap();
                    (l.uid, Msg::new(l.flags, raw))
                })
                .collect();
            if let Some(pending) = folder.pending_uidvalidity {
                unfinished.push(format!("{name}: generation {pending} is pending"));
            }
            for generation in [folder.uidvalidity, folder.pending_uidvalidity]
                .into_iter()
                .flatten()
            {
                // No mail here is large or broken: such a mark would lose a message for good.
                let rejected = store.failed_with(folder.id, generation, REJECTED).unwrap();
                assert_eq!(rejected, [0u32; 0], "{name}: marked as rejected");
                let unread = store
                    .failed_with(folder.id, generation, UNREADABLE)
                    .unwrap();
                if !unread.is_empty() {
                    unfinished.push(format!("{name}: {generation} lacks {unread:?}"));
                }
            }
            let placed = store.uids(folder.id, uidvalidity).unwrap().len();
            if placed != messages.len() {
                let missing = placed - messages.len();
                unfinished.push(format!("{name}: {missing} without a message"));
            }
            let folder = Folder {
                uidvalidity,
                messages,
            };
            mailbox.insert(name, folder);
        }
        (mailbox, unfinished)
    }

    /// How many placements one generation has, and how many of those were not sent when asked.
    async fn placed(&self, name: &str, uidvalidity: u32) -> (usize, usize) {
        let store = self.store.lock().await;
        let folder = store.folder(self.account, name).unwrap().unwrap();
        let unread = store.failed_with(folder.id, uidvalidity, UNREADABLE);
        let placed = store.uids(folder.id, uidvalidity).unwrap();
        (placed.len(), unread.unwrap().len())
    }

    async fn sync(&mut self, cut: Option<u32>) {
        let (before, _) = self.local().await;
        if let Some(bytes) = cut {
            self.proxy.cut_after(bytes as usize);
        }
        let report = self.syncer.sync().await;
        // What is left of the budget must not cut a later pass.
        self.proxy.cut_after(usize::MAX);
        let remote = self.remote();
        let (local, unfinished) = self.local().await;
        if report.errors.is_empty() {
            assert_eq!(local, remote, "after a pass without errors: {unfinished:?}");
            assert_eq!(unfinished, [""; 0]);
            return;
        }
        self.broken += 1;
        assert!(cut.is_some(), "failed without a cut: {:?}", report.errors);
        // A new generation replaces the old one only when each message is there or given up on.
        for (name, now) in &local {
            // The first generation a folder gets is current at once: 0 stands for none before.
            let replaced = before
                .get(name)
                .is_some_and(|old| old.uidvalidity != 0 && old.uidvalidity != now.uidvalidity);
            if replaced {
                let (placed, unread) = self.placed(name, now.uidvalidity).await;
                assert_eq!(placed, now.messages.len() + unread, "{name} switched early");
            }
        }
        // A broken pass loses nothing that the server still has, and stores no wrong bytes.
        for (name, server) in &remote {
            for (uid, message) in &server.messages {
                let generation = server.uidvalidity;
                let now = listed(&local, name, generation, *uid);
                if listed(&before, name, generation, *uid).is_some() {
                    assert!(now.is_some(), "{name} {uid} is gone: {:?}", report.errors);
                }
                if let Some(now) = now {
                    assert_eq!(now.raw, message.raw, "{name} {uid}");
                }
            }
        }
    }
}

/// The message under this name, UIDVALIDITY and UID.
fn listed<'a>(mailbox: &'a Mailbox, name: &str, uidvalidity: u32, uid: u32) -> Option<&'a Msg> {
    let folder = mailbox.get(name)?;
    (folder.uidvalidity == uidvalidity).then(|| folder.messages.get(&uid))?
}

/// A few messages and a first pass, then the steps, then one more pass, which has to arrive at
/// what the server has. Returns how many passes a cut broke.
async fn run(addr: SocketAddr, mode: Capabilities, ops: &[Op]) -> usize {
    let mut w = World::new(addr, mode);
    w.other.cmd("CREATE Work");
    for (folder, n) in [
        ("INBOX", 0),
        ("INBOX", 1),
        ("INBOX", 6),
        ("Work", 2),
        ("Work", 5),
    ] {
        w.append(folder, n, 1);
    }
    w.sync(None).await;
    for &op in ops {
        w.apply(op).await;
    }
    w.sync(None).await;
    w.broken
}

fn converges(condstore: bool, qresync: bool) {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let mode = Capabilities { condstore, qresync };
    let cases = std::env::var("PROPTEST_CASES").map_or(CASES, |n| n.parse().unwrap());
    let config = ProptestConfig {
        cases,
        // The sequence is printed, and a fixed bug gets a test of its own.
        failure_persistence: None,
        max_shrink_iters: 200,
        // Milliseconds. A stall costs a network timeout on each try, and CI's time limit must
        // not be reached before the sequence is printed.
        max_shrink_time: 60_000,
        ..ProptestConfig::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let broken = Cell::new(0);
    let result = TestRunner::new(config).run(&ops(), |ops| {
        broken.set(broken.get() + runtime.block_on(run(addr, mode, &ops)));
        Ok(())
    });
    if let Err(error) = result {
        panic!("{mode:?}: {error}");
    }
    let broken = broken.get();
    // Without this, a proxy that no longer cuts would go unnoticed.
    assert!(broken > 0 || cases < CASES, "{mode:?}: no cut broke a pass");
    println!("{mode:?}: {cases} sequences, {broken} passes broken by a cut");
}

#[test]
fn with_qresync() {
    converges(true, true);
}

#[test]
fn with_condstore_only() {
    converges(true, false);
}

#[test]
fn with_neither() {
    converges(false, false);
}

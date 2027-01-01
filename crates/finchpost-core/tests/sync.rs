//! Whole sync passes against Dovecot, see `tests/dovecot/up.sh`, in each of the three ways a
//! server can tell what changed.

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use common::{Client, PASSWORD, proxy::Proxy, server, user};
use finchpost_core::imap::{Capabilities, default_tls};
use finchpost_core::store::{Folder, Login, SharedStore, Store};
use finchpost_core::sync::{Report, Syncer};
use finchpost_proto::Secret;
use tempfile::TempDir;

const QRESYNC: Capabilities = Capabilities {
    condstore: true,
    qresync: true,
};
const CONDSTORE: Capabilities = Capabilities {
    condstore: true,
    qresync: false,
};
const NEITHER: Capabilities = Capabilities {
    condstore: false,
    qresync: false,
};
const MODES: [Capabilities; 3] = [QRESYNC, CONDSTORE, NEITHER];

/// A mailbox on the server and an empty store that syncs it.
struct World {
    other: Client,
    syncer: Syncer,
    store: SharedStore,
    account: i64,
    // Last: Windows cannot remove open files.
    _tmp: TempDir,
}

impl World {
    /// `through` is where the sync connects, if not to the server itself.
    fn new(addr: SocketAddr, through: SocketAddr, test: &str, allowed: Capabilities) -> World {
        let user = user(test);
        let other = Client::login(addr, &user);
        let login = Login {
            address: user.clone(),
            host: through.ip().to_string(),
            port: through.port(),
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
            syncer,
            store,
            account,
            _tmp: tmp,
        }
    }

    fn append(&mut self, folder: &str, flags: &str, subject: &str, size: usize) {
        let filler = "0123456789abcdef\r\n".repeat(size / 18);
        let mail = format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nHello.\r\n{filler}");
        self.other.append(folder, flags, mail.as_bytes());
    }

    /// `(uid, flags)` of every message on the server.
    fn remote(&mut self, folder: &str) -> Vec<(u32, Vec<String>)> {
        self.other.cmd(&format!("EXAMINE {folder}"));
        let mut listed: Vec<_> = self
            .other
            .cmd("UID FETCH 1:* (FLAGS)")
            .iter()
            .filter(|line| line.contains(" FETCH "))
            .map(|line| {
                let after = |name: &str| line.split_once(name).unwrap().1;
                let uid = after("UID ").split([' ', ')']).next().unwrap();
                let flags = after("FLAGS (").split(')').next().unwrap();
                let flags = flags.split_whitespace().filter(|f| *f != "\\Recent");
                (uid.parse().unwrap(), sorted(flags.map(str::to_owned)))
            })
            .collect();
        listed.sort();
        // Dovecot drops a session whose open folder is deleted.
        self.other.cmd("UNSELECT");
        listed
    }

    async fn folder(&self, name: &str) -> Option<Folder> {
        let store = self.store.lock().await;
        store.folder(self.account, name).unwrap()
    }

    /// `(uid, flags, subject)` of what is listed locally, by UID.
    async fn listed(&self, folder: &str) -> Vec<(u32, Vec<String>, String)> {
        let folder = self.folder(folder).await.expect(folder);
        let store = self.store.lock().await;
        let mut listed: Vec<_> = store
            .list(folder.id, false, u32::MAX)
            .unwrap()
            .into_iter()
            .map(|l| (l.uid, sorted(l.flags.into_iter()), l.message.subject))
            .collect();
        listed.sort();
        listed
    }

    async fn subjects(&self, folder: &str) -> Vec<String> {
        let listed = self.listed(folder).await;
        listed.into_iter().map(|(_, _, subject)| subject).collect()
    }

    async fn local(&self, folder: &str) -> Vec<(u32, Vec<String>)> {
        let listed = self.listed(folder).await;
        listed.into_iter().map(|(u, f, _)| (u, f)).collect()
    }

    async fn sync(&mut self) -> Report {
        // The account task is spawned, so the future has to be `Send`.
        assert_send(self.syncer.sync()).await
    }

    /// A pass without errors. Returns how many bodies it downloaded.
    async fn downloads(&mut self) -> usize {
        let report = self.sync().await;
        assert_eq!(report.errors, [""; 0], "{:?}", self.syncer.allowed);
        report.downloaded
    }

    async fn same_as_server(&mut self, folder: &str) {
        let remote = self.remote(folder);
        assert_eq!(
            self.local(folder).await,
            remote,
            "{folder} {:?}",
            self.syncer.allowed
        );
    }
}

fn assert_send<T: Send>(value: T) -> T {
    value
}

fn sorted(flags: impl Iterator<Item = String>) -> Vec<String> {
    let mut flags: Vec<_> = flags.collect();
    flags.sort();
    flags
}

macro_rules! dovecot {
    () => {
        match server("FINCHPOST_TEST_IMAP") {
            Some(addr) => addr,
            None => return,
        }
    };
}

#[tokio::test]
async fn new_mail_flags_and_expunges_arrive_and_the_server_is_left_alone() {
    let addr = dovecot!();
    for mode in MODES {
        let mut w = World::new(addr, addr, "changes", mode);
        w.other.cmd("CREATE Work");
        w.append("INBOX", "\\Seen", "one", 0);
        w.append("INBOX", "", "two", 0);
        w.append("INBOX", "\\Flagged", "three", 0);
        w.append("Work", "", "four", 0);
        w.append("Work", "", "five", 0);
        let before = (w.remote("INBOX"), w.remote("Work"));

        let report = w.sync().await;
        assert_eq!(report.errors, [""; 0], "{mode:?}");
        assert_eq!(report.downloaded, 5, "{mode:?}");
        assert!(report.folders >= 2);
        w.same_as_server("INBOX").await;
        w.same_as_server("Work").await;
        assert_eq!(w.subjects("INBOX").await, ["one", "two", "three"]);
        assert_eq!(w.downloads().await, 0, "{mode:?}");
        // Nothing was marked as seen, or anything else.
        assert_eq!((w.remote("INBOX"), w.remote("Work")), before);
        {
            let store = w.store.lock().await;
            let account = &store.accounts().unwrap()[0];
            assert!(account.last_sync.is_some());
            assert_eq!(account.last_error, None);
        }

        w.other.cmd("SELECT INBOX");
        w.other.cmd("UID STORE 1 +FLAGS (\\Answered)");
        w.other.cmd("UID STORE 1 -FLAGS (\\Seen)");
        w.append("INBOX", "", "six", 0);
        assert_eq!(w.downloads().await, 1, "{mode:?}");
        w.same_as_server("INBOX").await;

        // The oldest and the newest: `*` no longer reaches the second.
        w.other.cmd("SELECT INBOX");
        w.other.cmd("UID STORE 1,4 +FLAGS (\\Deleted)");
        w.other.cmd("EXPUNGE");
        assert_eq!(w.downloads().await, 0, "{mode:?}");
        w.same_as_server("INBOX").await;
        assert_eq!(w.subjects("INBOX").await, ["two", "three"]);

        w.other.cmd("SELECT INBOX");
        w.other.cmd("UID STORE 1:* +FLAGS (\\Deleted)");
        w.other.cmd("EXPUNGE");
        assert_eq!(w.downloads().await, 0, "{mode:?}");
        assert_eq!(w.local("INBOX").await, []);
        w.same_as_server("Work").await;
    }
}

#[tokio::test]
async fn folders_follow_the_server() {
    let addr = dovecot!();
    for mode in MODES {
        let mut w = World::new(addr, addr, "folders", mode);
        for folder in ["Work", "Parent", "Parent/Child"] {
            w.other.cmd(&format!("CREATE {folder}"));
        }
        w.append("Work", "", "work", 0);
        w.append("Parent", "", "parent", 0);
        w.append("Parent/Child", "", "child", 0);
        assert_eq!(w.downloads().await, 3);

        w.other.cmd("CREATE New");
        w.append("New", "", "new", 0);
        w.other.cmd("DELETE Work");
        // Stays listed, as a folder that cannot be selected.
        w.other.cmd("DELETE Parent");
        assert_eq!(w.downloads().await, 1, "{mode:?}");
        assert!(w.folder("Work").await.is_none(), "{mode:?}");
        assert!(w.folder("Parent").await.is_none(), "{mode:?}");
        w.same_as_server("New").await;
        w.same_as_server("Parent/Child").await;
    }
}

#[tokio::test]
async fn a_recreated_folder_replaces_the_old_one() {
    let addr = dovecot!();
    for mode in MODES {
        let mut w = World::new(addr, addr, "recreated", mode);
        w.other.cmd("CREATE Work");
        w.other.cmd("CREATE Emptied");
        w.append("Work", "", "old one", 0);
        w.append("Work", "", "old two", 0);
        w.append("Emptied", "", "gone", 0);
        assert_eq!(w.downloads().await, 3);
        let before = w.folder("Work").await.unwrap().uidvalidity;

        for folder in ["Work", "Emptied"] {
            w.other.cmd(&format!("DELETE {folder}"));
            w.other.cmd(&format!("CREATE {folder}"));
        }
        w.append("Work", "\\Seen", "new", 0);
        assert_eq!(w.downloads().await, 1, "{mode:?}");
        let after = w.folder("Work").await.unwrap();
        assert_ne!(after.uidvalidity, before);
        assert_eq!(after.pending_uidvalidity, None);
        assert_eq!(w.subjects("Work").await, ["new"]);
        w.same_as_server("Work").await;
        assert_eq!(w.local("Emptied").await, []);
        assert_eq!(w.folder("Emptied").await.unwrap().pending_uidvalidity, None);
    }
}

/// Enough mail that a cut after [`CUT`] bytes leaves some of it downloaded and some not: bodies
/// are committed as they are flushed, whatever the batch size.
const COUNT: usize = 8;
const SIZE: usize = 40_000;
const CUT: usize = 150_000;

#[tokio::test]
async fn a_cut_connection_is_resumed_where_it_stopped() {
    let addr = dovecot!();
    for mode in MODES {
        let proxy = Proxy::start(addr);
        let mut w = World::new(addr, proxy.addr, "cut", mode);
        for n in 0..COUNT {
            w.append("INBOX", "", &format!("mail {n}"), SIZE);
        }
        proxy.cut_after(CUT);
        let first = w.sync().await;
        assert!(!first.errors.is_empty(), "{mode:?}");
        assert!((1..COUNT).contains(&first.downloaded), "{first:?}");
        {
            let store = w.store.lock().await;
            let account = &store.accounts().unwrap()[0];
            assert_eq!(account.last_sync, None);
            assert!(account.last_error.is_some());
        }
        // Newest first.
        assert!(w.subjects("INBOX").await.contains(&"mail 7".to_owned()));

        assert_eq!(w.downloads().await, COUNT - first.downloaded, "{mode:?}");
        w.same_as_server("INBOX").await;
    }
}

#[tokio::test]
async fn a_new_generation_survives_interruptions() {
    let addr = dovecot!();
    for mode in MODES {
        let proxy = Proxy::start(addr);
        let mut w = World::new(addr, proxy.addr, "generation", mode);
        w.other.cmd("CREATE Work");
        w.append("Work", "", "old", 0);
        assert_eq!(w.downloads().await, 1);

        let recreate = |w: &mut World, name: &str| {
            w.other.cmd("DELETE Work");
            w.other.cmd("CREATE Work");
            for n in 0..COUNT {
                w.append("Work", "", &format!("{name} {n}"), SIZE);
            }
        };
        recreate(&mut w, "second");
        proxy.cut_after(CUT);
        let cut = w.sync().await;
        assert!((1..COUNT).contains(&cut.downloaded), "{mode:?} {cut:?}");
        // The old generation is listed until the new one is complete.
        assert_eq!(w.subjects("Work").await, ["old"]);
        assert!(
            w.folder("Work")
                .await
                .unwrap()
                .pending_uidvalidity
                .is_some()
        );

        // Resumed: only the rest is downloaded.
        assert_eq!(w.downloads().await, COUNT - cut.downloaded, "{mode:?}");
        assert_eq!(w.subjects("Work").await[0], "second 0");
        w.same_as_server("Work").await;

        // A further change while one is pending discards it.
        recreate(&mut w, "third");
        proxy.cut_after(CUT);
        w.sync().await;
        let pending = w.folder("Work").await.unwrap().pending_uidvalidity;
        assert!(pending.is_some(), "{mode:?}");
        recreate(&mut w, "fourth");
        assert_eq!(w.downloads().await, COUNT, "{mode:?}");
        assert_eq!(w.subjects("Work").await[0], "fourth 0");
        w.same_as_server("Work").await;
    }
}

#[tokio::test]
async fn a_dropped_pass_is_completed_by_the_next_one() {
    let addr = dovecot!();
    let mut w = World::new(addr, addr, "dropped", QRESYNC);
    let count = 120;
    for n in 0..count {
        w.append("INBOX", "", &format!("mail {n}"), 0);
    }
    let store = w.store.clone();
    let account = w.account;
    let some_arrived = async {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let store = store.lock().await;
            if let Some(inbox) = store.folder(account, "INBOX").unwrap()
                && !store.list(inbox.id, false, 1).unwrap().is_empty()
            {
                return;
            }
        }
    };
    tokio::select! {
        biased;
        () = some_arrived => {}
        report = w.syncer.sync() => panic!("finished before it could be dropped: {report:?}"),
    }
    let had = w.local("INBOX").await.len();
    assert!(had < count, "{had}");
    let rest = w.downloads().await;
    assert!(rest > 0 && rest <= count - had, "{had} + {rest}");
    w.same_as_server("INBOX").await;
}

/// `cargo test -p finchpost-core --test sync -- --ignored --nocapture`
#[tokio::test]
#[ignore = "only to time a first sync"]
async fn time_a_first_sync() {
    let addr = dovecot!();
    let mut w = World::new(addr, addr, "timing", QRESYNC);
    let count = 3000;
    for n in 0..count {
        w.append("INBOX", "", &format!("mail {n}"), 4_000);
    }
    let started = Instant::now();
    assert_eq!(w.downloads().await, count);
    println!("first sync of {count} messages: {:?}", started.elapsed());
    let started = Instant::now();
    assert_eq!(w.downloads().await, 0);
    println!("second sync: {:?}", started.elapsed());
}

//! Sync passes against a scripted server: what Dovecot does not do. Needs no Dovecot, so it runs
//! on every system.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use finchpost_core::imap::{Capabilities, default_tls};
use finchpost_core::store::{Login, SharedStore, Store};
use finchpost_core::sync::{Report, Syncer};
use finchpost_proto::Secret;
use tempfile::TempDir;

const CAPABILITY: &str = "IMAP4rev1 AUTH=PLAIN SASL-IR ENABLE CONDSTORE QRESYNC";

/// Replaces the usual answer to a command, which is given without its tag. `$T` is the tag.
type Odd = Box<dyn FnMut(&str) -> Option<Vec<u8>> + Send>;

#[derive(Default)]
struct Mailbox {
    /// Name and UIDs.
    folders: Vec<(&'static str, Vec<u32>)>,
    odd: Option<Odd>,
    seen: Vec<String>,
}

impl Mailbox {
    fn answer(&mut self, command: &str, selected: &mut String) -> Vec<u8> {
        self.seen.push(command.to_owned());
        let words: Vec<&str> = command.split(' ').collect();
        if words[0] == "EXAMINE" {
            *selected = words[1].trim_matches('"').to_owned();
        }
        if let Some(reply) = self.odd.as_mut().and_then(|odd| odd(command)) {
            return reply;
        }
        let uids = || {
            let folder = self.folders.iter().find(|(name, _)| name == selected);
            folder.map(|(_, uids)| uids.clone())
        };
        let mut out = String::new();
        match words[0] {
            "AUTHENTICATE" => return format!("$T OK [CAPABILITY {CAPABILITY}] in\r\n").into(),
            "ENABLE" => out += "* ENABLED QRESYNC\r\n",
            "LIST" => {
                for (name, _) in &self.folders {
                    out += &format!("* LIST () \"/\" {name}\r\n");
                }
            }
            "EXAMINE" => {
                let Some(uids) = uids() else {
                    return b"$T NO no such folder\r\n".to_vec();
                };
                out += &format!("* {} EXISTS\r\n", uids.len());
                out += "* OK [UIDVALIDITY 1] ok\r\n* OK [HIGHESTMODSEQ 5] ok\r\n";
            }
            "UID" if words[3..].join(" ").starts_with("(UID FLAGS)") => {
                // Nothing changes behind the client's back here.
                if !command.contains("CHANGEDSINCE") {
                    for (n, uid) in uids().unwrap().iter().enumerate() {
                        out += &format!("* {} FETCH (UID {uid} FLAGS ())\r\n", n + 1);
                    }
                }
            }
            // Only the UIDs.
            "UID" if words[2] == "1:*" => {
                for (n, uid) in uids().unwrap().iter().enumerate() {
                    out += &format!("* {} FETCH (UID {uid})\r\n", n + 1);
                }
            }
            "UID" if command.contains("RFC822.SIZE") => {
                for uid in uids().unwrap() {
                    out += &format!("* {uid} FETCH (UID {uid} RFC822.SIZE 30)\r\n");
                }
            }
            "UID" if command.contains("BODY.PEEK[]") => {
                let uid = words[2];
                let body = format!("Subject: {selected} {uid}\r\n\r\nx\r\n");
                out += &format!(
                    "* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{body})\r\n",
                    body.len()
                );
            }
            _ => {}
        }
        out += "$T OK done\r\n";
        out.into_bytes()
    }
}

struct World {
    mailbox: Arc<Mutex<Mailbox>>,
    syncer: Syncer,
    store: SharedStore,
    account: i64,
    _tmp: TempDir,
}

impl World {
    fn new(folders: &[(&'static str, &[u32])]) -> World {
        let mailbox = Arc::new(Mutex::new(Mailbox {
            folders: folders.iter().map(|(n, u)| (*n, u.to_vec())).collect(),
            ..Mailbox::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = mailbox.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mailbox = shared.clone();
                let mut stream = BufReader::new(stream.unwrap());
                thread::spawn(move || {
                    let greeting = format!("* OK [CAPABILITY {CAPABILITY}] ready\r\n");
                    let _ = stream.get_mut().write_all(greeting.as_bytes());
                    let mut selected = String::new();
                    loop {
                        let mut line = String::new();
                        if stream.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let (tag, command) = line.trim_end().split_once(' ').unwrap();
                        let reply = mailbox.lock().unwrap().answer(command, &mut selected);
                        let mut rest = &reply[..];
                        let socket = stream.get_mut();
                        if let Some(at) = reply.windows(2).rposition(|w| w == b"$T") {
                            let _ = socket.write_all(&reply[..at]);
                            let _ = socket.write_all(tag.as_bytes());
                            rest = &reply[at + 2..];
                        }
                        let _ = socket.write_all(rest);
                    }
                });
            }
        });
        let login = Login {
            address: "me@example.org".into(),
            host: "127.0.0.1".into(),
            port,
            user: "me@example.org".into(),
            security: "plain".into(),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(&tmp.path().join("data")).unwrap();
        let account = store.save_account(&login).unwrap();
        let store = SharedStore::new(store.into());
        let password = Secret::new("hunter2".into());
        let tls = default_tls().unwrap();
        let syncer = Syncer::new(store.clone(), account, login, password, tls);
        World {
            mailbox,
            syncer,
            store,
            account,
            _tmp: tmp,
        }
    }

    fn odd(&self, odd: impl FnMut(&str) -> Option<Vec<u8>> + Send + 'static) {
        self.mailbox.lock().unwrap().odd = Some(Box::new(odd));
    }

    fn usual(&self) {
        self.mailbox.lock().unwrap().odd = None;
    }

    /// The bodies asked for since the last call.
    fn fetched(&self) -> Vec<String> {
        let seen = std::mem::take(&mut self.mailbox.lock().unwrap().seen);
        seen.iter()
            .filter(|command| command.contains("BODY.PEEK"))
            .map(|command| command.split(' ').nth(2).unwrap().to_owned())
            .collect()
    }

    /// The commands that listed a folder since the last call.
    fn listings(&self) -> Vec<String> {
        let seen = std::mem::take(&mut self.mailbox.lock().unwrap().seen);
        seen.into_iter()
            .filter(|command| command.starts_with("UID FETCH 1:*"))
            .collect()
    }

    async fn sync(&mut self) -> Report {
        self.syncer.sync().await
    }

    async fn subjects(&self, folder: &str) -> Option<Vec<String>> {
        let store = self.store.lock().await;
        let folder = store.folder(self.account, folder).unwrap()?;
        let listed = store.list(folder.id, false, 100).unwrap();
        let mut subjects: Vec<_> = listed.into_iter().map(|l| l.message.subject).collect();
        subjects.sort();
        Some(subjects)
    }

    async fn last_error(&self) -> Option<String> {
        self.store.lock().await.accounts().unwrap()[0]
            .last_error
            .clone()
    }
}

#[tokio::test]
async fn inbox_comes_first_and_a_second_pass_downloads_nothing() {
    let mut w = World::new(&[("Archive", &[1]), ("INBOX", &[1, 2])]);
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!((report.folders, report.downloaded), (2, 3));
    assert_eq!(w.fetched(), ["2", "1", "1"]);
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1", "INBOX 2"]);

    let report = w.sync().await;
    assert_eq!((report.folders, report.downloaded), (2, 0));
    assert_eq!(w.fetched(), [""; 0]);
}

#[tokio::test]
async fn a_listing_without_inbox_removes_no_folder() {
    let mut w = World::new(&[("INBOX", &[1]), ("Work", &[1])]);
    w.sync().await;
    w.odd(|command| {
        if command.starts_with("LIST") {
            Some(b"* LIST () \"/\" Other\r\n$T OK done\r\n".to_vec())
        } else {
            command
                .starts_with("EXAMINE")
                .then(|| b"$T NO gone\r\n".to_vec())
        }
    });
    let report = w.sync().await;
    assert!(
        report.errors.iter().any(|e| e.contains("INBOX")),
        "{report:?}"
    );
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1"]);
    assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"]);
}

#[tokio::test]
async fn an_unlisted_folder_is_removed_only_if_the_server_refuses_to_open_it() {
    let mut w = World::new(&[("INBOX", &[]), ("Work", &[1])]);
    w.sync().await;
    // Left out of the list, but still there.
    w.odd(|command| {
        command
            .starts_with("LIST")
            .then(|| b"* LIST () \"/\" INBOX\r\n$T OK done\r\n".to_vec())
    });
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"]);

    w.usual();
    w.mailbox.lock().unwrap().folders.pop();
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.subjects("Work").await, None);
}

/// Announces 3 messages and lists the first `n`.
fn lists_only(n: u32) -> impl FnMut(&str) -> Option<Vec<u8>> + Send {
    move |command| {
        command.contains("(UID FLAGS)").then(|| {
            let mut out = String::new();
            if !command.contains("CHANGEDSINCE") {
                for uid in 1..=n {
                    out += &format!("* {uid} FETCH (UID {uid} FLAGS ())\r\n");
                }
            }
            (out + "$T OK done\r\n").into_bytes()
        })
    }
}

#[tokio::test]
async fn a_short_listing_changes_nothing() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    w.odd(lists_only(2));
    let report = w.sync().await;
    assert!(report.errors[0].contains("2 of 3"), "{report:?}");
    assert_eq!(report.downloaded, 0);
    assert_eq!(w.last_error().await.unwrap(), report.errors[0]);
    // No mod-sequence was saved, so this pass lists everything again.
    w.usual();
    assert_eq!(w.sync().await.downloaded, 3);
    assert_eq!(w.last_error().await, None);

    // Later the server seems to have lost two, without saying they are gone.
    w.mailbox.lock().unwrap().folders[0].1 = vec![1, 2, 3, 4];
    w.odd(lists_only(1));
    let report = w.sync().await;
    assert!(!report.errors.is_empty());
    assert_eq!(w.subjects("INBOX").await.unwrap().len(), 3);
}

#[tokio::test]
async fn one_broken_folder_does_not_stop_the_others() {
    let mut w = World::new(&[("INBOX", &[1]), ("Bad", &[1]), ("No", &[1]), ("Work", &[1])]);
    w.odd(|command| match command.split(' ').nth(1) {
        // No UIDVALIDITY: the connection has to go.
        Some("Bad") => Some(b"* 1 EXISTS\r\n$T OK done\r\n".to_vec()),
        Some("No") => Some(b"$T NO broken\r\n".to_vec()),
        _ => None,
    });
    let report = w.sync().await;
    assert_eq!(report.errors.len(), 2, "{report:?}");
    assert!(report.errors[0].contains("Bad"), "{report:?}");
    assert!(report.errors[1].contains("No"), "{report:?}");
    assert_eq!((report.folders, report.downloaded), (2, 2));
    assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"]);
    let last = w.last_error().await.unwrap();
    assert!(last.contains("Bad") && last.contains("1 more"), "{last}");
}

#[tokio::test]
async fn oversized_mail_is_marked_and_not_asked_for_again() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    w.odd(|command| {
        command.contains("RFC822.SIZE").then(|| {
            b"* 1 FETCH (UID 1 RFC822.SIZE 30)\r\n* 2 FETCH (UID 2 RFC822.SIZE 200000000)\r\n\
              * 3 FETCH (UID 3 RFC822.SIZE 30)\r\n$T OK done\r\n"
                .to_vec()
        })
    });
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(report.downloaded, 2);
    assert_eq!(w.fetched(), ["3", "1"]);
    w.sync().await;
    // Not even its size.
    let seen = std::mem::take(&mut w.mailbox.lock().unwrap().seen);
    assert!(!seen.iter().any(|c| c.contains("RFC822")), "{seen:?}");
}

#[tokio::test]
async fn a_body_far_over_its_announced_size_is_marked_and_the_rest_downloaded() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    let huge = 103 << 20;
    w.odd(move |command| {
        command.starts_with("UID FETCH 2 (UID BODY").then(|| {
            let mut out = format!("* 2 FETCH (UID 2 BODY[] {{{huge}}}\r\n").into_bytes();
            out.resize(out.len() + huge, b'x');
            out.extend_from_slice(b")\r\n$T OK done\r\n");
            out
        })
    });
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(report.downloaded, 2);
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1", "INBOX 3"]);
    assert_eq!(w.fetched(), ["3", "2", "1"]);
    w.sync().await;
    assert_eq!(w.fetched(), [""; 0]);
}

#[tokio::test]
async fn a_body_the_server_will_not_give_is_asked_for_again() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    w.odd(|command| {
        if command.starts_with("UID FETCH 2 (UID BODY") {
            Some(b"$T NO try later\r\n".to_vec())
        } else {
            // Nothing at all for the oldest.
            command
                .starts_with("UID FETCH 1 (UID BODY")
                .then(|| b"$T OK done\r\n".to_vec())
        }
    });
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(report.downloaded, 1);
    w.fetched();
    w.usual();
    assert_eq!(w.sync().await.downloaded, 2);
    assert_eq!(w.fetched(), ["2", "1"]);
}

#[tokio::test]
async fn each_mode_lists_changes_its_own_way_and_everything_if_that_does_not_add_up() {
    const CHANGED: &str = "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 5)";
    const VANISHED: &str = "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 5 VANISHED)";
    const ALL: &str = "UID FETCH 1:* (UID FLAGS)";
    const UIDS: &str = "UID FETCH 1:* UID";
    for (condstore, qresync, unchanged) in [
        (true, true, &[VANISHED][..]),
        (true, false, &[CHANGED, UIDS]),
        (false, false, &[ALL]),
    ] {
        let mut w = World::new(&[("INBOX", &[1, 2])]);
        w.syncer.allowed = Capabilities { condstore, qresync };
        w.sync().await;
        w.listings();
        assert_eq!(w.sync().await.errors, [""; 0]);
        assert_eq!(w.listings(), unchanged);

        // Mail that no list of changes mentions is still found, and the other way round.
        w.mailbox.lock().unwrap().folders[0].1 = vec![2, 3, 4];
        let report = w.sync().await;
        assert_eq!(report.errors, [""; 0]);
        assert_eq!(report.downloaded, 2);
        assert_eq!(w.listings().last().unwrap(), ALL);
        let subjects = w.subjects("INBOX").await.unwrap();
        assert_eq!(subjects, ["INBOX 2", "INBOX 3", "INBOX 4"]);
    }
}

#[tokio::test]
async fn a_server_that_refuses_to_list_changes_is_asked_for_everything() {
    for qresync in [true, false] {
        let mut w = World::new(&[("INBOX", &[1])]);
        w.syncer.allowed.qresync = qresync;
        w.sync().await;
        w.odd(|command| {
            command
                .contains("CHANGEDSINCE")
                .then(|| b"$T BAD not like that\r\n".to_vec())
        });
        w.mailbox.lock().unwrap().folders[0].1 = vec![1, 2];
        w.listings();
        let report = w.sync().await;
        assert_eq!(report.errors, [""; 0]);
        assert_eq!(report.downloaded, 1);
        assert_eq!(w.listings().last().unwrap(), "UID FETCH 1:* (UID FLAGS)");
    }
}

#[tokio::test]
async fn a_folder_without_mod_sequences_is_listed_in_full() {
    let mut w = World::new(&[("INBOX", &[1, 2])]);
    w.odd(|command| {
        command.starts_with("EXAMINE").then(|| {
            b"* 2 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [NOMODSEQ] none\r\n$T OK done\r\n"
                .to_vec()
        })
    });
    assert_eq!(w.sync().await.downloaded, 2);
    w.listings();
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(report.downloaded, 0);
    assert_eq!(w.listings(), ["UID FETCH 1:* (UID FLAGS)"]);
}

#[tokio::test]
async fn a_moved_login_starts_a_new_generation() {
    let mut w = World::new(&[("INBOX", &[1, 2])]);
    w.sync().await;
    {
        let mut store = w.store.lock().await;
        let mut login = store.accounts().unwrap()[0].login.clone();
        login.user = "other@example.org".into();
        store.save_account(&login).unwrap();
        let folder = store.folder(w.account, "INBOX").unwrap().unwrap();
        assert_eq!(folder.uidvalidity, Some(0));
    }
    w.listings();
    w.fetched();
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(report.downloaded, 2);
    let folder = w.store.lock().await.folder(w.account, "INBOX");
    let folder = folder.unwrap().unwrap();
    assert_eq!(
        (folder.uidvalidity, folder.pending_uidvalidity),
        (Some(1), None)
    );
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1", "INBOX 2"]);
}

/// Offers `UNSELECT` at login and then refuses the command, after `works` times that it does not.
fn unselect_refused(mut works: u32) -> impl FnMut(&str) -> Option<Vec<u8>> + Send {
    move |command| match command {
        "UNSELECT" if works == 0 => Some(b"$T NO no mailbox is selected\r\n".to_vec()),
        "UNSELECT" => {
            works -= 1;
            None
        }
        _ => command
            .starts_with("AUTHENTICATE")
            .then(|| format!("$T OK [CAPABILITY {CAPABILITY} UNSELECT] in\r\n").into()),
    }
}

#[tokio::test]
async fn a_refused_unselect_is_not_a_refusal_to_open_the_folder() {
    let mut w = World::new(&[("INBOX", &[1]), ("Work", &[1])]);
    w.odd(unselect_refused(u32::MAX));
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.sync().await.errors, [""; 0]);

    // `Work` leaves the list, and the `UNSELECT` just before it is opened is refused.
    let mut refused = unselect_refused(1);
    w.odd(move |command| {
        if command.starts_with("LIST") {
            Some(b"* LIST () \"/\" INBOX\r\n$T OK done\r\n".to_vec())
        } else {
            refused(command)
        }
    });
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"]);
}

#[tokio::test]
async fn an_unlisted_folder_that_cannot_be_opened_right_now_is_kept() {
    for reply in [
        "NO [UNAVAILABLE] try later",
        "NO [CORRUPTION] bad index",
        "BAD what",
    ] {
        let mut w = World::new(&[("INBOX", &[1]), ("Work", &[1])]);
        w.sync().await;
        w.odd(move |command| {
            if command.starts_with("LIST") {
                Some(b"* LIST () \"/\" INBOX\r\n$T OK done\r\n".to_vec())
            } else {
                (command.split(' ').nth(1) == Some("Work"))
                    .then(|| format!("$T {reply}\r\n").into_bytes())
            }
        });
        let report = w.sync().await;
        assert_eq!(report.errors.len(), 1, "{reply}: {report:?}");
        assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"], "{reply}");
    }
}

#[tokio::test]
async fn a_message_that_has_its_size_refused_does_not_hold_up_the_others() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    w.odd(|command| {
        let set = command.strip_suffix(" (UID RFC822.SIZE)")?;
        Some(match set.strip_prefix("UID FETCH ")? {
            uid @ ("1" | "3") => {
                format!("* 1 FETCH (UID {uid} RFC822.SIZE 30)\r\n$T OK done\r\n").into()
            }
            _ => b"$T NO cannot read that\r\n".to_vec(),
        })
    });
    let report = w.sync().await;
    assert_eq!(report.errors, [""; 0]);
    assert_eq!(w.fetched(), ["3", "1"]);
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1", "INBOX 3"]);
    w.usual();
    assert_eq!(w.sync().await.downloaded, 1);
}

/// The folder was created anew: `UIDVALIDITY` 2, with `exists` messages.
fn recreated(command: &str, exists: u32) -> Option<Vec<u8>> {
    command.starts_with("EXAMINE").then(|| {
        format!(
            "* {exists} EXISTS\r\n* OK [UIDVALIDITY 2] ok\r\n\
             * OK [HIGHESTMODSEQ 9] ok\r\n$T OK done\r\n"
        )
        .into_bytes()
    })
}

async fn generation(w: &World) -> (Option<u32>, Option<u32>) {
    let folder = w.store.lock().await.folder(w.account, "INBOX");
    let folder = folder.unwrap().unwrap();
    (folder.uidvalidity, folder.pending_uidvalidity)
}

#[tokio::test]
async fn a_message_without_a_size_does_not_block_a_new_generation() {
    let mut w = World::new(&[("INBOX", &[1, 2])]);
    w.sync().await;
    w.odd(|command| {
        recreated(command, 2).or_else(|| {
            command
                .contains("RFC822.SIZE")
                .then(|| b"* 2 FETCH (UID 2 RFC822.SIZE 30)\r\n$T OK done\r\n".to_vec())
        })
    });
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(generation(&w).await, (Some(2), None));
}

#[tokio::test]
async fn a_body_that_breaks_the_connection_does_not_hold_up_older_mail() {
    for new_generation in [false, true] {
        let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
        if new_generation {
            w.sync().await;
        }
        w.odd(move |command| {
            if command.starts_with("UID FETCH 3 (UID BODY") {
                Some(b"* BYE internal error\r\n$T NO gone\r\n".to_vec())
            } else if new_generation {
                recreated(command, 3)
            } else {
                None
            }
        });
        assert_eq!(w.sync().await.errors.len(), 1);
        assert_eq!(w.sync().await.errors.len(), 1);
        assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1", "INBOX 2"]);
        if new_generation {
            assert_eq!(generation(&w).await, (Some(2), None));
        }
    }
}

#[tokio::test]
async fn an_empty_body_is_not_stored_as_the_message() {
    let mut w = World::new(&[("INBOX", &[1, 2])]);
    w.odd(|command| {
        command
            .starts_with("UID FETCH 2 (UID BODY")
            .then(|| b"* 2 FETCH (UID 2 BODY[] \"\")\r\n$T OK done\r\n".to_vec())
    });
    assert_eq!(w.sync().await.downloaded, 1);
    assert_eq!(w.subjects("INBOX").await.unwrap(), ["INBOX 1"]);
    w.usual();
    assert_eq!(w.sync().await.downloaded, 1);
}

#[tokio::test]
async fn a_short_list_of_uids_removes_nothing() {
    let mut w = World::new(&[("INBOX", &[1, 2, 3])]);
    w.syncer.allowed.qresync = false;
    w.sync().await;
    w.odd(|command| {
        (command == "UID FETCH 1:* UID").then(|| b"* 1 FETCH (UID 1)\r\n$T OK done\r\n".to_vec())
    });
    w.listings();
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.listings().last().unwrap(), "UID FETCH 1:* (UID FLAGS)");
    assert_eq!(w.subjects("INBOX").await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_mod_sequence_that_went_backwards_lists_everything() {
    let mut w = World::new(&[("INBOX", &[1])]);
    w.sync().await;
    w.odd(|command| {
        command.starts_with("EXAMINE").then(|| {
            b"* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [HIGHESTMODSEQ 3] ok\r\n$T OK done\r\n"
                .to_vec()
        })
    });
    w.listings();
    assert_eq!(w.sync().await.errors, [""; 0]);
    assert_eq!(w.listings(), ["UID FETCH 1:* (UID FLAGS)"]);
}

#[tokio::test]
async fn many_folders_that_are_unavailable_do_not_stop_the_pass() {
    let mut folders: Vec<(&'static str, &[u32])> = vec![("INBOX", &[1])];
    for n in 0..25 {
        folders.push((format!("Shared{n}").leak(), &[1]));
    }
    folders.push(("Work", &[1]));
    let mut w = World::new(&folders);
    w.odd(|command| {
        (command.starts_with("EXAMINE") && command.contains("Shared"))
            .then(|| b"$T NO [UNAVAILABLE] try later\r\n".to_vec())
    });
    let report = w.sync().await;
    assert_eq!(report.errors.len(), 25, "{report:?}");
    assert_eq!(w.subjects("Work").await.unwrap(), ["Work 1"]);
    let seen = &w.mailbox.lock().unwrap().seen;
    let logins = seen.iter().filter(|c| c.starts_with("AUTHENTICATE"));
    assert_eq!(logins.count(), 1);
}

#[tokio::test]
async fn a_change_listed_without_its_flags_lists_everything() {
    for qresync in [true, false] {
        let mut w = World::new(&[("INBOX", &[1])]);
        w.syncer.allowed.qresync = qresync;
        w.sync().await;
        w.odd(|command| {
            command
                .contains("CHANGEDSINCE")
                .then(|| b"* 1 FETCH (UID 1)\r\n$T OK done\r\n".to_vec())
        });
        w.listings();
        assert_eq!(w.sync().await.errors, [""; 0]);
        assert_eq!(w.listings().last().unwrap(), "UID FETCH 1:* (UID FLAGS)");
    }
}

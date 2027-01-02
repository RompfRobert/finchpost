//! `ls`, `read` and `thread`. The seeded tests need no server; the offline one needs the Dovecot
//! of `tests/dovecot/up.sh` and is skipped without it.

use finchpost_core::mime;
use finchpost_core::store::{Body, Delta, Login, Store};

use super::account::{add, failure, run, stdout};
use super::common::{self, PASSWORD, proxy::Proxy};
use super::*;

fn json_out(dir: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = args.iter().chain(&["--json"]).copied().collect();
    let json = stdout(&run(dir, &args));
    assert_safe(&json);
    serde_json::from_str(&json).unwrap()
}

/// A message from lines, with the line ends that mail has.
fn mail(lines: &[&str]) -> Vec<u8> {
    lines.join("\r\n").into_bytes()
}

fn first() -> Vec<u8> {
    mail(&[
        "From: Bob <bob@example.org>",
        "To: ann@example.org",
        "Subject: plan",
        "Date: Thu, 14 Jan 2027 12:00:00 +0000",
        "Message-ID: <first@example.org>",
        "",
        "Shall we?",
        "",
    ])
}

/// A reply to [`first`] with escape sequences and a bidi override wherever a sender can put them.
fn hostile() -> Vec<u8> {
    mail(&[
        "From: =?utf-8?q?Eve=1B[31m=E2=80=AE?= <eve@example.org>",
        "To: ann@example.org",
        "Subject: =?utf-8?q?Re:_plan=1B]0;pwned=07?=",
        "Date: Fri, 15 Jan 2027 12:00:00 +0000",
        "Message-ID: <reply@example.org>",
        "In-Reply-To: <first@example.org>",
        "X-Evil: \x1b[41m",
        "Content-Type: multipart/mixed; boundary=x",
        "",
        "--x",
        "Content-Type: multipart/alternative; boundary=y",
        "",
        "--y",
        "Content-Type: text/plain; charset=utf-8",
        "",
        "plain \x1b[2Jbody",
        "--y",
        "Content-Type: text/html; charset=utf-8",
        "",
        "<p>html \x1b[2Jbody</p>",
        "--y--",
        "--x",
        "Content-Type: application/pdf",
        "Content-Disposition: attachment; filename*=utf-8''bad%1B%5B31mname.pdf",
        "",
        "data",
        "--x--",
        "",
    ])
}

/// Puts `(uid, flags, raw)` into a folder, as a sync does.
fn place(store: &mut Store, account: i64, folder: &str, mails: &[(u32, &str, Vec<u8>)]) {
    let folder = store.add_folder(account, folder).unwrap();
    let upserts = mails
        .iter()
        .map(|(uid, flags, _)| (*uid, flags.split_whitespace().map(Into::into).collect()))
        .collect();
    let delta = Delta {
        upserts,
        ..Delta::default()
    };
    store.apply_delta(folder, 1, None, &delta).unwrap();
    let bodies: Vec<_> = mails
        .iter()
        .map(|(uid, _, raw)| Body {
            uid: *uid,
            raw: raw.clone(),
            header: mime::header(raw),
        })
        .collect();
    assert_eq!(store.attach(folder, 1, &bodies).unwrap(), mails.len());
}

/// An account with mail, as a sync would leave it. No server is behind it.
fn seed(dir: &Path) {
    let mut store = Store::open(dir).unwrap();
    let login = Login {
        address: "ann@example.org".into(),
        host: "imap.example.org".into(),
        port: 993,
        user: "ann@example.org".into(),
        security: "tls".into(),
    };
    let account = store.save_account(&login).unwrap();
    let anonymous = mail(&[
        "Subject: who",
        "Date: Wed, 13 Jan 2027 12:00:00 +0000",
        "",
        "?",
        "",
    ]);
    place(
        &mut store,
        account,
        "INBOX",
        &[
            (1, "\\Seen", first()),
            (2, "", hostile()),
            (3, "\\Seen", anonymous),
        ],
    );
    let old = mail(&["From: c@example.org", "Subject: archived", "", "old", ""]);
    place(&mut store, account, "Archive", &[(1, "", old)]);
}

/// Text for a terminal: nothing that drives it or reorders it.
fn assert_safe(text: &str) {
    assert!(
        !text
            .chars()
            .any(|c| (c.is_control() && c != '\n') || c == '\u{202e}'),
        "{text:?}"
    );
}

fn subjects(listing: &Value) -> Vec<&str> {
    let messages = listing["messages"].as_array().unwrap();
    messages
        .iter()
        .map(|m| m["subject"].as_str().unwrap())
        .collect()
}

const HOSTILE_SUBJECT: &str = "Re: plan\u{1b}]0;pwned\u{7}";

/// The id of the message with this subject, as text output shows it.
fn id_of(listing: &Value, subject: &str) -> String {
    let messages = listing["messages"].as_array().unwrap();
    let found = messages.iter().find(|m| m["subject"] == subject).unwrap();
    found["id"].as_str().unwrap()[..8].to_owned()
}

#[test]
fn ls_lists_a_folder_newest_first_without_a_server() {
    let (_tmp, dir) = data_dir();
    seed(&dir);

    let listing = json_out(&dir, &["ls"]);
    assert_eq!(listing["folder"], "INBOX");
    assert_eq!(subjects(&listing), [HOSTILE_SUBJECT, "plan", "who"]);
    let newest = &listing["messages"][0];
    assert_eq!(newest["unread"], true);
    assert_eq!(newest["date"], 1_800_014_400);
    assert_eq!(newest["from"], "Eve\u{1b}[31m\u{202e} <eve@example.org>");
    assert_eq!(listing["truncated"], false);

    let shown = stdout(&run(&dir, &["ls"]));
    assert_safe(&shown);
    let lines: Vec<&str> = shown.lines().collect();
    assert_eq!(lines.len(), 3, "{shown}");
    let id = id_of(&listing, "plan");
    assert!(lines[1].starts_with(&id), "{shown}");
    assert!(lines[1].contains("2027-01-1"), "{shown}");
    assert!(lines[1].contains("Bob <bob@example.org>"), "{shown}");
    assert!(lines[0].contains(" * "), "{shown}");
    assert!(!lines[1].contains('*'), "{shown}");
    assert!(lines[2].contains("(no sender)"), "{shown}");

    assert_eq!(
        subjects(&json_out(&dir, &["ls", "--unread"])),
        [HOSTILE_SUBJECT]
    );
    assert_eq!(
        subjects(&json_out(&dir, &["ls", "--limit", "1"])),
        [HOSTILE_SUBJECT]
    );
    assert_eq!(
        subjects(&json_out(&dir, &["ls", "--folder", "Archive"])),
        ["archived"]
    );
    assert_eq!(
        json_out(&dir, &["ls", "--folder", "inbox"])["folder"],
        "INBOX"
    );

    let error = failure(&run(&dir, &["ls", "--folder", "Nope"]));
    assert!(error.contains("Archive, INBOX"), "{error}");
}

#[test]
fn read_shows_a_message_without_letting_it_drive_the_terminal() {
    let (_tmp, dir) = data_dir();
    seed(&dir);
    let id = id_of(&json_out(&dir, &["ls"]), HOSTILE_SUBJECT);

    let shown = stdout(&run(&dir, &["read", &id]));
    assert_safe(&shown);
    for part in [
        "from: Eve[31m <eve@example.org>",
        "to: ann@example.org",
        "subject: Re: plan]0;pwned",
        "2027-01-1",
        "bad[31mname.pdf (application/pdf, 4 bytes)",
        "plain [2Jbody",
    ] {
        assert!(shown.contains(part), "{part:?} in {shown}");
    }
    let message = json_out(&dir, &["read", &id]);
    assert_eq!(message["subject"], HOSTILE_SUBJECT);
    assert_eq!(message["text"], "plain \u{1b}[2Jbody");
    assert_eq!(message["attachments"][0]["name"], "bad\u{1b}[31mname.pdf");
    assert_eq!(message["html"], Value::Null);
    assert_eq!(message["headers"], Value::Null);
    assert_eq!(message["truncated"], false);

    let html = stdout(&run(&dir, &["read", &id, "--html"]));
    assert_safe(&html);
    assert_eq!(html.trim_end(), "<p>html [2Jbody</p>");
    let message = json_out(&dir, &["read", &id, "--html"]);
    assert_eq!(message["html"], "<p>html \u{1b}[2Jbody</p>");
    assert_eq!(message["text"], Value::Null);

    let headers = stdout(&run(&dir, &["read", &id, "--headers"]));
    assert_safe(&headers);
    assert!(headers.contains("X-Evil: [41m"), "{headers}");
    assert!(!headers.contains("body"), "{headers}");
    let message = json_out(&dir, &["read", &id, "--headers"]);
    let block = message["headers"].as_str().unwrap();
    assert!(block.contains("X-Evil: \u{1b}[41m"), "{block:?}");

    let both = run(&dir, &["read", &id, "--headers", "--html"]);
    assert_eq!(both.status.code(), Some(2), "{}", stderr(&both));

    let plain = id_of(&json_out(&dir, &["ls"]), "plan");
    let error = failure(&run(&dir, &["read", &plain, "--html"]));
    assert!(error.contains("no HTML"), "{error}");
}

#[test]
fn thread_lists_the_conversation_oldest_first() {
    let (_tmp, dir) = data_dir();
    seed(&dir);
    let listing = json_out(&dir, &["ls"]);

    for subject in ["plan", HOSTILE_SUBJECT] {
        let id = id_of(&listing, subject);
        let thread = json_out(&dir, &["thread", &id]);
        assert_eq!(subjects(&thread), ["plan", HOSTILE_SUBJECT]);
        assert_eq!(thread["messages"][0]["unread"], false);
        assert_eq!(thread["messages"][1]["unread"], true);
        let shown = stdout(&run(&dir, &["thread", &id]));
        assert_safe(&shown);
        assert_eq!(shown.lines().count(), 2, "{shown}");
    }
}

#[test]
fn a_bad_id_or_a_missing_account_is_explained() {
    let (_tmp, dir) = data_dir();
    for args in [&["ls"][..], &["read", "abcd"], &["thread", "abcd"]] {
        let error = failure(&run(&dir, args));
        assert!(error.contains("finchpost account add"), "{error}");
    }
    seed(&dir);
    for action in ["read", "thread"] {
        for (id, expected) in [
            ("zzzz", "not a message id"),
            ("ab", "not a message id"),
            // Not the start of any of the seeded hashes, which do not change.
            ("0000000000", "no message"),
        ] {
            let error = failure(&run(&dir, &[action, id]));
            assert!(error.contains(expected), "{id}: {error}");
        }
    }
}

#[test]
fn synced_mail_is_readable_offline_after_a_restart() {
    let Some(server) = common::server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = common::user("offline");
    let mut other = common::Client::login(server, &user);
    other.append("INBOX", "\\Seen", &first());
    other.append("INBOX", "", &hostile());
    let proxy = Proxy::start(server);
    let (_tmp, dir) = data_dir();
    let daemon = start(&dir);
    stdout(&add(&dir, &user, proxy.addr, PASSWORD));
    stdout(&run(&dir, &["sync"]));

    proxy.shutdown();
    drop(daemon);
    // Its memory keychain is empty: nothing here needs a password either.
    let _daemon = start(&dir);

    let listing = json_out(&dir, &["ls"]);
    assert_eq!(subjects(&listing), [HOSTILE_SUBJECT, "plan"]);
    let shown = stdout(&run(&dir, &["ls"]));
    assert_safe(&shown);
    assert_eq!(shown.lines().count(), 2, "{shown}");

    let id = id_of(&listing, HOSTILE_SUBJECT);
    let message = json_out(&dir, &["read", &id]);
    assert_eq!(message["text"], "plain \u{1b}[2Jbody");
    assert!(stdout(&run(&dir, &["read", &id])).contains("plain [2Jbody"));

    let thread = json_out(&dir, &["thread", &id]);
    assert_eq!(subjects(&thread), ["plan", HOSTILE_SUBJECT]);
    assert_eq!(stdout(&run(&dir, &["thread", &id])).lines().count(), 2);

    // And the server really is out of reach.
    failure(&run(&dir, &["sync"]));
}

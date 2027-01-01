//! The IMAP connection against a scripted server: what a hostile or unusual server can send.
//! Needs no Dovecot, so it runs on every system.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use finchpost_core::imap::{Connection, Error, Examine, TIMEOUT, default_tls};
use finchpost_core::store::Login;
use finchpost_proto::Secret;

const GREETING: &str = "* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN SASL-IR] ready\r\n";
const LOGGED_IN: &str = "$T OK [CAPABILITY IMAP4rev1 ENABLE CONDSTORE QRESYNC] logged in\r\n";
/// As the greeting or a reply: one byte every 50 ms, never a whole line.
const DRIP: &[u8] = b"$DRIP";
/// As a reply: a keepalive line every 100 ms, then `OK`.
const WORKING: &[u8] = b"$WORKING";

fn drip(stream: &mut TcpStream) {
    for _ in 0..200 {
        if stream.write_all(b"a").is_err() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct Script {
    port: u16,
    /// The command lines the client sent.
    seen: Arc<Mutex<Vec<String>>>,
}

/// Sends `greeting`, then answers the n-th command with `replies[n]`, `$T` being its tag. Then it
/// closes the connection, or, with an empty last reply, stays silent.
fn serve(greeting: impl Into<Vec<u8>>, replies: Vec<Vec<u8>>) -> Script {
    let greeting = greeting.into();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        if greeting == DRIP {
            return drip(reader.get_mut());
        }
        if reader.get_mut().write_all(&greeting).is_err() {
            return;
        }
        let silent = replies.last().is_some_and(Vec::is_empty);
        for reply in replies {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            log.lock().unwrap().push(line.trim_end().to_owned());
            if reply == DRIP {
                return drip(reader.get_mut());
            }
            let tag = line.split(' ').next().unwrap();
            if reply == WORKING {
                for _ in 0..8 {
                    let _ = reader.get_mut().write_all(b"* OK still working\r\n");
                    thread::sleep(Duration::from_millis(100));
                }
                let _ = write!(reader.get_mut(), "{tag} OK done\r\n");
                continue;
            }
            let mut out = Vec::new();
            let mut rest = &reply[..];
            while let Some(at) = rest.windows(2).position(|w| w == b"$T") {
                out.extend_from_slice(&rest[..at]);
                out.extend_from_slice(tag.as_bytes());
                rest = &rest[at + 2..];
            }
            out.extend_from_slice(rest);
            let _ = reader.get_mut().write_all(&out);
        }
        if silent {
            thread::sleep(Duration::from_secs(30));
        }
    });
    Script { port, seen }
}

/// A server that accepts the login and then sends `replies`.
fn session(replies: &[&[u8]]) -> Script {
    let mut all = vec![LOGGED_IN.as_bytes().to_vec()];
    all.extend(replies.iter().map(|reply| reply.to_vec()));
    serve(GREETING, all)
}

fn login(host: &str, port: u16) -> Login {
    Login {
        address: "me@example.org".into(),
        host: host.into(),
        port,
        user: "me@example.org".into(),
        security: "plain".into(),
    }
}

async fn connect_within(script: &Script, timeout: Duration) -> Result<Connection, Error> {
    Connection::connect(
        &login("127.0.0.1", script.port),
        &Secret::new("hunter2".into()),
        default_tls().unwrap(),
        timeout,
    )
    .await
}

async fn connect(script: &Script) -> Connection {
    connect_within(script, TIMEOUT).await.unwrap()
}

#[track_caller]
fn failure<T>(result: Result<T, Error>) -> String {
    match result {
        Err(Error::Failed(message)) => message,
        Err(Error::Refused(message)) => panic!("refused rather than failed: {message}"),
        Ok(_) => panic!("succeeded"),
    }
}

#[track_caller]
fn refusal<T>(result: Result<T, Error>) -> String {
    match result {
        Err(Error::Refused(message)) => message,
        Err(Error::Failed(message)) => panic!("failed rather than refused: {message}"),
        Ok(_) => panic!("succeeded"),
    }
}

#[tokio::test]
async fn capabilities_are_those_after_login_and_can_be_masked() {
    let script = session(&[]);
    let mut connection = connect(&script).await;
    assert!(connection.capabilities.condstore && connection.capabilities.qresync);
    connection.capabilities.qresync = false;
    assert!(!connection.capabilities.qresync);
}

#[tokio::test]
async fn listing_reads_vanished_uids_and_ignores_sequence_numbers() {
    let script = session(&[b"* 2 FETCH (UID 10 FLAGS (\\Seen \\Recent))\r\n\
        * VANISHED (EARLIER) 4:2,7\r\n\
        * 1 EXPUNGE\r\n\
        * 2 FETCH (UID 11 FLAGS ($Forwarded))\r\n\
        * 2 FETCH (MODSEQ (9))\r\n\
        * VANISHED 100:4294967295\r\n\
        * 5 FETCH (UID 10 MODSEQ (9))\r\n\
        * VANISHED 30\r\n\
        $T OK done\r\n"]);
    let changes = connect(&script).await.flags(None, false).await.unwrap();
    assert_eq!(
        changes.messages,
        [
            (10, vec!["\\Seen".to_owned()]),
            (11, vec!["$Forwarded".to_owned()])
        ]
    );
    // Ranges stay ranges, however wide.
    assert_eq!(changes.vanished, [2..=4, 7..=7, 100..=u32::MAX, 30..=30]);
}

#[tokio::test]
async fn a_listing_with_an_unreadable_line_fails_instead_of_losing_a_message() {
    let script = session(&[b"* 1 FETCH (UID 1 FLAGS ())\r\n\
        * 2 FETCH (broken\r\n\
        $T OK done\r\n"]);
    let message = failure(connect(&script).await.uids().await);
    assert!(message.contains("unreadable"), "{message}");
}

#[tokio::test]
async fn a_keyword_the_parser_rejects_does_not_wipe_the_flags() {
    let script =
        session(&[b"* 1 FETCH (UID 10 FLAGS (\\Seen \\Recent caf\xc3\xa9))\r\n$T OK done\r\n"]);
    let changes = connect(&script).await.flags(None, false).await.unwrap();
    assert_eq!(
        changes.messages,
        [(10, vec!["\\Seen".to_owned(), "café".to_owned()])]
    );
}

#[tokio::test]
async fn an_update_without_flags_does_not_count_as_no_flags() {
    const UPDATE: &[u8] =
        b"* 5 FETCH (UID 10 MODSEQ (9))\r\n* 6 FETCH (UID 11 FLAGS ())\r\n$T OK done\r\n";
    const OPENED: &[u8] = b"* 1 EXISTS\r\n* OK [UIDVALIDITY 5] ok\r\n\
        * 5 FETCH (UID 10 MODSEQ (9))\r\n$T OK done\r\n";
    let script = session(&[UPDATE, UPDATE, UPDATE, OPENED]);
    let mut connection = connect(&script).await;
    let since = connection.flags(NonZeroU64::new(3), false).await.unwrap();
    assert_eq!(since.messages, [(11, vec![])]);
    // A full listing must name the flags of every message.
    failure(connection.flags(None, false).await);
    assert_eq!(connection.uids().await.unwrap(), [10, 11]);
    let how = Examine::QResync {
        uid_validity: NonZeroU32::new(5).unwrap(),
        modseq: NonZeroU64::new(3).unwrap(),
    };
    let selected = connection.examine("INBOX", how).await.unwrap();
    assert_eq!(selected.changes.messages, []);
}

#[tokio::test]
async fn a_message_over_the_limit_is_not_asked_for() {
    let script = session(&[b"$T OK done\r\n"]);
    let mut connection = connect(&script).await;
    let message = refusal(connection.body(3, 200 << 20).await);
    assert!(message.contains("limit"), "{message}");
    assert_eq!(connection.uids().await.unwrap(), [0_u32; 0]);
    assert_eq!(script.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_size_that_cannot_be_read_counts_as_too_large() {
    let script = session(&[b"* 1 FETCH (UID 3 RFC822.SIZE 99999999999)\r\n$T OK done\r\n"]);
    let sizes = connect(&script).await.sizes(&[3]).await.unwrap();
    assert_eq!(sizes.into_iter().collect::<Vec<_>>(), [(3, u32::MAX)]);
}

#[tokio::test]
async fn login_is_used_where_plain_is_not_offered_and_never_where_disabled() {
    let script = serve(
        "* OK [CAPABILITY IMAP4rev1] ready\r\n",
        vec![LOGGED_IN.as_bytes().to_vec()],
    );
    connect(&script).await;
    let sent = script.seen.lock().unwrap().join("\n");
    assert!(sent.contains(" LOGIN "), "{sent}");

    let script = serve(
        "* OK [CAPABILITY IMAP4rev1 LOGINDISABLED] ready\r\n",
        vec![],
    );
    let message = failure(connect_within(&script, TIMEOUT).await);
    assert!(message.contains("password login"), "{message}");
    assert!(script.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_body_with_a_nul_byte_is_still_read() {
    let script = session(&[b"* 1 FETCH (UID 3 BODY[] {6}\r\nab\0cd\n)\r\n$T OK done\r\n"]);
    let body = connect(&script).await.body(3, 6).await.unwrap();
    assert_eq!(body.as_deref(), Some(&b"ab\0cd\n"[..]));
    let sent = script.seen.lock().unwrap().join("\n");
    assert!(sent.contains("BODY.PEEK[]"), "{sent}");
}

#[tokio::test]
async fn a_missing_body_is_none() {
    let script = session(&[b"$T OK done\r\n"]);
    assert_eq!(connect(&script).await.body(3, 6).await.unwrap(), None);
}

#[tokio::test]
async fn a_refusal_carries_no_control_characters_and_keeps_the_session() {
    let script = session(&[
        b"$T NO gone\x1b[31m\x07 \xe2\x80\xae\r\n",
        b"* 1 EXISTS\r\n* OK [UIDVALIDITY 5] ok\r\n$T OK done\r\n",
    ]);
    let mut connection = connect(&script).await;
    let message = refusal(connection.examine("Gone", Examine::Plain).await);
    assert!(
        message.contains("gone") && !message.contains(char::is_control),
        "{message:?}"
    );
    assert!(!message.contains('\u{202e}'), "{message:?}");
    let selected = connection.examine("INBOX", Examine::Plain).await.unwrap();
    assert_eq!((selected.uid_validity, selected.exists), (5, 1));
    let sent = script.seen.lock().unwrap().join("\n");
    assert!(
        sent.contains("EXAMINE") && !sent.contains("SELECT"),
        "{sent}"
    );
}

#[tokio::test]
async fn the_previous_folder_is_closed_without_expunging_before_the_next_one() {
    const OPENED: &[u8] = b"* 0 EXISTS\r\n* OK [UIDVALIDITY 5] ok\r\n$T OK done\r\n";
    let script = serve(
        GREETING,
        vec![
            b"$T OK [CAPABILITY IMAP4rev1 UNSELECT] logged in\r\n".to_vec(),
            OPENED.to_vec(),
            b"$T OK closed\r\n".to_vec(),
            OPENED.to_vec(),
        ],
    );
    let mut connection = connect(&script).await;
    connection.examine("INBOX", Examine::Plain).await.unwrap();
    connection.examine("Sent", Examine::Plain).await.unwrap();
    let commands: Vec<String> = script.seen.lock().unwrap()[1..]
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap().to_owned())
        .collect();
    assert_eq!(commands, ["EXAMINE", "UNSELECT", "EXAMINE"]);
}

#[tokio::test]
async fn a_server_that_echoes_the_password_does_not_get_it_into_the_error() {
    // With AUTH=PLAIN the command holds the password in base64.
    let reply = b"$T NO bad password hunter2 AG1lQGV4YW1wbGUub3JnAGh1bnRlcjI=\r\n";
    let script = serve(GREETING, vec![reply.to_vec()]);
    let message = refusal(connect_within(&script, TIMEOUT).await);
    assert!(
        !message.contains("hunter2") && !message.contains("AG1lQ"),
        "{message}"
    );
    assert!(message.contains("bad password"), "{message}");
}

#[tokio::test]
async fn a_preauthenticated_greeting_is_refused() {
    let script = serve("* PREAUTH [CAPABILITY IMAP4rev1] hello\r\n", vec![]);
    let message = failure(connect_within(&script, TIMEOUT).await);
    assert!(message.contains("PREAUTH"), "{message}");
}

#[tokio::test]
async fn a_silent_server_times_out_and_the_connection_is_then_unusable() {
    let script = session(&[b""]);
    let mut connection = connect_within(&script, Duration::from_millis(300))
        .await
        .unwrap();
    let message = failure(connection.uids().await);
    assert!(message.contains("timed out"), "{message}");
    let message = failure(connection.uids().await);
    assert!(message.contains("unusable"), "{message}");

    let script = serve("", vec![Vec::new()]);
    let message = failure(connect_within(&script, Duration::from_millis(300)).await);
    assert!(message.contains("timed out"), "{message}");
}

#[tokio::test]
async fn an_endless_line_is_cut_off() {
    let script = serve(vec![b'a'; 4 << 20], vec![]);
    let message = failure(connect_within(&script, TIMEOUT).await);
    assert!(message.contains("too much"), "{message}");
}

#[tokio::test]
async fn nonsense_is_an_error() {
    for greeting in [&b"\xff\xfe\0{{{\r\n"[..], b"* OK {99999999999}\r\n", b""] {
        let script = serve(greeting, vec![]);
        failure(connect_within(&script, Duration::from_millis(500)).await);
    }
}

#[tokio::test]
async fn logout_accepts_a_server_that_closes_after_bye() {
    let script = session(&[b"* BYE see you\r\n"]);
    connect(&script).await.logout().await.unwrap();
}

#[tokio::test]
async fn plaintext_only_goes_to_loopback() {
    let result = Connection::connect(
        // TEST-NET-1: never a real host.
        &login("192.0.2.1", 143),
        &Secret::new("hunter2".into()),
        default_tls().unwrap(),
        Duration::from_secs(1),
    )
    .await;
    let message = failure(result);
    assert!(message.contains("loopback"), "{message}");
}

#[tokio::test]
async fn a_folder_without_a_readable_count_is_not_taken_for_empty() {
    let script = session(&[b"* 99999999999 EXISTS\r\n* OK [UIDVALIDITY 5] ok\r\n$T OK done\r\n"]);
    let mut connection = connect(&script).await;
    let message = failure(connection.examine("INBOX", Examine::Plain).await);
    assert!(message.contains("EXISTS"), "{message}");
}

#[tokio::test]
async fn a_trickling_server_is_given_up_on() {
    const TIMEOUT: Duration = Duration::from_millis(300);

    let script = serve(DRIP, vec![]);
    let message = failure(connect_within(&script, TIMEOUT).await);
    assert!(message.contains("too slow"), "{message}");

    let script = session(&[DRIP]);
    let mut connection = connect_within(&script, TIMEOUT).await.unwrap();
    let message = failure(connection.uids().await);
    assert!(message.contains("too slow"), "{message}");
}

#[tokio::test]
async fn a_slow_server_that_says_it_is_working_is_waited_for() {
    let script = session(&[WORKING]);
    let mut connection = connect_within(&script, Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(connection.uids().await.unwrap(), [0_u32; 0]);
}

/// The error of a STARTTLS session whose server answers the command with `reply`.
async fn starttls_failure(reply: &[u8]) -> (String, Vec<String>) {
    let script = serve("* PREAUTH hello\r\n", vec![reply.to_vec()]);
    let login = Login {
        security: "starttls".into(),
        ..login("127.0.0.1", script.port)
    };
    let password = Secret::new("hunter2".into());
    let tls = default_tls().unwrap();
    let result = Connection::connect(&login, &password, tls, TIMEOUT).await;
    let message = match result {
        Err(err) => err.to_string(),
        Ok(_) => panic!("logged in without TLS"),
    };
    let seen = script.seen.lock().unwrap().clone();
    (message, seen)
}

// The forged PREAUTH greeting of both must not skip the upgrade either.
#[tokio::test]
async fn starttls_never_goes_on_in_plaintext() {
    let injected: &[u8] = b"$T OK go\r\n* OK [CAPABILITY IMAP4rev1 AUTH=PLAIN] injected\r\n";
    for (reply, why) in [(injected, "STARTTLS"), (b"$T NO not here\r\n", "not here")] {
        let (message, seen) = starttls_failure(reply).await;
        assert!(message.contains(why), "{message}");
        assert!(
            seen.len() == 1 && seen[0].ends_with(" STARTTLS"),
            "{seen:?}"
        );
    }
}

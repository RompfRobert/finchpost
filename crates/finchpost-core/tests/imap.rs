//! The IMAP connection against Dovecot, see `tests/dovecot/up.sh`.

mod common;

use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::ops::RangeInclusive;
use std::sync::Arc;

use common::{Client, PASSWORD, proxy::Proxy, server, user};
use finchpost_core::imap::{Connection, Error, Examine, TIMEOUT, default_tls};
use finchpost_core::store::Login;
use finchpost_proto::Secret;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};

const FIRST: &[u8] = b"From: a@example.org\r\nSubject: first\r\n\r\nHello.\r\n";
const SECOND: &[u8] = b"From: b@example.org\r\nSubject: second\r\n\r\nSecond body.\r\n";

fn login(addr: SocketAddr, user: &str, security: &str) -> Login {
    Login {
        address: user.into(),
        host: addr.ip().to_string(),
        port: addr.port(),
        user: user.into(),
        security: security.into(),
    }
}

async fn connect(addr: SocketAddr, user: &str) -> Connection {
    let login = login(addr, user, "plain");
    let password = Secret::new(PASSWORD.into());
    // Account tasks are spawned, so the futures have to be `Send`.
    assert_send(Connection::connect(
        &login,
        &password,
        default_tls().unwrap(),
        TIMEOUT,
    ))
    .await
    .unwrap()
}

fn owned(flags: &[&str]) -> Vec<String> {
    flags.iter().map(|flag| (*flag).to_owned()).collect()
}

fn assert_send<T: Send>(value: T) -> T {
    value
}

#[tokio::test]
async fn folders_come_with_their_attributes() {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = user("folders");
    let mut other = Client::login(addr, &user);
    for folder in ["Sent", "Entw&APw-rfe", "Parent", "Parent/Child"] {
        other.cmd(&format!("CREATE {folder}"));
    }
    other.cmd("DELETE Parent");

    let mut connection = connect(addr, &user).await;
    let folders = connection.folders().await.unwrap();
    let folder = |name: &str| {
        folders
            .iter()
            .find(|folder| folder.name == name)
            .unwrap_or_else(|| panic!("no {name} in {folders:?}"))
    };
    assert!(folder("INBOX").selectable());
    assert!(
        folder("Sent").attributes.iter().any(|a| a == "\\Sent"),
        "{folders:?}"
    );
    assert!(!folder("Parent").selectable(), "{folders:?}");
    assert!(folder("Parent/Child").selectable());
    // The decoded name opens the folder again.
    connection
        .examine(&folder("Entwürfe").name, Examine::Plain)
        .await
        .unwrap();

    let refused = assert_send(connection.examine("Missing", Examine::Plain)).await;
    assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
    let inbox = connection.examine("INBOX", Examine::CondStore).await;
    assert_eq!(inbox.unwrap().exists, 0);
    assert_eq!(connection.uids().await.unwrap(), [0_u32; 0]);
    assert_eq!(connection.flags(None, false).await.unwrap().messages, []);
    connection.logout().await.unwrap();
}

#[tokio::test]
async fn changes_are_reported_in_every_mode() {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = user("changes");
    let mut other = Client::login(addr, &user);
    other.append("INBOX", "\\Seen", FIRST);
    other.append("INBOX", "", SECOND);
    other.append("INBOX", "", FIRST);

    let mut connection = connect(addr, &user).await;
    assert!(connection.capabilities.condstore && connection.capabilities.qresync);
    let before = connection
        .examine("INBOX", Examine::CondStore)
        .await
        .unwrap();
    assert_eq!(before.exists, 3);
    let modseq = NonZeroU64::new(before.modseq.unwrap()).unwrap();
    let all = connection.flags(None, false).await.unwrap();
    assert_eq!(
        all.messages,
        [(1, owned(&["\\Seen"])), (2, vec![]), (3, vec![])]
    );
    assert_eq!(connection.uids().await.unwrap(), [1, 2, 3]);

    other.cmd("SELECT INBOX");
    other.cmd("UID STORE 1 +FLAGS (\\Flagged)");
    other.cmd("UID STORE 2 +FLAGS (\\Deleted)");
    other.cmd("EXPUNGE");
    other.append("INBOX", "", SECOND);
    let changed = [(1, owned(&["\\Flagged", "\\Seen"])), (4, vec![])];
    let sorted = |mut messages: Vec<(u32, Vec<String>)>| {
        messages.iter_mut().for_each(|(_, flags)| flags.sort());
        messages
    };

    // CONDSTORE only: changed flags, and the UID list for removals.
    let mut condstore = connect(addr, &user).await;
    let now = condstore
        .examine("INBOX", Examine::CondStore)
        .await
        .unwrap();
    assert!(now.modseq.unwrap() > modseq.get());
    assert_eq!(now.changes.messages, []);
    let since = condstore.flags(Some(modseq), false).await.unwrap();
    assert_eq!(sorted(since.messages), changed);
    assert_eq!(condstore.uids().await.unwrap(), [1, 3, 4]);

    // QRESYNC: EXAMINE tells it all.
    let mut qresync = connect(addr, &user).await;
    qresync.enable_qresync().await.unwrap();
    let how = Examine::QResync {
        uid_validity: NonZeroU32::new(before.uid_validity).unwrap(),
        modseq,
    };
    let resumed = qresync.examine("INBOX", how).await.unwrap();
    assert_eq!(sorted(resumed.changes.messages), changed);
    assert_eq!(resumed.changes.vanished, [RangeInclusive::new(2, 2)]);
    let since = qresync.flags(Some(modseq), true).await.unwrap();
    assert_eq!(sorted(since.messages), changed);
    assert_eq!(since.vanished, [RangeInclusive::new(2, 2)]);

    // Neither: a full list, and no mod-sequence to remember.
    let mut plain = connect(addr, &user).await;
    let now = plain.examine("INBOX", Examine::Plain).await.unwrap();
    assert_eq!(now.modseq, None);
    assert_eq!(plain.flags(None, false).await.unwrap().messages.len(), 3);
}

#[tokio::test]
async fn bodies_are_read_without_marking_them_as_seen() {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = user("bodies");
    let mut other = Client::login(addr, &user);
    let large = [FIRST, &b"0123456789abcdef\r\n".repeat(20_000)].concat();
    other.append("INBOX", "", &large);
    other.append("INBOX", "", SECOND);

    let mut connection = connect(addr, &user).await;
    connection.examine("INBOX", Examine::Plain).await.unwrap();
    let sizes = connection.sizes(&[2, 1, 99]).await.unwrap();
    assert_eq!(
        sizes.into_iter().collect::<Vec<_>>(),
        [(1, large.len() as u32), (2, SECOND.len() as u32)]
    );
    let size = large.len() as u32;
    assert_eq!(connection.body(1, size).await.unwrap(), Some(large));
    assert_eq!(
        connection.body(2, 100).await.unwrap().as_deref(),
        Some(SECOND)
    );
    assert_eq!(connection.body(99, 0).await.unwrap(), None);

    other.cmd("SELECT INBOX");
    let flags = other.cmd("FETCH 1:2 (FLAGS)").join("\n");
    assert!(!flags.contains("\\Seen"), "{flags}");
}

#[tokio::test]
async fn a_wrong_password_is_refused() {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let login = login(addr, &user("wrong"), "plain");
    let password = Secret::new("not-the-password".into());
    let tls = default_tls().unwrap();
    match Connection::connect(&login, &password, tls, TIMEOUT).await {
        Err(Error::Refused(message)) => assert!(!message.contains("not-the-password")),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("logged in"),
    }
}

/// A configuration that trusts only the CA of `up.sh`.
fn trusting_the_test_ca() -> Arc<ClientConfig> {
    let path = std::env::var("FINCHPOST_TEST_CA").expect("FINCHPOST_TEST_CA");
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(path).unwrap())
        .unwrap();
    #[expect(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

#[tokio::test]
async fn tls_accepts_a_trusted_certificate_and_refuses_others() {
    let (Some(imap), Some(imaps)) = (
        server("FINCHPOST_TEST_IMAP"),
        server("FINCHPOST_TEST_IMAPS"),
    ) else {
        return;
    };
    let user = user("tls");
    let password = Secret::new(PASSWORD.into());
    for (addr, security) in [(imaps, "tls"), (imap, "starttls")] {
        let login = login(addr, &user, security);
        let mut connection =
            Connection::connect(&login, &password, trusting_the_test_ca(), TIMEOUT)
                .await
                .unwrap();
        connection.examine("INBOX", Examine::Plain).await.unwrap();

        match Connection::connect(&login, &password, default_tls().unwrap(), TIMEOUT).await {
            Err(Error::Failed(message)) => {
                assert!(message.contains("certificate"), "{security}: {message}");
            }
            Err(other) => panic!("{security}: {other}"),
            Ok(_) => panic!("{security}: trusted an unknown certificate"),
        }
    }
}

#[tokio::test]
async fn a_cut_connection_fails_and_a_new_one_works() {
    let Some(addr) = server("FINCHPOST_TEST_IMAP") else {
        return;
    };
    let user = user("cut");
    let mut other = Client::login(addr, &user);
    let large = [FIRST, &b"0123456789abcdef\r\n".repeat(20_000)].concat();
    other.append("INBOX", "", &large);
    let proxy = Proxy::start(addr);

    let mut connection = connect(proxy.addr, &user).await;
    connection.examine("INBOX", Examine::Plain).await.unwrap();
    proxy.cut_after(100_000);
    let cut = connection.body(1, 0).await;
    assert!(matches!(cut, Err(Error::Failed(_))), "{cut:?}");

    let mut connection = connect(proxy.addr, &user).await;
    connection.examine("INBOX", Examine::Plain).await.unwrap();
    assert_eq!(connection.body(1, 0).await.unwrap(), Some(large));
    proxy.cut();
    assert!(matches!(connection.uids().await, Err(Error::Failed(_))));

    proxy.shutdown();
    let login = login(proxy.addr, &user, "plain");
    let password = Secret::new(PASSWORD.into());
    let gone = Connection::connect(&login, &password, default_tls().unwrap(), TIMEOUT).await;
    assert!(matches!(gone, Err(Error::Failed(_))));
}

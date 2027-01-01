//! IMAP connections; the only module that uses `io-imap`.
//!
//! Nothing here changes mail on the server: folders are opened with `EXAMINE` and bodies are read
//! with `BODY.PEEK[]`. The server is not trusted: every network wait has a timeout, what one
//! command may send is capped, and its text loses control characters before it reaches an error.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::future::Future;
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use finchpost_proto::{Secret, text};
use io_imap::client::{ImapClientAsync, ImapClientError};
use io_imap::codec::CommandCodec;
use io_imap::codec::fragmentizer::Fragmentizer;
use io_imap::codec::imap_types::command::{CommandBody, FetchModifier, SelectParameter};
use io_imap::codec::imap_types::core::{TagGenerator, Vec1};
use io_imap::coroutine::{ImapCoroutine, ImapCoroutineState, ImapYield};
use io_imap::rfc2177::idle::{ImapIdle, ImapIdleError, ImapIdleOptions, ImapIdleYield};
use io_imap::rfc3501::examine::ImapMailboxExamineOptions;
use io_imap::rfc3501::fetch::ImapMessageFetchError;
use io_imap::rfc3501::login::ImapLoginOptions;
use io_imap::sasl::auth_plain::ImapAuthPlainOptions;
use io_imap::send::{ImapFetchPartial, ImapSend, ImapSendError, ImapSendOutput, ImapStatusError};
use io_imap::session::{
    ImapSessionOpen, ImapSessionOpenData, ImapSessionOpenOptions, ImapSessionOpenYield,
    ImapSessionTransport,
};
use io_imap::types::auth::AuthMechanism;
use io_imap::types::extensions::enable::CapabilityEnable;
use io_imap::types::fetch::{MacroOrMessageDataItemNames, MessageDataItem, MessageDataItemName};
use io_imap::types::flag::FlagFetch;
use io_imap::types::mailbox::{ListMailbox, Mailbox};
use io_imap::types::response::{Capability, Data, StatusKind};
use io_imap::types::secret::Secret as Unparsed;
use io_imap::types::sequence::{SeqOrUid, Sequence, SequenceSet};
use io_sasl::mechanism::Sasl;
use rustls::ClientConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::store::Login;

/// How long to wait for the server at each step, unless a caller chooses otherwise.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// The largest message that is downloaded.
pub const MAX_BODY: u32 = 100 * 1024 * 1024;

/// One response: a body and the line around it.
const MAX_RESPONSE: u32 = MAX_BODY + (1 << 20);
/// Everything one command may send back.
const MAX_REPLY: usize = MAX_BODY as usize + (28 << 20);
/// The same while logging in or idling, when nothing large is due.
const MAX_LOGIN_REPLY: usize = 1 << 20;
const MAX_RESPONSES: usize = 4 << 20;
/// A command may take five timeouts, for a server that sends keepalive lines while it works, and
/// one more for each of these it sends.
const PROGRESS: usize = 64 << 10;
/// The most a server gets to answer `DONE`. A connection that died during `IDLE` only shows
/// here, and someone may be waiting for it.
const DONE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The server answered `NO` or `BAD`. The connection still works.
    Refused(String),
    /// Anything else. Drop the connection.
    Failed(String),
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<ImapClientError> for Error {
    // Only the text is kept: an `io-imap` error as the source would print raw server text.
    fn from(err: ImapClientError) -> Self {
        match err.status() {
            Some(_) => refused(&err),
            None => failed(&err),
        }
    }
}

/// Server text can hold anything: keeps what is safe to print and store.
fn clean(text: impl Display) -> String {
    text::line(&text.to_string()).chars().take(500).collect()
}

/// A server can echo the login command back in its answer: takes the password out of `text`,
/// both as it is and as base64, which is how `AUTH=PLAIN` sends it.
fn hide(text: String, user: &str, password: &str) -> String {
    if password.is_empty() {
        return text;
    }
    // At least the length of base64 of `\0user\0password`.
    let encoded = 4 * (user.len() + password.len() + 2).div_ceil(3);
    let base64 = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
    let mut hidden = String::new();
    for run in text.split_inclusive(|c| !base64(c)) {
        let word = run.trim_end_matches(|c| !base64(c));
        if word.len() >= encoded {
            hidden.push('…');
            hidden.push_str(&run[word.len()..]);
        } else {
            hidden.push_str(run);
        }
    }
    let quoted = password.replace('\\', "\\\\").replace('"', "\\\"");
    hidden.replace(&quoted, "…").replace(password, "…")
}

fn failed(message: impl Display) -> Error {
    Error::Failed(clean(message))
}

fn refused(message: impl Display) -> Error {
    Error::Refused(clean(message))
}

#[expect(
    deprecated,
    reason = "ring has no post-quantum key exchange; aws-lc would need a C++ build"
)]
fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// TLS that trusts what the operating system trusts.
pub fn default_tls() -> Result<Arc<ClientConfig>, Error> {
    let config = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|err| failed(format!("TLS is not available: {err}")))?
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// What the server offers beyond plain IMAP. Clear one to make a sync do without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub condstore: bool,
    pub qresync: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// Decoded from the wire format. `INBOX` is always spelled like that.
    pub name: String,
    /// Such as `\Noselect`, `\Sent` or `\Trash`, as the server spells them.
    pub attributes: Vec<String>,
}

impl Folder {
    pub fn selectable(&self) -> bool {
        !self.attributes.iter().any(|attribute| {
            attribute.eq_ignore_ascii_case("\\Noselect")
                || attribute.eq_ignore_ascii_case("\\NonExistent")
        })
    }
}

/// How to open a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Examine {
    Plain,
    CondStore,
    /// Also reports what changed since `modseq`. Needs [`Connection::enable_qresync`] first.
    QResync {
        uid_validity: NonZeroU32,
        modseq: NonZeroU64,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// `(uid, flags)`, ascending. `\Recent` is left out.
    pub messages: Vec<(u32, Vec<String>)>,
    /// UIDs that are gone, lowest first within each range.
    pub vanished: Vec<RangeInclusive<u32>>,
    /// A UID was named and no flags for it, so `messages` may lack a change to it.
    pub unflagged: bool,
}

#[derive(Debug)]
pub struct Selected {
    pub uid_validity: u32,
    pub exists: u32,
    /// `None` if the server did not say.
    pub uid_next: Option<u32>,
    /// `None` if the folder keeps no mod-sequences or was opened with [`Examine::Plain`].
    pub modseq: Option<u64>,
    /// Only [`Examine::QResync`] reports any.
    pub changes: Changes,
}

/// A logged-in session. Drop it after [`Error::Failed`].
pub struct Connection {
    wire: Wire,
    /// As announced after the login.
    pub capabilities: Capabilities,
    unselect: bool,
    idle: bool,
    selected: bool,
    /// See [`Connection::no_such_folder`].
    missing: bool,
}

impl Connection {
    /// Connects and logs in. `login.security` is `tls`, `starttls` or `plain`, and `plain` only
    /// goes to a loopback address.
    pub async fn connect(
        login: &Login,
        password: &Secret,
        tls: Arc<ClientConfig>,
        timeout: Duration,
    ) -> Result<Connection, Error> {
        let (mut wire, data) = open(login, tls, timeout).await?;
        if data.pre_authenticated {
            return Err(failed(
                "the server skipped authentication (PREAUTH), so the password cannot be checked",
            ));
        }
        let offered = data.capability;
        let user = &login.user;
        let capability = if offered.contains(&Capability::Auth(AuthMechanism::Plain)) {
            let opts = ImapAuthPlainOptions {
                initial_request: offered.contains(&Capability::SaslIr),
                ensure_capabilities: true,
                auto_id: None,
            };
            wire.auth_plain(None, user, password.expose(), opts).await
        } else if offered.contains(&Capability::LoginDisabled) {
            return Err(failed("the server allows no password login here"));
        } else {
            let opts = ImapLoginOptions {
                ensure_capabilities: true,
                auto_id: None,
            };
            wire.login(user, password.expose(), opts).await
        }
        .map_err(|err| {
            let text = hide(err.to_string(), user, password.expose());
            match err.status() {
                Some(status) if !says_later(status) => refused(text),
                _ => failed(text),
            }
        })?;

        wire.limit = MAX_REPLY;
        let has = |name| Capability::try_from(name).is_ok_and(|c| capability.contains(&c));
        let (unselect, idle) = (has("UNSELECT"), has("IDLE"));
        Ok(Connection {
            wire,
            capabilities: Capabilities {
                condstore: capability.contains(&Capability::CondStore),
                qresync: capability.contains(&Capability::QResync),
            },
            unselect,
            idle,
            selected: false,
            missing: false,
        })
    }

    /// Every folder on the server.
    pub async fn folders(&mut self) -> Result<Vec<Folder>, Error> {
        let (Ok(reference), Ok(pattern)) = (Mailbox::try_from(""), ListMailbox::try_from("*"))
        else {
            return Err(failed("invalid LIST arguments"));
        };
        let out = self.wire.list(reference, pattern).await?;
        readable(&out.skipped, &out.partial)?;
        Ok(out
            .data
            .into_iter()
            .map(|(mailbox, _, attributes)| Folder {
                name: match mailbox {
                    Mailbox::Inbox => "INBOX".to_owned(),
                    // ponytail: a name that is not UTF-8 will not open; keep bytes if one shows up.
                    Mailbox::Other(other) => {
                        String::from_utf8_lossy(other.inner().as_ref()).into_owned()
                    }
                },
                attributes: attributes.iter().map(ToString::to_string).collect(),
            })
            .collect())
    }

    /// `ENABLE QRESYNC`, which [`Examine::QResync`] needs.
    pub async fn enable_qresync(&mut self) -> Result<(), Error> {
        let qresync = CapabilityEnable::try_from("QRESYNC").map_err(failed)?;
        let enabled = self.wire.enable(Vec1::from(qresync.clone())).await?;
        if enabled.is_some_and(|enabled| enabled.contains(&qresync)) {
            Ok(())
        } else {
            Err(refused("the server did not enable QRESYNC"))
        }
    }

    /// Opens `folder` read-only. Later calls work on it.
    pub async fn examine(&mut self, folder: &str, how: Examine) -> Result<Selected, Error> {
        let mailbox = Mailbox::try_from(folder.to_owned()).map_err(refused)?;
        let parameters = match how {
            Examine::Plain => vec![],
            Examine::CondStore => vec![SelectParameter::CondStore],
            Examine::QResync {
                uid_validity,
                modseq,
            } => vec![SelectParameter::QResync {
                uid_validity,
                mod_sequence_value: modseq,
                known_uids: None,
                seq_match_data: None,
            }],
        };
        self.missing = false;
        // Otherwise late updates of the previous folder could be read as this one's.
        if std::mem::take(&mut self.selected) && self.unselect {
            // Refused, nothing is selected. That must not read as a refusal to open `folder`.
            if let Err(err) = self.wire.unselect().await
                && err.status().is_none()
            {
                return Err(err.into());
            }
        }
        let opts = ImapMailboxExamineOptions { parameters };
        let out = self
            .wire
            .examine(mailbox, opts)
            .await
            .inspect_err(|err| self.missing = err.status().is_some_and(says_missing))?;
        readable(&out.skipped, &out.partial)?;
        self.selected = true;
        let data = out.data;
        let Some(uid_validity) = data.uid_validity else {
            return Err(failed("the server sent no UIDVALIDITY"));
        };
        // Taken as 0, a lost count would make the folder look empty.
        let Some(exists) = data.exists else {
            return Err(failed("the server sent no EXISTS"));
        };
        let modseq = match how {
            Examine::Plain => None,
            _ => data
                .highest_mod_seq
                .filter(|modseq| *modseq > 0 && !data.no_mod_seq),
        };
        let changed = data.changed.into_iter();
        let found = messages(changed.map(|fetch| fetch.items.into_inner()), &out.partial);
        let changes = Changes {
            unflagged: found.values().any(Option::is_none),
            vanished: data
                .vanished_earlier
                .iter()
                .map(|range| ordered(range.start().get(), range.end().get()))
                .collect(),
            messages: known(found),
        };
        Ok(Selected {
            uid_validity: uid_validity.get(),
            exists,
            uid_next: data.uid_next.map(NonZeroU32::get),
            modseq,
            changes,
        })
    }

    /// Whether the last [`examine`](Self::examine) was refused in a way that says there is no
    /// such folder.
    pub fn no_such_folder(&self) -> bool {
        self.missing
    }

    /// `UID FETCH 1:* (FLAGS)`, optionally only what changed since a mod-sequence. `vanished`
    /// also asks what is gone since then, and needs QRESYNC enabled.
    pub async fn flags(
        &mut self,
        changed_since: Option<NonZeroU64>,
        vanished: bool,
    ) -> Result<Changes, Error> {
        let mut modifiers = Vec::new();
        if let Some(modseq) = changed_since {
            modifiers.push(FetchModifier::ChangedSince(modseq));
            if vanished {
                modifiers.push(FetchModifier::Vanished);
            }
        }
        let names = vec![MessageDataItemName::Uid, MessageDataItemName::Flags];
        let (found, vanished) = self.listing(names, modifiers).await?;
        // Every message of a full listing has flags; among changes, one without is an update of
        // something else.
        let unflagged = found.values().any(Option::is_none);
        if changed_since.is_none() && unflagged {
            return Err(failed("the server listed a message without its flags"));
        }
        Ok(Changes {
            messages: known(found),
            vanished,
            unflagged,
        })
    }

    /// The UID of every message in the folder, ascending.
    pub async fn uids(&mut self) -> Result<Vec<u32>, Error> {
        let names = vec![MessageDataItemName::Uid];
        let (found, _) = self.listing(names, Vec::new()).await?;
        Ok(found.into_keys().collect())
    }

    /// `RFC822.SIZE` by UID. A UID that is gone is missing, and one whose size cannot be read
    /// has `u32::MAX`.
    pub async fn sizes(&mut self, uids: &[u32]) -> Result<BTreeMap<u32, u32>, Error> {
        let mut sizes = BTreeMap::new();
        for chunk in uids.chunks(500) {
            let Some(set) = sequence_set(chunk) else {
                continue;
            };
            let names = vec![MessageDataItemName::Uid, MessageDataItemName::Rfc822Size];
            let out = self.fetch(set, names, Vec::new()).await?;
            readable(&out.skipped, &out.partial)?;
            for (uid, _) in failed_items(&out.partial, "RFC822.SIZE") {
                sizes.insert(uid, u32::MAX);
            }
            for data in out.data {
                let Data::Fetch { items, .. } = data else {
                    continue;
                };
                let (mut uid, mut size) = (None, None);
                for item in items.into_inner() {
                    match item {
                        MessageDataItem::Uid(value) => uid = Some(value.get()),
                        MessageDataItem::Rfc822Size(value) => size = Some(value),
                        _ => {}
                    }
                }
                if let (Some(uid), Some(size)) = (uid, size) {
                    sizes.insert(uid, size);
                }
            }
        }
        Ok(sizes)
    }

    /// The raw message, read without marking it as seen. `None` if the server sent none it could
    /// be read from, for instance because it is gone. `size` is what [`sizes`](Self::sizes)
    /// said: over [`MAX_BODY`] it is refused without asking for the message.
    // ponytail: one round trip per message; fetch several at once if a first sync is too slow.
    pub async fn body(&mut self, uid: u32, size: u32) -> Result<Option<Vec<u8>>, Error> {
        if size > MAX_BODY {
            return Err(refused(format!(
                "a message of {size} bytes is over the limit of {MAX_BODY}"
            )));
        }
        let Some(set) = sequence_set(&[uid]) else {
            return Ok(None);
        };
        let names = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::BodyExt {
                section: None,
                partial: None,
                peek: true,
            },
        ];
        let out = self.fetch(set, names, Vec::new()).await?;
        for data in out.data {
            let Data::Fetch { items, .. } = data else {
                continue;
            };
            let items = items.into_inner();
            if !items
                .iter()
                .any(|item| matches!(item, MessageDataItem::Uid(u) if u.get() == uid))
            {
                continue;
            }
            for item in items {
                if let MessageDataItem::BodyExt {
                    section: None,
                    data,
                    ..
                } = item
                {
                    return Ok(data.into_option().map(|bytes| bytes.into_owned()));
                }
            }
        }
        Ok(raw_body(&out.partial, uid))
    }

    /// Whether the last command failed because of what the server sent, too much or nothing that
    /// can be read, and not because of the connection. Asking again would end the same way.
    pub fn rejected_reply(&self) -> bool {
        self.wire.rejected
    }

    /// Whether the server offers [`idle`](Self::idle).
    pub fn can_idle(&self) -> bool {
        self.idle
    }

    /// `IDLE` on the open folder until the server reports a change, `stop` completes or `most`
    /// is over, and then `DONE`. `true` if there was a change.
    ///
    /// Dropping this leaves the connection unusable: to end the wait, complete `stop`.
    pub async fn idle(
        &mut self,
        most: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<bool, Error> {
        self.wire.idle(most, stop).await
    }

    pub async fn logout(mut self) -> Result<(), Error> {
        Ok(self.wire.logout().await?)
    }

    async fn listing(
        &mut self,
        names: Vec<MessageDataItemName<'static>>,
        modifiers: Vec<FetchModifier>,
    ) -> Result<(Found, Vec<RangeInclusive<u32>>), Error> {
        let set = SequenceSet::try_from("1:*").map_err(failed)?;
        let out = self.fetch(set, names, modifiers).await?;
        readable(&out.skipped, &out.partial)?;
        let mut fetched = Vec::new();
        let mut vanished = Vec::new();
        for data in out.data {
            match data {
                Data::Fetch { items, .. } => fetched.push(items.into_inner()),
                Data::Vanished { known_uids, .. } => vanished.extend(ranges(&known_uids)),
                _ => {}
            }
        }
        Ok((messages(fetched, &out.partial), vanished))
    }

    /// `UID FETCH`. Not `io-imap`'s own: that one drops `VANISHED` and joins responses by
    /// sequence number, which an expunge in between reassigns.
    async fn fetch(
        &mut self,
        set: SequenceSet,
        names: Vec<MessageDataItemName<'static>>,
        modifiers: Vec<FetchModifier>,
    ) -> Result<ImapSendOutput, Error> {
        let mut send = ImapSend::<CommandCodec>::command(CommandBody::Fetch {
            modifiers,
            sequence_set: set,
            macro_or_item_names: MacroOrMessageDataItemNames::MessageDataItemNames(names),
            uid: true,
        });
        send.budget.responses = MAX_RESPONSES;
        let out = self.wire.run(Command(send)).await.inspect_err(|err| {
            self.wire.rejected |= matches!(
                err,
                ImapClientError::MessageFetch(ImapMessageFetchError::Send(
                    ImapSendError::MessageTooLong(_)
                        | ImapSendError::ResponseTooLong(_)
                        | ImapSendError::DecodingFailure(_)
                        | ImapSendError::MessageIsPoisoned(_)
                ))
            );
        })?;
        match (&out.bye, &out.tagged) {
            (None, Some(tagged)) if tagged.body.kind == StatusKind::Ok => Ok(out),
            (None, Some(tagged)) => Err(refused(format!(
                "IMAP FETCH failed: {}",
                tagged.body.text.inner()
            ))),
            (bye, _) => {
                self.wire.broken = true;
                let why = bye.as_ref().map_or("no reply", |bye| bye.text.inner());
                Err(failed(format!("IMAP FETCH failed: {why}")))
            }
        }
    }
}

/// A refused login that is the server's trouble and not the password's: it counts as a failure,
/// which is worth another try.
fn says_later(status: &ImapStatusError) -> bool {
    status.code_bytes().is_some_and(|code| {
        code.eq_ignore_ascii_case(b"UNAVAILABLE") || code.eq_ignore_ascii_case(b"INUSE")
    })
}

/// A `NO` with no code or `NONEXISTENT`. Others, such as `UNAVAILABLE`, leave the folder there.
fn says_missing(status: &ImapStatusError) -> bool {
    status.kind == StatusKind::No
        && status
            .code_bytes()
            .is_none_or(|code| code.eq_ignore_ascii_case(b"NONEXISTENT"))
}

/// Fails if the parser gave up on a line that may have named a message or a folder: leaving it
/// out would look like it was deleted.
fn readable(skipped: &[Unparsed<Box<[u8]>>], partial: &[ImapFetchPartial]) -> Result<(), Error> {
    let lost = skipped.iter().any(|line| {
        let mut words = line.declassify().split(|byte| *byte == b' ').skip(1);
        let is = |word: Option<&[u8]>, name: &str| {
            word.is_some_and(|word| word.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
        };
        let first = words.next();
        is(first, "LIST") || is(first, "VANISHED") || is(words.next(), "FETCH")
    });
    if lost || partial.iter().any(|partial| partial.uid.is_none()) {
        return Err(failed("the server sent an unreadable response"));
    }
    Ok(())
}

/// Flags by UID. `None` if the server named the UID without them.
type Found = BTreeMap<u32, Option<Vec<String>>>;

fn known(found: Found) -> Vec<(u32, Vec<String>)> {
    found
        .into_iter()
        .filter_map(|(uid, flags)| Some((uid, flags?)))
        .collect()
}

/// One entry per UID. Responses without one are updates nobody asked about.
fn messages(
    fetched: impl IntoIterator<Item = Vec<MessageDataItem<'static>>>,
    partial: &[ImapFetchPartial],
) -> Found {
    let mut messages = Found::new();
    for items in fetched {
        let (mut uid, mut flags) = (None, None);
        for item in items {
            match item {
                MessageDataItem::Uid(value) => uid = Some(value.get()),
                MessageDataItem::Flags(list) => {
                    flags = Some(
                        list.iter()
                            .filter_map(|flag| match flag {
                                FlagFetch::Flag(flag) => Some(flag.to_string()),
                                FlagFetch::Recent => None,
                            })
                            .collect(),
                    );
                }
                _ => {}
            }
        }
        if let Some(uid) = uid {
            let known = messages.entry(uid).or_default();
            if flags.is_some() {
                *known = flags;
            }
        }
    }
    for (uid, raw) in failed_items(partial, "FLAGS") {
        messages.insert(uid, Some(raw_flags(raw)));
    }
    messages
}

/// The items of that name which the parser rejected, by UID.
fn failed_items<'a>(
    partial: &'a [ImapFetchPartial],
    name: &'a str,
) -> impl Iterator<Item = (u32, &'a [u8])> {
    partial
        .iter()
        .filter_map(|partial| Some((partial.uid?.get(), &partial.failed)))
        .flat_map(|(uid, failed)| failed.iter().map(move |item| (uid, item)))
        .filter(move |(_, item)| item.name.eq_ignore_ascii_case(name))
        .map(|(uid, item)| (uid, &item.raw.declassify()[..]))
}

/// `FLAGS (\Seen odd)` with a keyword the parser rejected, such as one with an umlaut.
fn raw_flags(raw: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(raw)
        .split_once('(')
        .map_or("", |(_, list)| list.trim_end_matches(')'))
        .split_ascii_whitespace()
        .filter(|flag| !flag.eq_ignore_ascii_case("\\Recent"))
        .map(str::to_owned)
        .collect()
}

/// `4:2` means the same as `2:4`.
fn ordered(a: u32, b: u32) -> RangeInclusive<u32> {
    a.min(b)..=a.max(b)
}

fn ranges(set: &SequenceSet) -> impl Iterator<Item = RangeInclusive<u32>> {
    let value = |end: &SeqOrUid| match end {
        SeqOrUid::Value(value) => value.get(),
        SeqOrUid::Asterisk => u32::MAX,
    };
    set.0.as_ref().iter().map(move |sequence| match sequence {
        Sequence::Single(single) => ordered(value(single), value(single)),
        Sequence::Range(from, to) => ordered(value(from), value(to)),
    })
}

/// `1:3,7`. `None` if there is no UID.
fn sequence_set(uids: &[u32]) -> Option<SequenceSet> {
    let mut uids: Vec<u32> = uids.iter().copied().filter(|uid| *uid != 0).collect();
    uids.sort_unstable();
    uids.dedup();
    let text: Vec<String> = uids
        .chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .map(|run| match run {
            [only] => only.to_string(),
            _ => format!("{}:{}", run[0], run[run.len() - 1]),
        })
        .collect();
    SequenceSet::try_from(text.join(",").as_str()).ok()
}

/// A body the parser rejected, such as one with a NUL byte: takes the literal as it came.
fn raw_body(partial: &[ImapFetchPartial], uid: u32) -> Option<Vec<u8>> {
    let (_, raw) = failed_items(partial, "BODY[]").find(|(found, _)| *found == uid)?;
    let start = raw.iter().position(|byte| *byte == b'\n')? + 1;
    Some(raw[start..].to_vec())
}

/// Any command, with everything the server answered.
struct Command(ImapSend<CommandCodec>);

impl ImapCoroutine for Command {
    type Yield = ImapYield;
    type Return = Result<ImapSendOutput, ImapMessageFetchError>;

    fn resume(
        &mut self,
        fragmentizer: &mut Fragmentizer,
        arg: Option<&[u8]>,
    ) -> ImapCoroutineState<Self::Yield, Self::Return> {
        match ImapCoroutine::resume(&mut self.0, fragmentizer, arg) {
            ImapCoroutineState::Yielded(wants) => ImapCoroutineState::Yielded(wants),
            ImapCoroutineState::Complete(out) => {
                ImapCoroutineState::Complete(out.map_err(Into::into))
            }
        }
    }
}

trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

enum Stream {
    Tcp(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// The socket and the parser state of one connection.
struct Wire {
    /// `None` only while connecting.
    stream: Option<Stream>,
    fragmentizer: Fragmentizer,
    tags: TagGenerator,
    timeout: Duration,
    /// Bytes one command may receive.
    limit: usize,
    /// Set while a command runs, and left set if it does not finish: the next one would read
    /// the rest of its reply.
    broken: bool,
    /// See [`Connection::rejected_reply`].
    rejected: bool,
}

/// What one command, or the opening of a session, has received so far.
struct Progress {
    since: Instant,
    received: usize,
}

impl Progress {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            received: 0,
        }
    }
}

fn transport(message: impl Into<String>) -> ImapClientError {
    ImapClientError::Transport(message.into().into())
}

async fn timed<T>(
    limit: Duration,
    what: &str,
    step: impl Future<Output = io::Result<T>>,
) -> Result<T, ImapClientError> {
    match tokio::time::timeout(limit, step).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(transport(format!("{what} failed: {err}"))),
        Err(_) => Err(transport(format!("{what} timed out"))),
    }
}

impl Wire {
    fn socket(&mut self) -> Result<&mut dyn Socket, ImapClientError> {
        match &mut self.stream {
            Some(Stream::Tcp(stream)) => Ok(stream),
            Some(Stream::Tls(stream)) => Ok(stream.as_mut()),
            None => Err(transport("not connected")),
        }
    }

    /// Reads into `buf` and counts towards the limits. 0 is the end of the stream.
    async fn read(
        &mut self,
        buf: &mut [u8],
        progress: &mut Progress,
    ) -> Result<usize, ImapClientError> {
        let timeout = self.timeout;
        let socket = self.socket()?;
        let n = timed(timeout, "reading from the server", socket.read(buf)).await?;
        progress.received += n;
        if progress.received > self.limit {
            self.rejected = true;
            return Err(transport("the server sent too much"));
        }
        // The timeout above restarts on every byte, so a trickle needs a limit of its own.
        let allowed = timeout * (5 + (progress.received / PROGRESS) as u32);
        if progress.since.elapsed() > allowed {
            return Err(transport("the server is too slow"));
        }
        Ok(n)
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), ImapClientError> {
        let timeout = self.timeout;
        let socket = self.socket()?;
        timed(timeout, "writing to the server", async {
            socket.write_all(bytes).await?;
            socket.flush().await
        })
        .await
    }
}

impl Wire {
    /// See [`Connection::idle`]. Not [`run`](ImapClientAsync::run): its timeout and slowness
    /// limit would end the wait.
    async fn idle(
        &mut self,
        most: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<bool, Error> {
        if std::mem::replace(&mut self.broken, true) {
            return Err(failed("the connection is unusable after an error"));
        }
        let (timeout, limit) = (self.timeout, self.limit);
        self.limit = MAX_LOGIN_REPLY;
        // Set to send `DONE`. The refresh of `io-imap` is never due.
        let done = Arc::new(AtomicBool::new(false));
        let options = ImapIdleOptions {
            timeout: Some(Duration::MAX),
        };
        let mut coroutine = ImapIdle::new(done.clone(), options);
        let over = async {
            tokio::select! {
                () = stop => {}
                () = tokio::time::sleep(most) => {}
            }
        };
        let mut over = std::pin::pin!(over);
        let mut buf = [0; 16 * 1024];
        let mut arg: Option<&[u8]> = None;
        let mut progress = Progress::new();
        let (mut answered, mut closed, mut changed) = (false, false, false);
        let mut tag;
        loop {
            match coroutine.resume(&mut self.fragmentizer, arg.take()) {
                ImapCoroutineState::Complete(Ok(())) => {
                    (self.timeout, self.limit, self.broken) = (timeout, limit, false);
                    return Ok(changed);
                }
                // A `NO` to `IDLE`, not one to `DONE`: that one fails like any other error.
                ImapCoroutineState::Complete(Err(
                    err @ (ImapIdleError::No(_) | ImapIdleError::Bad(_)),
                )) if !done.load(Ordering::SeqCst) => {
                    (self.timeout, self.limit, self.broken) = (timeout, limit, false);
                    return Err(refused(err));
                }
                ImapCoroutineState::Complete(Err(err)) => return Err(failed(err)),
                ImapCoroutineState::Yielded(ImapIdleYield::WantsTag) => {
                    tag = self.tags.generate();
                    arg = Some(tag.as_ref().as_bytes());
                }
                ImapCoroutineState::Yielded(ImapIdleYield::WantsWrite(bytes)) => {
                    // `DONE`: from here on the server has to answer, and soon.
                    if done.load(Ordering::SeqCst) {
                        self.timeout = timeout.min(DONE_TIMEOUT);
                        progress.since = Instant::now();
                    }
                    self.write(&bytes).await?;
                }
                ImapCoroutineState::Yielded(ImapIdleYield::Event(event)) => {
                    // Not the keepalives, such as `OK Still here`: those are no mailbox data.
                    if !event.data.is_empty() {
                        changed = true;
                        done.store(true, Ordering::SeqCst);
                    }
                }
                ImapCoroutineState::Yielded(ImapIdleYield::WantsRead) => {
                    if closed {
                        return Err(failed("the server closed the connection"));
                    }
                    // Nothing borrows `buf` from here on.
                    arg = None;
                    // The first answer and the one to `DONE` are due; in between the server
                    // may be silent for as long as it likes.
                    let n = if !answered || done.load(Ordering::SeqCst) {
                        self.read(&mut buf, &mut progress).await?
                    } else {
                        let socket = self.socket()?;
                        let read = tokio::select! {
                            biased;
                            // Resumed without bytes, the coroutine sends `DONE`.
                            () = &mut over => {
                                done.store(true, Ordering::SeqCst);
                                continue;
                            }
                            read = socket.read(&mut buf) => read,
                        };
                        let n = read.map_err(|err| {
                            failed(format!("reading from the server failed: {err}"))
                        })?;
                        progress.received += n;
                        if progress.received > self.limit {
                            return Err(failed("the server sent too much"));
                        }
                        n
                    };
                    (answered, closed) = (true, n == 0);
                    arg = Some(&buf[..n]);
                }
            }
        }
    }
}

impl ImapClientAsync for Wire {
    // An `async fn` could not promise that the future is `Send`.
    #[allow(clippy::manual_async_fn)]
    fn run<C, T, E>(
        &mut self,
        mut coroutine: C,
    ) -> impl Future<Output = Result<T, ImapClientError>> + Send
    where
        C: ImapCoroutine<Yield = ImapYield, Return = Result<T, E>> + Send,
        T: Send,
        E: Send,
        ImapClientError: From<E>,
    {
        async move {
            if std::mem::replace(&mut self.broken, true) {
                return Err(transport("the connection is unusable after an error"));
            }
            self.rejected = false;
            let mut buf = [0; 16 * 1024];
            let mut arg: Option<&[u8]> = None;
            let mut progress = Progress::new();
            let mut closed = false;
            let mut tag;
            loop {
                match coroutine.resume(&mut self.fragmentizer, arg.take()) {
                    ImapCoroutineState::Complete(Ok(out)) => {
                        self.broken = false;
                        return Ok(out);
                    }
                    ImapCoroutineState::Complete(Err(err)) => {
                        let err = ImapClientError::from(err);
                        // A NO or BAD ends the command properly.
                        self.broken = err.status().is_none();
                        return Err(err);
                    }
                    ImapCoroutineState::Yielded(ImapYield::WantsTag) => {
                        tag = self.tags.generate();
                        arg = Some(tag.as_ref().as_bytes());
                    }
                    ImapCoroutineState::Yielded(ImapYield::WantsRead) => {
                        if closed {
                            return Err(transport("the server closed the connection"));
                        }
                        let n = self.read(&mut buf, &mut progress).await?;
                        closed = n == 0;
                        arg = Some(&buf[..n]);
                    }
                    ImapCoroutineState::Yielded(ImapYield::WantsWrite(bytes)) => {
                        self.write(&bytes).await?;
                    }
                }
            }
        }
    }
}

/// Connects, reads the greeting and upgrades with STARTTLS if asked to. Does not log in.
async fn open(
    login: &Login,
    tls: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<(Wire, ImapSessionOpenData), Error> {
    let (host, port) = (login.host.clone(), login.port);
    let (transport_kind, starttls) = match login.security.as_str() {
        "tls" => (ImapSessionTransport::Tls { host, port }, false),
        "starttls" => (ImapSessionTransport::Tcp { host, port }, true),
        "plain" => (ImapSessionTransport::Tcp { host, port }, false),
        other => return Err(failed(format!("unknown security `{other}`"))),
    };
    let plain = login.security == "plain";
    let opts = ImapSessionOpenOptions {
        starttls,
        ..Default::default()
    };
    let mut session = ImapSessionOpen::new(transport_kind, None::<Sasl>, opts);
    let mut wire = Wire {
        stream: None,
        fragmentizer: Fragmentizer::new(MAX_RESPONSE),
        tags: TagGenerator::new(),
        timeout,
        limit: MAX_LOGIN_REPLY,
        broken: false,
        rejected: false,
    };
    let connector = TlsConnector::from(tls);
    let mut buf = [0; 16 * 1024];
    let mut arg: Option<&[u8]> = None;
    let mut progress = Progress::new();
    let mut closed = false;
    let mut tag;
    loop {
        match session.resume(&mut wire.fragmentizer, arg.take()) {
            ImapCoroutineState::Complete(Ok(data)) => return Ok((wire, data)),
            ImapCoroutineState::Complete(Err(err)) => {
                return Err(ImapClientError::from(err).into());
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsTcpConnect { host, port }) => {
                let tcp = tcp(&host, port, plain, timeout).await?;
                wire.stream = Some(Stream::Tcp(tcp));
                progress.since = Instant::now();
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsTlsConnect { host, port }) => {
                let tcp = tcp(&host, port, false, timeout).await?;
                wire.stream = Some(encrypt(&connector, &host, tcp, timeout).await?);
                progress.since = Instant::now();
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsTlsUpgrade) => {
                let Some(Stream::Tcp(tcp)) = wire.stream.take() else {
                    return Err(failed("STARTTLS without a plain connection"));
                };
                wire.stream = Some(encrypt(&connector, &login.host, tcp, timeout).await?);
                progress.since = Instant::now();
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsUnixConnect(_)) => {
                return Err(failed("Unix sockets are not supported"));
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsTag) => {
                tag = wire.tags.generate();
                arg = Some(tag.as_ref().as_bytes());
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsRead) => {
                if closed {
                    return Err(failed("the server closed the connection"));
                }
                let n = wire.read(&mut buf, &mut progress).await?;
                closed = n == 0;
                arg = Some(&buf[..n]);
            }
            ImapCoroutineState::Yielded(ImapSessionOpenYield::WantsWrite(bytes)) => {
                wire.write(&bytes).await?;
            }
        }
    }
}

async fn tcp(host: &str, port: u16, plain: bool, timeout: Duration) -> Result<TcpStream, Error> {
    let what = format!("looking up {host}");
    let addrs: Vec<_> = timed(timeout, &what, lookup_host((host, port)))
        .await?
        .collect();
    // The addresses that are checked are the ones connected to.
    if plain
        && !addrs
            .iter()
            .all(|addr| addr.ip().to_canonical().is_loopback())
    {
        return Err(failed(format!(
            "{host} is not a loopback address: without TLS the password would be readable"
        )));
    }
    let what = format!("connecting to {host}:{port}");
    let mut last = failed(format!("{host} has no address"));
    // One timeout each: a dead IPv6 route must leave time for IPv4.
    for addr in addrs {
        match timed(timeout, &what, TcpStream::connect(addr)).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last = err.into(),
        }
    }
    Err(last)
}

async fn encrypt(
    connector: &TlsConnector,
    host: &str,
    tcp: TcpStream,
    timeout: Duration,
) -> Result<Stream, Error> {
    let name = ServerName::try_from(host.to_owned()).map_err(failed)?;
    let what = format!("the TLS handshake with {host}");
    let stream = timed(timeout, &what, connector.connect(name, tcp)).await?;
    Ok(Stream::Tls(Box::new(stream)))
}

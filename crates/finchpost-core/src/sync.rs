//! One pass over an account: brings the store in line with the server, folder by folder, and
//! changes nothing there. In between, [`Syncer::idle`] waits for `INBOX` to change, and
//! [`Syncer::sync_inbox`] is a pass over that folder alone.
//!
//! Per folder, first the list of messages: what is new, changed or gone is applied in one
//! transaction, together with the mod-sequence it is true for. Then the bodies that are missing
//! are downloaded, newest first, in batches. So a pass that stops anywhere, by an error or by being
//! dropped, is completed by the next one.
//!
//! Nothing is removed here unless the server says so: by `VANISHED`, by a complete list of UIDs,
//! or, for a folder, by leaving it out of a list that has `INBOX` and saying that there is none
//! to open.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use finchpost_proto::Secret;
use rustls::ClientConfig;
use tokio::time::{Instant, sleep_until};

use crate::imap::{self, Capabilities, Connection, Examine, MAX_BODY, Selected, TIMEOUT};
use crate::mime;
use crate::store::{Body, Delta, Login, SharedStore, Store, with_store};

/// Marks a message that is too large or too broken to download. It is not asked for again.
pub const REJECTED: &str = "too large or broken to download";
/// Marks a message that the server did not send when asked. Each pass asks again.
pub const UNREADABLE: &str = "the server did not send it";

/// How many sizes are asked for at once.
const CHUNK: usize = 100;
/// A batch is committed when it has this many messages or bytes.
const BATCH_COUNT: usize = 50;
const BATCH_BYTES: usize = 8 << 20;
/// A pass gives up when it has lost this many connections.
const MAX_LOST: usize = 20;

/// What a pass did.
#[derive(Debug, Default)]
pub struct Report {
    /// Folders synced without an error.
    pub folders: usize,
    /// Messages downloaded, counting each folder they are in.
    pub downloaded: usize,
    /// Why folders, or the whole pass, failed. Messages that are skipped are not errors.
    pub errors: Vec<String>,
}

/// What `EXAMINE` says about a folder that changes with its mail: UIDVALIDITY, how many messages,
/// the next UID and the mod-sequence.
type Seen = (u32, u32, Option<u32>, Option<u64>);

fn seen(selected: &Selected) -> Seen {
    let Selected {
        uid_validity,
        exists,
        uid_next,
        modseq,
        ..
    } = *selected;
    (uid_validity, exists, uid_next, modseq)
}

/// With mod-sequences where the connection uses them.
fn examined(capabilities: Capabilities) -> Examine {
    if capabilities.condstore || capabilities.qresync {
        Examine::CondStore
    } else {
        Examine::Plain
    }
}

/// Syncs one account. Keeps its connection between passes, as long as that works.
///
/// [`sync`](Self::sync) can be dropped at any point. What has begun to be written is still
/// written, and the connection is closed.
pub struct Syncer {
    /// How long to wait for the server at each step.
    pub timeout: Duration,
    /// The extensions to use where the server offers them. Applies to new connections.
    pub allowed: Capabilities,
    store: SharedStore,
    account: i64,
    login: Login,
    password: Secret,
    tls: Arc<ClientConfig>,
    connection: Option<Connection>,
    /// `INBOX` as the last pass found it, if that pass synced it.
    inbox: Option<Seen>,
    /// See [`Syncer::login_refused`].
    refused: bool,
}

enum Failure {
    Imap(imap::Error),
    /// The store does not work: nothing else will either.
    Store(anyhow::Error),
    /// This folder cannot be synced as the server answers now.
    Folder(String),
}

impl From<imap::Error> for Failure {
    fn from(err: imap::Error) -> Self {
        Self::Imap(err)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(err: anyhow::Error) -> Self {
        Self::Store(err)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Imap(err) => err.fmt(f),
            Self::Store(err) => write!(f, "{err:#}"),
            Self::Folder(message) => f.write_str(message),
        }
    }
}

/// A folder during step 2.
struct Download<'a> {
    folder: i64,
    uidvalidity: u32,
    /// Downloaded and not yet committed: UID and raw bytes.
    batch: Vec<(u32, Vec<u8>)>,
    report: &'a mut Report,
    /// Set when a message is marked [`REJECTED`] for breaking the connection.
    rejected: &'a mut bool,
}

impl Syncer {
    pub fn new(
        store: SharedStore,
        account: i64,
        login: Login,
        password: Secret,
        tls: Arc<ClientConfig>,
    ) -> Syncer {
        Syncer {
            timeout: TIMEOUT,
            allowed: Capabilities {
                condstore: true,
                qresync: true,
            },
            store,
            account,
            login,
            password,
            tls,
            connection: None,
            inbox: None,
            refused: false,
        }
    }

    /// A full pass: every folder, `INBOX` first. Records in the store when it succeeded, or why
    /// it did not.
    pub async fn sync(&mut self) -> Report {
        self.run(false).await
    }

    /// A pass over `INBOX` only. Records why it failed; success says nothing about the account.
    pub async fn sync_inbox(&mut self) -> Report {
        self.run(true).await
    }

    /// Whether the last pass synced `INBOX`, so that [`idle`](Self::idle) has something to wait
    /// for.
    pub fn inbox_synced(&self) -> bool {
        self.inbox.is_some()
    }

    /// Whether the server refused the login of the last pass: only someone asking may try again.
    pub fn login_refused(&self) -> bool {
        self.refused
    }

    /// Waits for `INBOX` to change, for at most `most` or until `stop` completes: with `IDLE`
    /// where the server can, and else without hearing of it. `true` if it changed, which may
    /// have been since its last sync.
    ///
    /// After an error the connection is gone. It is also an error if the last pass left none:
    /// only a pass logs in, and records why it could not.
    pub async fn idle(
        &mut self,
        most: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<bool, imap::Error> {
        let end = Instant::now() + most;
        let Some(mut connection) = self.connection.take() else {
            let lost = "the last sync lost the connection";
            return Err(imap::Error::Failed(lost.into()));
        };
        let mut stop = std::pin::pin!(stop);
        let mut stopped = false;
        if connection.can_idle() {
            let how = examined(connection.capabilities);
            let selected = connection.examine("INBOX", how).await?;
            // What arrived during the pass is not reported again.
            if self.inbox != Some(seen(&selected)) {
                self.connection = Some(connection);
                return Ok(true);
            }
            let wake = async {
                stop.as_mut().await;
                stopped = true;
            };
            match connection.idle(most, wake).await {
                // Offered and then refused: as if it was not offered.
                Err(imap::Error::Refused(_)) => {}
                changed => {
                    let changed = changed?;
                    self.connection = Some(connection);
                    return Ok(changed);
                }
            }
        }
        self.connection = Some(connection);
        if !stopped {
            tokio::select! {
                () = stop => {}
                () = sleep_until(end) => {}
            }
        }
        Ok(false)
    }

    async fn run(&mut self, only_inbox: bool) -> Report {
        let mut report = Report::default();
        if let Err(failure) = self.pass(only_inbox, &mut report).await {
            report.errors.push(failure.to_string());
        }
        let error = match &report.errors[..] {
            [] => None,
            [one] => Some(one.clone()),
            // The refusal that ended the pass says why nothing happens now.
            [.., last] if self.refused => Some(last.clone()),
            [first, rest @ ..] => Some(format!("{first} (and {} more)", rest.len())),
        };
        let (account, refused) = (self.account, self.refused);
        let recorded = self
            .store(move |store| match error {
                None if only_inbox => Ok(()),
                None => {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
                    store.set_synced(account, now.as_secs().try_into()?)
                }
                Some(error) => store.set_sync_error(account, &error, refused),
            })
            .await;
        if let Err(err) = recorded {
            report.errors.push(format!("{err:#}"));
        }
        report
    }

    async fn store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        with_store(&self.store, work).await
    }

    async fn connect(&mut self) -> Result<Connection, imap::Error> {
        let tls = self.tls.clone();
        let mut connection = Connection::connect(&self.login, &self.password, tls, self.timeout)
            .await
            .inspect_err(|err| self.refused = matches!(err, imap::Error::Refused(_)))?;
        let offered = connection.capabilities;
        let mut qresync = offered.qresync && self.allowed.qresync;
        if qresync {
            match connection.enable_qresync().await {
                Err(imap::Error::Refused(_)) => qresync = false,
                other => other?,
            }
        }
        // From here on, what this connection is used for.
        connection.capabilities = Capabilities {
            qresync,
            condstore: offered.condstore && self.allowed.condstore,
        };
        Ok(connection)
    }

    /// The folder list, on the connection of the last pass or, if that is gone, a new one.
    async fn list(&mut self) -> Result<(Connection, Vec<imap::Folder>), imap::Error> {
        if let Some(mut connection) = self.connection.take()
            && let Ok(folders) = connection.folders().await
        {
            return Ok((connection, folders));
        }
        let mut connection = self.connect().await?;
        let folders = connection.folders().await?;
        Ok((connection, folders))
    }

    async fn pass(&mut self, only_inbox: bool, report: &mut Report) -> Result<(), Failure> {
        (self.inbox, self.refused) = (None, false);
        let (connection, listed) = self.list().await?;
        let has_inbox = listed.iter().any(|folder| folder.name == "INBOX");
        // The folders to sync, and then those that may be gone.
        let mut folders: Vec<(String, bool)> = listed
            .iter()
            .filter(|folder| folder.selectable())
            .map(|folder| (folder.name.clone(), true))
            .collect();
        folders.sort_by_key(|(name, _)| name != "INBOX");
        if only_inbox {
            folders.retain(|(name, _)| name == "INBOX");
        } else if has_inbox {
            let account = self.account;
            let known = self.store(move |store| store.folders(account)).await?;
            let listed: BTreeSet<&str> = folders.iter().map(|(name, _)| name.as_str()).collect();
            let unlisted: Vec<_> = known
                .into_iter()
                .filter(|folder| !listed.contains(folder.name.as_str()))
                .map(|folder| (folder.name, false))
                .collect();
            folders.extend(unlisted);
        } else {
            let doubt = "the folder list has no INBOX, so no folder was removed";
            report.errors.push(doubt.into());
        }

        let mut connection = Some(connection);
        let mut lost = 0;
        for (name, listed) in folders {
            loop {
                let mut live = match connection.take() {
                    Some(live) => live,
                    None => self.connect().await?,
                };
                let mut rejected = false;
                let done = if listed {
                    let done = self.folder(&mut live, &name, report, &mut rejected).await;
                    done.map(Some)
                } else {
                    self.remove_if_gone(&mut live, &name).await.map(|()| None)
                };
                match done {
                    Ok(found) => {
                        if name == "INBOX" {
                            self.inbox = found;
                        }
                        report.folders += usize::from(listed);
                        connection = Some(live);
                    }
                    Err(failure @ Failure::Store(_)) => return Err(failure),
                    Err(Failure::Imap(imap::Error::Failed(why))) => {
                        lost += 1;
                        if lost > MAX_LOST {
                            return Err(imap::Error::Failed(why).into());
                        }
                        // The message that did it is marked now, so the next try gets further.
                        if rejected {
                            continue;
                        }
                        report.errors.push(format!("{name:?}: {why}"));
                    }
                    Err(failure) => {
                        report.errors.push(format!("{name:?}: {failure}"));
                        connection = Some(live);
                    }
                }
                break;
            }
        }
        self.connection = connection;
        // The last folder broke it, and `INBOX` needs one to be waited on.
        if self.connection.is_none() && self.inbox.is_some() {
            self.connection = Some(self.connect().await?);
        }
        Ok(())
    }

    /// A folder the server does not list is removed once it also says there is none to open.
    async fn remove_if_gone(&self, connection: &mut Connection, name: &str) -> Result<(), Failure> {
        match connection.examine(name, Examine::Plain).await {
            Ok(_) => Ok(()),
            Err(imap::Error::Refused(_)) if connection.no_such_folder() => {
                let (account, name) = (self.account, name.to_owned());
                self.store(move |store| match store.folder(account, &name)? {
                    Some(folder) => store.remove_folder(folder.id),
                    None => Ok(()),
                })
                .await?;
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn folder(
        &self,
        connection: &mut Connection,
        name: &str,
        report: &mut Report,
        rejected: &mut bool,
    ) -> Result<Seen, Failure> {
        let how = examined(connection.capabilities);
        let selected = connection.examine(name, how).await?;
        let found = seen(&selected);
        let uidvalidity = selected.uid_validity;
        let exists = selected.exists as usize;
        // One that cannot be stored counts as none.
        let modseq = selected.modseq.filter(|m| i64::try_from(*m).is_ok());

        let (account, owned) = (self.account, name.to_owned());
        let (folder, known) = self
            .store(move |store| {
                let id = store.add_folder(account, &owned)?;
                let folder = store.folder(account, &owned)?;
                Ok((folder, store.uids(id, uidvalidity)?))
            })
            .await?;
        let Some(folder) = folder else {
            return Err(Failure::Folder("the folder is gone from the store".into()));
        };
        let known: BTreeSet<u32> = known.into_iter().collect();

        // Step 1: what changed since this generation was last listed, or else everything.
        let since = if folder.uidvalidity == Some(uidvalidity) {
            folder.modseq
        } else if folder.pending_uidvalidity == Some(uidvalidity) {
            folder.pending_modseq
        } else {
            None
        };
        let since = since
            .filter(|since| modseq.is_some_and(|now| *since <= now))
            .and_then(NonZeroU64::new);
        let mut delta = None;
        if let Some(since) = since {
            delta = match changes(connection, since, &known, exists).await {
                // A server can offer mod-sequences and still not list changes by them.
                Err(Failure::Imap(imap::Error::Refused(_))) => None,
                other => other?,
            };
        }
        let delta = match delta {
            Some(delta) => delta,
            None => everything(connection, &known, exists).await?,
        };
        let id = folder.id;
        self.store(move |store| store.apply_delta(id, uidvalidity, modseq, &delta))
            .await?;

        // Step 2.
        let mut download = Download {
            folder: id,
            uidvalidity,
            batch: Vec::new(),
            report,
            rejected,
        };
        let done = self.bodies(connection, &mut download).await;
        // Both also after an error: what has arrived is kept, and a message that fails every time
        // must not hold back a new generation that has everything else.
        self.commit(&mut download).await?;
        self.store(move |store| store.switch_generation(id, uidvalidity))
            .await?;
        done.map(|()| found)
    }

    async fn bodies(
        &self,
        connection: &mut Connection,
        download: &mut Download<'_>,
    ) -> Result<(), Failure> {
        let (folder, uidvalidity) = (download.folder, download.uidvalidity);
        let wanted = self
            .store(move |store| {
                let mut wanted = store.needs_bodies(folder, uidvalidity)?;
                // Last, so that they never hold up new mail.
                wanted.extend(store.failed_with(folder, uidvalidity, UNREADABLE)?);
                Ok(wanted)
            })
            .await?;
        let mut bytes = 0;
        for chunk in wanted.chunks(CHUNK) {
            let sizes = match connection.sizes(chunk).await {
                // One message can make the server refuse them all.
                Err(imap::Error::Refused(_)) => sizes_one_by_one(connection, chunk).await?,
                other => other?,
            };
            for &uid in chunk {
                // Gone, perhaps: the next list of the folder will tell. Marked all the same, or a
                // new generation would wait for it for ever.
                let Some(&size) = sizes.get(&uid) else {
                    self.mark(download, uid, UNREADABLE).await?;
                    continue;
                };
                if size > MAX_BODY {
                    // `u32::MAX` is a size that could not be read.
                    let why = if size == u32::MAX {
                        UNREADABLE
                    } else {
                        REJECTED
                    };
                    self.mark(download, uid, why).await?;
                    continue;
                }
                match connection.body(uid, size).await {
                    // A message is never empty: some servers answer that for one they lost.
                    Ok(Some(raw)) if raw.is_empty() => {
                        self.mark(download, uid, UNREADABLE).await?;
                    }
                    Ok(Some(raw)) if raw.len() <= MAX_BODY as usize => {
                        bytes += raw.len();
                        download.batch.push((uid, raw));
                        if download.batch.len() >= BATCH_COUNT || bytes >= BATCH_BYTES {
                            self.commit(download).await?;
                            bytes = 0;
                        }
                    }
                    Ok(Some(_)) => {
                        self.mark(download, uid, REJECTED).await?;
                    }
                    Ok(None) | Err(imap::Error::Refused(_)) => {
                        self.mark(download, uid, UNREADABLE).await?;
                    }
                    Err(err) => {
                        // Marked even when the network may be to blame: a message that breaks
                        // the connection must not stay first in line, ahead of all older mail.
                        let rejected = connection.rejected_reply();
                        let why = if rejected { REJECTED } else { UNREADABLE };
                        *download.rejected = self.mark(download, uid, why).await? && rejected;
                        return Err(err.into());
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the message was there to be marked.
    async fn mark(
        &self,
        download: &Download<'_>,
        uid: u32,
        why: &'static str,
    ) -> Result<bool, Failure> {
        let (folder, uidvalidity) = (download.folder, download.uidvalidity);
        Ok(self
            .store(move |store| store.mark_error(folder, uidvalidity, uid, why))
            .await?)
    }

    /// Parses and stores the batch.
    async fn commit(&self, download: &mut Download<'_>) -> Result<(), Failure> {
        if download.batch.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut download.batch);
        // Parsed before the store is locked.
        let bodies: Vec<Body> = tokio::task::spawn_blocking(move || {
            let parse = |(uid, raw): (u32, Vec<u8>)| Body {
                uid,
                header: mime::header(&raw),
                raw,
            };
            batch.into_iter().map(parse).collect()
        })
        .await
        .map_err(anyhow::Error::from)?;
        let (folder, uidvalidity) = (download.folder, download.uidvalidity);
        download.report.downloaded += self
            .store(move |store| store.attach(folder, uidvalidity, &bodies))
            .await?;
        Ok(())
    }
}

/// [`Connection::sizes`], without what the server refuses to tell.
async fn sizes_one_by_one(
    connection: &mut Connection,
    uids: &[u32],
) -> Result<BTreeMap<u32, u32>, imap::Error> {
    let mut sizes = BTreeMap::new();
    for &uid in uids {
        match connection.sizes(&[uid]).await {
            Ok(one) => sizes.extend(one),
            Err(imap::Error::Refused(_)) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(sizes)
}

/// What changed since `since`, for a folder that has `exists` messages and of which `known` are
/// stored. `None` if that cannot be told reliably, so that everything has to be listed.
async fn changes(
    connection: &mut Connection,
    since: NonZeroU64,
    known: &BTreeSet<u32>,
    exists: usize,
) -> Result<Option<Delta>, Failure> {
    let qresync = connection.capabilities.qresync;
    let changes = connection.flags(Some(since), qresync).await?;
    if changes.unflagged {
        return Ok(None);
    }
    let mut after = known.clone();
    after.extend(changes.messages.iter().map(|(uid, _)| *uid));
    let removed = if qresync {
        for range in &changes.vanished {
            let gone: Vec<u32> = after.range(range.clone()).copied().collect();
            for uid in gone {
                after.remove(&uid);
            }
        }
        // `1:*` does not reach above the highest UID, and a server can forget what it expunged.
        if after.len() != exists {
            return Ok(None);
        }
        changes.vanished
    } else {
        let listed: BTreeSet<u32> = connection.uids().await?.into_iter().collect();
        if listed.len() < exists || !listed.is_subset(&after) {
            return Ok(None);
        }
        known.difference(&listed).map(|&uid| uid..=uid).collect()
    };
    Ok(Some(Delta {
        upserts: changes.messages,
        removed,
    }))
}

/// Every message of the folder, as a delta against `known`.
async fn everything(
    connection: &mut Connection,
    known: &BTreeSet<u32>,
    exists: usize,
) -> Result<Delta, Failure> {
    let all = connection.flags(None, false).await?.messages;
    // What a list leaves out counts as removed, so a short one cannot be used at all.
    if all.len() < exists {
        return Err(Failure::Folder(format!(
            "the server listed {} of {exists} messages",
            all.len()
        )));
    }
    let listed: BTreeSet<u32> = all.iter().map(|(uid, _)| *uid).collect();
    Ok(Delta {
        removed: known.difference(&listed).map(|&uid| uid..=uid).collect(),
        upserts: all,
    })
}

//! Account tasks: runs syncs and answers the daemon's actions.
//!
//! One task per account owns its [`Syncer`], and so its connection, and runs one pass at a time.
//! After a full pass it waits on `INBOX`, syncs that alone when the server reports a change, and
//! after a while does a full pass again. After a failure it pauses, longer each time. Reading mail
//! needs neither: it comes from the store.
//!
//! After a refused login, or a keychain that gave no password, the account is parked: only a
//! request or `account add` tries again, also after a restart. Repeated wrong passwords get
//! accounts locked, and each read of the keychain can prompt the user. A keychain that cannot be
//! reached at all was asked nothing: that is a failure like any other.
//!
//! A request ends a wait or a pause. It waits for a full pass that started after it: those that
//! arrive during one share the next. A pass does not depend on anyone waiting for it, and only a
//! pass counts as busy.
//!
//! The futures here can be cut at any await, as a retiring daemon does.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use finchpost_proto::{
    AccountAdd, AccountAdded, AccountStatus, AttachmentInfo, Conversation, ListMail, Listing,
    MAX_LIST, Mail, ReadMail, Secret, ShowThread, Status, Summary, Synced,
};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{Instant, sleep, sleep_until};

use crate::imap::{Connection, TIMEOUT, default_tls};
use crate::mime;
use crate::secrets::{Keychain, Unreachable};
use crate::store::{Account, Login, Message, SharedStore, Store, with_store};
use crate::sync::{Report, Syncer};

const NO_ACCOUNT: &str =
    "no account yet, add one with `finchpost account add <address> --host <host>`";

// A reply has a cap of 64 MiB, and JSON can turn each byte of these into six.
/// Most of a body or header block that `read` gives.
const MAX_SHOWN: usize = 8 << 20;
/// Most attachments that `read` lists.
const MAX_ATTACHMENTS: usize = 500;
/// Most bytes of senders and subjects in one list.
const MAX_ROWS: usize = 8 << 20;

/// Called when a pass begins. What it returns is dropped when the pass is over.
pub type Busy = Arc<dyn Fn() -> Box<dyn Send> + Send + Sync>;

/// How the task of the account times its work.
#[derive(Debug, Clone, Copy)]
pub struct Intervals {
    /// From one full pass to the next, unless a request or a failure brings it forward.
    pub idle: Duration,
    /// The pause after a failure. It doubles with each that follows,
    pub retry: Duration,
    /// up to this.
    pub retry_max: Duration,
    /// The least time between two syncs of `INBOX` that the server asks for.
    pub gap: Duration,
    /// A wait that lasted this long shows that the connection works: the next pause is the first.
    pub settled: Duration,
}

impl Default for Intervals {
    fn default() -> Self {
        Intervals {
            idle: Duration::from_secs(10 * 60),
            retry: Duration::from_secs(5),
            retry_max: Duration::from_secs(5 * 60),
            gap: Duration::from_secs(5),
            settled: Duration::from_secs(60),
        }
    }
}

/// The mail of one data directory.
pub struct Engine {
    /// Applies to a task that starts after it is set.
    pub intervals: Intervals,
    store: SharedStore,
    keychain: Arc<Keychain>,
    busy: Busy,
    /// Also held while the account is changed.
    worker: Mutex<Option<Worker>>,
}

/// Who waits for a full pass.
type Request = oneshot::Sender<Arc<Report>>;

/// The task of the account. It ends once `requests` is dropped and it has answered them all.
struct Worker {
    requests: mpsc::UnboundedSender<Request>,
    task: JoinHandle<()>,
}

impl Engine {
    /// Opens the store in `dir` and the keychain. Blocks.
    pub fn open(dir: &Path, busy: Busy) -> Result<Engine> {
        Ok(Engine::new(Store::open(dir)?, Keychain::from_env()?, busy))
    }

    pub fn new(store: Store, keychain: Keychain, busy: Busy) -> Engine {
        Engine {
            intervals: Intervals::default(),
            store: Arc::new(Mutex::new(store)),
            keychain: Arc::new(keychain),
            busy,
            worker: Mutex::new(None),
        }
    }

    /// The store, for what the daemon keeps there itself.
    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Starts the task of the account, if there is an account and no task yet. Not for a parked
    /// one, which waits for [`sync`](Self::sync).
    pub async fn start(&self) {
        let mut worker = self.worker.lock().await;
        // A store that cannot be read fails `sync` and `status` too, which say so.
        let wanted = with_store(&self.store, |store| {
            Ok(!store.accounts()?.is_empty() && !store.parked()?)
        });
        if let Ok(true) = wanted.await {
            self.running(&mut worker);
        }
    }

    /// Saves the account once its login works. A running sync is stopped first.
    pub async fn account_add(&self, add: AccountAdd) -> Result<AccountAdded> {
        let AccountAdd {
            address,
            host,
            port,
            user,
            security,
            password,
        } = add;
        // It names the keychain entry.
        ensure!(
            address.contains('@') && !address.chars().any(|c| c.is_whitespace() || c.is_control()),
            "{address:?} is not a mail address"
        );
        let login = Login {
            user: user.unwrap_or_else(|| address.clone()),
            address,
            host,
            port,
            security,
        };
        self.known(&login.address).await?;
        let tls = spawn_blocking(default_tls).await??;
        // Dropped at once: the sync makes its own.
        Connection::connect(&login, &password, tls, TIMEOUT)
            .await
            .with_context(|| format!("cannot log in to {}:{}", login.host, login.port))?;

        let mut worker = self.worker.lock().await;
        // Again: another may have been added during the login.
        let old = self.known(&login.address).await?;
        // Not a pass with the old login next to the new account, nor one that fills the store
        // with mail of the old server after its UIDs are forgotten.
        if let Some(Worker { task, .. }) = worker.take() {
            task.abort();
            let _ = task.await;
        }
        let added = AccountAdded {
            address: login.address.clone(),
            updated: old.is_some(),
        };
        let (store, keychain) = (self.store.clone(), self.keychain.clone());
        // One piece of blocking work, so that a retiring daemon gives all of it time to finish.
        spawn_blocking(move || save(&keychain, &store, &login, old.as_ref(), &password)).await??;
        Ok(added)
    }

    /// Waits for a pass that starts now or later. It goes on if this is dropped.
    pub async fn sync(&self) -> Result<Synced> {
        let reply = {
            let mut worker = self.worker.lock().await;
            account(&self.store).await?.context(NO_ACCOUNT)?;
            let (sender, reply) = oneshot::channel();
            // If it has just died, `reply` says so.
            let _ = self.running(&mut worker).requests.send(sender);
            reply
        };
        let report = reply
            .await
            .context("the sync stopped before it finished, run `finchpost sync` again")?;
        let (folders, downloaded) = (report.folders, report.downloaded);
        if !report.errors.is_empty() {
            bail!(
                "sync failed: {} ({folders} folders synced, {downloaded} new messages)",
                report.errors.join("; ")
            );
        }
        Ok(Synced {
            folders,
            downloaded,
        })
    }

    /// Reads the store only. What is wrong with the keychain or the server is what the last sync
    /// recorded: asking the keychain could prompt the user.
    pub async fn status(&self) -> Result<Status> {
        let account = with_store(&self.store, |store| {
            let Some(account) = store.accounts()?.into_iter().next() else {
                return Ok(None);
            };
            let counts = store.counts(account.id)?;
            let Login {
                address,
                host,
                port,
                user,
                security,
            } = account.login;
            Ok(Some(AccountStatus {
                address,
                host,
                port,
                user,
                security,
                messages: counts.messages,
                pending: counts.pending,
                skipped: counts.skipped,
                last_sync: account.last_sync,
                last_error: account.last_error,
            }))
        })
        .await?;
        Ok(Status { account })
    }

    /// A folder's messages, newest first. Like `read` and `thread`, from the store only.
    pub async fn ls(&self, list: ListMail) -> Result<Listing> {
        let ListMail {
            folder,
            unread,
            limit,
        } = list;
        ensure!(
            (1..=MAX_LIST).contains(&limit),
            "the limit must be 1 to {MAX_LIST}"
        );
        // The one name that IMAP compares without case.
        let folder = if folder.eq_ignore_ascii_case("INBOX") {
            "INBOX".into()
        } else {
            folder
        };
        self.with_account(move |store, account| {
            let folders = store.folders(account)?;
            ensure!(
                !folders.is_empty(),
                "no folders yet, run `finchpost sync` first"
            );
            let Some(found) = folders.iter().find(|f| f.name == folder) else {
                let known: Vec<&str> = folders.iter().map(|f| f.name.as_str()).collect();
                bail!(
                    "no folder {folder:?}, the folders are: {}",
                    known.join(", ")
                );
            };
            let listed = store.list(found.id, unread, limit)?.into_iter().map(|l| {
                let unread = !l.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
                (l.message, unread)
            });
            let (messages, truncated) = rows(listed.collect());
            Ok(Listing {
                folder,
                messages,
                truncated,
            })
        })
        .await
    }

    /// One message.
    pub async fn read(&self, read: ReadMail) -> Result<Mail> {
        let ReadMail { id, headers, html } = read;
        ensure!(
            !(headers && html),
            "choose the headers or the HTML, not both"
        );
        let (message, raw) = self
            .with_account(move |store, account| {
                let message = store.message(account, &id)?;
                let raw = store.blob(&message.hash)?;
                Ok((message, raw))
            })
            .await?;
        // A large mail takes a while to parse: not with the store locked.
        spawn_blocking(move || content(message, &raw, headers, html)).await?
    }

    /// The conversation of a message, oldest first.
    pub async fn thread(&self, ShowThread { id }: ShowThread) -> Result<Conversation> {
        self.with_account(move |store, account| {
            let asked = store.message(account, &id)?;
            // One more than fits, to know that some were left out.
            let mut found = store.thread(account, asked.thread, &asked.hash, MAX_LIST + 1)?;
            let more = found.len() > MAX_LIST as usize;
            found.truncate(MAX_LIST as usize);
            let (mut messages, cut) = rows(found);
            messages.sort_by(|a, b| (a.date, &a.id).cmp(&(b.date, &b.id)));
            Ok(Conversation {
                messages,
                truncated: more || cut,
            })
        })
        .await
    }

    /// Work on the store of the account: no server and no keychain.
    async fn with_account<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store, i64) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        with_store(&self.store, |store| {
            let account = store.accounts()?.into_iter().next().context(NO_ACCOUNT)?;
            work(store, account.id)
        })
        .await
    }

    /// The account with this address as it is set up, if it is. Fails if another one is.
    async fn known(&self, address: &str) -> Result<Option<Login>> {
        // ponytail: one account until M5.
        let Some(account) = account(&self.store).await? else {
            return Ok(None);
        };
        let known = &account.login.address;
        ensure!(
            known == address,
            "only one account for now, and {known} is set up"
        );
        Ok(Some(account.login))
    }

    /// The task of the account, spawned if there is none.
    fn running<'a>(&self, worker: &'a mut Option<Worker>) -> &'a Worker {
        // One that panicked is replaced.
        worker.take_if(|worker| worker.requests.is_closed());
        worker.get_or_insert_with(|| {
            let (requests, received) = mpsc::unbounded_channel();
            let (store, keychain) = (self.store.clone(), self.keychain.clone());
            let (busy, intervals) = (self.busy.clone(), self.intervals);
            let task = tokio::spawn(work(store, keychain, busy, intervals, received));
            Worker { requests, task }
        })
    }
}

/// The rows of one reply, in the order given as far as they fit, and whether any were left out.
fn rows(found: Vec<(Message, bool)>) -> (Vec<Summary>, bool) {
    let all = found.len();
    let mut room = MAX_ROWS;
    let rows: Vec<_> = found
        .into_iter()
        .map_while(|(message, unread)| {
            room = room.checked_sub(message.from.len() + message.subject.len())?;
            Some(Summary {
                id: message.hash,
                date: message.date,
                from: message.from,
                subject: message.subject,
                unread,
            })
        })
        .collect();
    let cut = rows.len() < all;
    (rows, cut)
}

/// What `read` answers. Blocks.
fn content(message: Message, raw: &[u8], headers: bool, html: bool) -> Result<Mail> {
    let parsed = mime::parse(raw);
    let cut_before = headers && parsed.headers_cut;
    let mut shown = if headers {
        parsed.headers
    } else if html {
        parsed
            .html
            .with_context(|| format!("{} has no HTML, leave out --html", message.short_id()))?
    } else {
        parsed.text
    };
    let truncated = shown.len() > MAX_SHOWN || cut_before;
    shown.truncate(shown.floor_char_boundary(MAX_SHOWN));
    let attachments_left_out = parsed.attachments.len().saturating_sub(MAX_ATTACHMENTS);
    let attachments = parsed
        .attachments
        .into_iter()
        .take(MAX_ATTACHMENTS)
        .map(|a| AttachmentInfo {
            name: a.name,
            content_type: a.content_type,
            size: a.size,
        })
        .collect();
    let (text, html, headers) = match (headers, html) {
        (true, _) => (None, None, Some(shown)),
        (_, true) => (None, Some(shown), None),
        _ => (Some(shown), None, None),
    };
    Ok(Mail {
        id: message.hash,
        date: message.date,
        from: message.from,
        to: message.to,
        cc: message.cc,
        subject: message.subject,
        attachments,
        attachments_left_out,
        text,
        html,
        headers,
        truncated,
    })
}

/// Names the keychain entry. It says where the password was checked, so that an `account add`
/// that failed or was cut never gets it sent to another server or user.
fn entry_name(login: &Login) -> String {
    // The user is last: it may hold anything.
    format!(
        "{} {}:{} {}",
        login.address, login.host, login.port, login.user
    )
}

/// The password first, then the row that leads to it. If the row cannot be written, the keychain
/// is put back as it was. A process that ends in between leaves at most an unused entry, or a new
/// password for the same server and user. Blocks.
fn save(
    keychain: &Keychain,
    store: &SharedStore,
    login: &Login,
    old: Option<&Login>,
    password: &Secret,
) -> Result<()> {
    let name = entry_name(login);
    let before = keychain.get(&name)?;
    keychain.set(&name, password)?;
    // Not locked before: the keychain may wait for the user.
    let saved = store.blocking_lock().save_account(login);
    if let Err(err) = saved {
        // The save is what to report, not a failure to undo.
        let _ = match &before {
            Some(before) => keychain.set(&name, before),
            None => keychain.delete(&name),
        };
        return Err(err);
    }
    // Windows ignores case in these names, so one that differs only in that is the entry just
    // written.
    let lower = name.to_lowercase();
    if let Some(old) = old
        .map(entry_name)
        .filter(|old| old.to_lowercase() != lower)
    {
        // No reason to report a saved account as failed.
        let _ = keychain.delete(&old);
    }
    Ok(())
}

async fn account(store: &SharedStore) -> Result<Option<Account>> {
    with_store(store, |store| Ok(store.accounts()?.into_iter().next())).await
}

async fn work(
    store: SharedStore,
    keychain: Arc<Keychain>,
    busy: Busy,
    intervals: Intervals,
    mut requests: mpsc::UnboundedReceiver<Request>,
) {
    // Made anew until that works, and then kept with its connection.
    let mut syncer = None;
    // Those who wait for the next full pass.
    let mut waiting = Vec::new();
    let mut retry = intervals.retry;
    loop {
        waiting.extend(std::iter::from_fn(|| requests.try_recv().ok()));
        let no_password;
        {
            let _busy = busy();
            let report;
            (report, no_password) = pass(&store, &keychain, &mut syncer).await;
            let report = Arc::new(report);
            for reply in waiting.drain(..) {
                let _ = reply.send(report.clone());
            }
        }

        // Until the next one: on `INBOX` if that is in order, or else a pause.
        if let Some(ready) = syncer.as_mut().filter(|syncer| syncer.inbox_synced()) {
            let started = Instant::now();
            let ended = watch(ready, &busy, &mut requests, intervals).await;
            if started.elapsed() >= intervals.settled {
                retry = intervals.retry;
            }
            match ended {
                Ended::Due => continue,
                Ended::Asked(Some(request)) => {
                    waiting.push(request);
                    continue;
                }
                Ended::Asked(None) => return,
                Ended::Failed => {}
            }
        }
        let parked = no_password || syncer.as_ref().is_some_and(Syncer::login_refused);
        tokio::select! {
            request = requests.recv() => match request {
                Some(request) => waiting.push(request),
                None => return,
            },
            () = sleep(retry), if !parked => {}
        }
        retry = retry.saturating_mul(2).min(intervals.retry_max);
    }
}

/// How a wait on `INBOX` ended.
enum Ended {
    /// It is time for a full pass.
    Due,
    /// Someone asked for one, or, with `None`, nobody can any more.
    Asked(Option<Request>),
    Failed,
}

/// Waits on `INBOX` until the next full pass is due, and syncs it when the server reports a
/// change.
async fn watch(
    syncer: &mut Syncer,
    busy: &Busy,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    intervals: Intervals,
) -> Ended {
    // Counted from the full pass: changes in `INBOX` must not keep the other folders waiting.
    let due = Instant::now() + intervals.idle;
    // When the last sync of `INBOX` for a change ended.
    let mut synced: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if now >= due {
            return Ended::Due;
        }
        let mut asked = None;
        let stop = async { asked = Some(requests.recv().await) };
        let changed = syncer.idle(due - now, stop).await;
        if let Some(request) = asked {
            return Ended::Asked(request);
        }
        match changed {
            Ok(true) => {}
            Ok(false) => return Ended::Due,
            Err(_) => return Ended::Failed,
        }
        // A server that reports changes all the time gets no more than one sync per `gap`.
        if let Some(synced) = synced {
            tokio::select! {
                request = requests.recv() => return Ended::Asked(request),
                () = sleep_until(synced + intervals.gap) => {}
            }
        }
        let _busy = busy();
        syncer.sync_inbox().await;
        synced = Some(Instant::now());
        if !syncer.inbox_synced() {
            return Ended::Failed;
        }
    }
}

/// A full pass, and whether there was none for a reason that parks the account: the keychain
/// gave no password.
async fn pass(
    store: &SharedStore,
    keychain: &Arc<Keychain>,
    syncer: &mut Option<Syncer>,
) -> (Report, bool) {
    let failed = |err: anyhow::Error| Report {
        errors: vec![format!("{err:#}")],
        ..Report::default()
    };
    let ready = match syncer {
        Some(ready) => ready,
        None => match new_syncer(store, keychain).await {
            Ok(Ok(new)) => syncer.insert(new),
            Ok(Err(err)) => return (failed(err), true),
            Err(err) => return (failed(err), false),
        },
    };
    (ready.sync().await, false)
}

/// With the password from the keychain. Why the keychain gave none is recorded for `status`. It
/// is the inner error if that parks the account, and the outer one if the keychain could not be
/// reached, which is tried again like a network failure.
async fn new_syncer(store: &SharedStore, keychain: &Arc<Keychain>) -> Result<Result<Syncer>> {
    let Account { id, login, .. } = account(store).await?.context(NO_ACCOUNT)?;
    let (name, keychain) = (entry_name(&login), keychain.clone());
    let (password, tls) = spawn_blocking(move || {
        // First: without TLS there is no need to ask the keychain.
        let tls = default_tls()?;
        let password = keychain.get(&name).and_then(|found| {
            found.context("no password in the keychain, run `finchpost account add` again")
        });
        anyhow::Ok((password, tls))
    })
    .await??;
    match password {
        Ok(password) => Ok(Ok(Syncer::new(store.clone(), id, login, password, tls))),
        Err(err) => {
            let parked = !err.is::<Unreachable>();
            let error = format!("{err:#}");
            let recorded =
                with_store(store, move |store| store.set_sync_error(id, &error, parked)).await;
            if !parked {
                return Err(recorded.err().unwrap_or(err));
            }
            // Not `?`: a failure to record must not have the keychain asked again by itself.
            Ok(Err(recorded.err().unwrap_or(err)))
        }
    }
}

// Never `Keychain::Os`: tests must not touch the real keychain. Only debug builds have another.
#[cfg(all(test, debug_assertions))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{sleep, timeout};

    use finchpost_proto::rpc::{self, Response};

    use super::*;
    use crate::secrets::Fault;
    use crate::store::{Body, Delta};

    const DEADLINE: Duration = Duration::from_secs(20);

    struct World {
        engine: Arc<Engine>,
        /// Guards out.
        busy: Arc<AtomicUsize>,
        server: TcpListener,
        // Last: Windows cannot remove open files.
        _tmp: TempDir,
    }

    struct Guard(Arc<AtomicUsize>);

    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl World {
        async fn new() -> World {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::open(&tmp.path().join("data")).unwrap();
            let busy = Arc::new(AtomicUsize::new(0));
            let count = busy.clone();
            let hook: Busy = Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Box::new(Guard(count.clone()))
            });
            World {
                engine: Arc::new(Engine::new(
                    store,
                    Keychain::Memory(Default::default()),
                    hook,
                )),
                busy,
                server: TcpListener::bind("127.0.0.1:0").await.unwrap(),
                _tmp: tmp,
            }
        }

        fn login(&self) -> Login {
            Login {
                address: "ann@example.org".into(),
                host: "127.0.0.1".into(),
                port: self.server.local_addr().unwrap().port(),
                user: "ann@example.org".into(),
                security: "plain".into(),
            }
        }

        fn add(&self, address: &str, password: &str) -> AccountAdd {
            AccountAdd {
                address: address.into(),
                host: "127.0.0.1".into(),
                port: self.login().port,
                user: None,
                security: "plain".into(),
                password: Secret::new(password.into()),
            }
        }

        /// The account, without asking any server.
        async fn seed(&self, password: Option<&str>) {
            let login = self.login();
            if let Some(password) = password {
                let password = Secret::new(password.into());
                let name = entry_name(&login);
                self.engine.keychain.set(&name, &password).unwrap();
            }
            with_store(&self.engine.store, move |store| store.save_account(&login))
                .await
                .unwrap();
        }

        /// The password stored for this login.
        fn password(&self, login: &Login) -> Option<String> {
            let found = self.engine.keychain.get(&entry_name(login)).unwrap();
            found.map(|password| password.expose().to_owned())
        }

        async fn accept(&self) -> TcpStream {
            timeout(DEADLINE, self.server.accept())
                .await
                .expect("nothing connected")
                .unwrap()
                .0
        }

        fn sync(&self) -> tokio::task::JoinHandle<Result<Synced>> {
            let engine = self.engine.clone();
            tokio::spawn(async move { engine.sync().await })
        }

        async fn account(&self) -> finchpost_proto::AccountStatus {
            self.engine.status().await.unwrap().account.unwrap()
        }

        async fn idle(&self) {
            let idle = async {
                while self.busy.load(Ordering::SeqCst) > 0 {
                    sleep(Duration::from_millis(5)).await;
                }
            };
            timeout(DEADLINE, idle).await.expect("still busy");
        }
    }

    /// Accepts any login, as far as `account add` needs an IMAP server.
    async fn serve_login(stream: TcpStream) {
        const OK: &str = "IMAP4rev1 AUTH=PLAIN SASL-IR";
        let mut stream = BufReader::new(stream);
        let greeting = format!("* OK [CAPABILITY {OK}] ready\r\n");
        stream.write_all(greeting.as_bytes()).await.unwrap();
        let mut line = String::new();
        while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
            let tag = line.split(' ').next().unwrap();
            let reply = format!("* CAPABILITY {OK}\r\n{tag} OK [CAPABILITY {OK}] done\r\n");
            stream.write_all(reply.as_bytes()).await.unwrap();
            line.clear();
        }
    }

    #[tokio::test]
    async fn without_an_account_sync_says_how_to_add_one() {
        let world = World::new().await;
        assert!(world.engine.status().await.unwrap().account.is_none());
        let error = world.engine.sync().await.unwrap_err().to_string();
        assert!(error.contains("account add"), "{error}");
        assert_eq!(world.busy.load(Ordering::SeqCst), 0);
    }

    /// A row without a password: a keychain write that failed or was lost.
    #[tokio::test]
    async fn a_missing_password_is_recorded_for_status() {
        let world = World::new().await;
        world.seed(None).await;
        assert_eq!(world.account().await.last_error, None);
        let error = world.engine.sync().await.unwrap_err().to_string();
        assert!(error.contains("no password"), "{error}");
        let recorded = world.account().await.last_error.unwrap();
        assert!(recorded.contains("account add"), "{recorded}");
    }

    /// Greets, and answers every login with a refusal.
    async fn serve_refusal(stream: TcpStream) {
        const CAPABILITIES: &str = "IMAP4rev1 AUTH=PLAIN SASL-IR";
        let mut stream = BufReader::new(stream);
        let greeting = format!("* OK [CAPABILITY {CAPABILITIES}] ready\r\n");
        stream.write_all(greeting.as_bytes()).await.unwrap();
        let mut line = String::new();
        while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
            let tag = line.split(' ').next().unwrap();
            let reply = if line.contains("AUTHENTICATE") || line.contains("LOGIN") {
                format!("{tag} NO [AUTHENTICATIONFAILED] wrong password\r\n")
            } else {
                format!("* CAPABILITY {CAPABILITIES}\r\n{tag} OK done\r\n")
            };
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            line.clear();
        }
    }

    impl World {
        /// As after a daemon restart: a new engine on the same store, with this password in the
        /// keychain. The old engine must have no task left at work.
        fn restart(&mut self, password: &str) {
            let keychain = Keychain::Memory(Default::default());
            let password = Secret::new(password.into());
            keychain.set(&entry_name(&self.login()), &password).unwrap();
            self.restart_with(keychain);
        }

        fn restart_with(&mut self, keychain: Keychain) {
            let store = Store::open(&self._tmp.path().join("data")).unwrap();
            let busy = self.busy.clone();
            let hook: Busy = Arc::new(move || {
                busy.fetch_add(1, Ordering::SeqCst);
                Box::new(Guard(busy.clone()))
            });
            self.engine = Arc::new(Engine::new(store, keychain, hook));
        }

        /// Starts the task, and fails if that reaches the server.
        async fn stays_away(&self) {
            let before = self.account().await.last_error;
            assert!(before.is_some(), "status must still say why");
            self.engine.start().await;
            let reached = timeout(Duration::from_millis(300), self.server.accept()).await;
            assert!(reached.is_err(), "a parked account reached the server");
            assert_eq!(self.account().await.last_error, before);
        }
    }

    #[tokio::test]
    async fn a_refused_login_stays_parked_across_a_restart_until_asked() {
        let mut world = World::new().await;
        world.seed(Some("wrong")).await;
        world.engine.start().await;
        serve_refusal(world.accept().await).await;
        world.idle().await;

        world.restart("wrong");
        world.stays_away().await;

        // Asking tries again, and a second refusal parks again.
        let request = world.sync();
        serve_refusal(world.accept().await).await;
        assert!(timeout(DEADLINE, request).await.unwrap().unwrap().is_err());
        world.restart("wrong");
        world.stays_away().await;

        // So does `account add`, once the login works.
        let add = world.add("ann@example.org", "right");
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        added.unwrap();
        world.engine.start().await;
        drop(world.accept().await);
    }

    #[tokio::test]
    async fn a_missing_password_stays_parked_across_a_restart() {
        let mut world = World::new().await;
        world.seed(None).await;
        assert!(world.sync().await.unwrap().is_err());

        // The password is there now, but only a request may have the keychain asked again.
        world.restart("found");
        world.stays_away().await;
        let request = world.sync();
        drop(world.accept().await);
        assert!(timeout(DEADLINE, request).await.unwrap().unwrap().is_err());
    }

    impl World {
        /// Restarts with a keychain that has this fault, and the password behind it.
        fn restart_faulty(&mut self, fault: Fault, password: &str) {
            let then = Keychain::Memory(Default::default());
            let password = Secret::new(password.into());
            then.set(&entry_name(&self.login()), &password).unwrap();
            let fault = std::sync::Mutex::new(Some(fault));
            self.restart_with(Keychain::Faulty(fault, Box::new(then)));
        }

        async fn parked(&self) -> bool {
            with_store(&self.engine.store, |store| store.parked())
                .await
                .unwrap()
        }
    }

    /// As for a daemon that starts at login before the keyring does.
    #[tokio::test]
    async fn an_unreachable_keychain_is_tried_again_by_itself() {
        let mut world = World::new().await;
        world.seed(None).await;
        world.restart_faulty(Fault::Unreachable, "right");
        let intervals = &mut Arc::get_mut(&mut world.engine).unwrap().intervals;
        intervals.retry = Duration::from_millis(20);
        intervals.retry_max = Duration::from_millis(50);
        world.engine.start().await;
        let recorded = async {
            loop {
                if let Some(error) = world.account().await.last_error {
                    return error;
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        let error = timeout(DEADLINE, recorded).await.expect("no error");
        assert!(error.contains("not available"), "{error}");
        assert!(!world.parked().await);

        let Keychain::Faulty(fault, _) = &*world.engine.keychain else {
            unreachable!()
        };
        *fault.lock().unwrap() = None;
        drop(world.accept().await);
    }

    #[tokio::test]
    async fn a_failed_read_of_the_keychain_stays_parked_across_a_restart() {
        let mut world = World::new().await;
        world.seed(None).await;
        world.restart_faulty(Fault::Get, "right");
        assert!(world.sync().await.unwrap().is_err());
        assert!(world.parked().await);

        world.restart("right");
        world.stays_away().await;
    }

    #[tokio::test]
    async fn a_lost_connection_does_not_park() {
        let mut world = World::new().await;
        world.seed(Some("right")).await;
        let request = world.sync();
        drop(world.accept().await);
        assert!(timeout(DEADLINE, request).await.unwrap().unwrap().is_err());
        world.idle().await;

        world.restart("right");
        world.engine.start().await;
        drop(world.accept().await);
    }

    /// `account add` that was cut between the keychain and the store.
    #[tokio::test]
    async fn a_password_without_an_account_is_repaired_by_adding_it_again() {
        let world = World::new().await;
        let password = Secret::new("left over".into());
        let name = entry_name(&world.login());
        world.engine.keychain.set(&name, &password).unwrap();
        assert!(world.engine.status().await.unwrap().account.is_none());
        let error = world.engine.sync().await.unwrap_err().to_string();
        assert!(error.contains("no account"), "{error}");
        let add = world.add("ann@example.org", "secret");
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        assert!(!added.unwrap().updated);
        assert_eq!(world.password(&world.login()).as_deref(), Some("secret"));
    }

    #[tokio::test]
    async fn a_request_waits_for_a_pass_that_started_after_it() {
        let world = World::new().await;
        world.seed(Some("secret")).await;
        let first = world.sync();
        let connection = world.accept().await;
        assert_eq!(world.busy.load(Ordering::SeqCst), 1);
        let second = world.sync();
        // Long enough to be queued behind the running pass.
        sleep(Duration::from_millis(200)).await;
        drop(connection);
        let error = timeout(DEADLINE, first).await.unwrap().unwrap();
        assert!(error.is_err());
        assert!(!second.is_finished());
        drop(world.accept().await);
        assert!(timeout(DEADLINE, second).await.unwrap().unwrap().is_err());
        world.idle().await;
        assert!(world.account().await.last_error.is_some());
    }

    #[tokio::test]
    async fn a_pass_goes_on_when_the_client_leaves() {
        let world = World::new().await;
        world.seed(Some("secret")).await;
        let request = world.sync();
        let connection = world.accept().await;
        request.abort();
        let _ = request.await;
        assert_eq!(world.busy.load(Ordering::SeqCst), 1);
        assert_eq!(world.account().await.last_error, None);
        drop(connection);
        world.idle().await;
        assert!(world.account().await.last_error.is_some());
    }

    /// As after a panic of the task.
    #[tokio::test]
    async fn a_dead_task_answers_those_who_wait_and_is_replaced() {
        let world = World::new().await;
        world.seed(Some("secret")).await;
        let first = world.sync();
        let connection = world.accept().await;
        let second = world.sync();
        sleep(Duration::from_millis(200)).await;
        let worker = world.engine.worker.lock().await;
        worker.as_ref().unwrap().task.abort();
        drop(worker);
        for request in [first, second] {
            let error = timeout(DEADLINE, request).await.unwrap().unwrap();
            let error = error.unwrap_err().to_string();
            assert!(error.contains("stopped"), "{error}");
            assert!(!error.contains("account"), "{error}");
        }
        assert_eq!(world.busy.load(Ordering::SeqCst), 0);
        drop(connection);
        let next = world.sync();
        drop(world.accept().await);
        assert!(timeout(DEADLINE, next).await.unwrap().unwrap().is_err());
    }

    #[tokio::test]
    async fn adding_the_account_again_stops_its_sync_first() {
        let world = World::new().await;
        world.seed(Some("old")).await;
        let request = world.sync();
        let mut syncing = world.accept().await;
        let add = world.add("ann@example.org", "new");
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        assert!(added.unwrap().updated);
        let stopped = timeout(DEADLINE, request).await.unwrap().unwrap();
        let stopped = stopped.unwrap_err().to_string();
        assert!(stopped.contains("stopped"), "{stopped}");
        let read = timeout(DEADLINE, syncing.read(&mut [0; 1])).await.unwrap();
        assert!(matches!(read, Ok(0) | Err(_)));
        assert_eq!(world.busy.load(Ordering::SeqCst), 0);
        assert_eq!(world.password(&world.login()).as_deref(), Some("new"));
        // The next sync is a new task with the new password.
        let next = world.sync();
        drop(world.accept().await);
        assert!(timeout(DEADLINE, next).await.unwrap().unwrap().is_err());
    }

    #[tokio::test]
    async fn a_new_account_is_saved_once_the_login_works() {
        let world = World::new().await;
        let add = world.add("ann@example.org", "secret");
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        assert!(!added.unwrap().updated);
        let account = world.account().await;
        // The user defaults to the address.
        assert_eq!(account.user, "ann@example.org");
        assert_eq!((account.messages, account.last_sync), (0, None));
        assert_eq!(world.password(&world.login()).as_deref(), Some("secret"));
    }

    #[tokio::test]
    async fn a_failed_login_changes_nothing() {
        let world = World::new().await;
        let add = world.add("ann@example.org", "wrong");
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            drop(world.accept().await);
        });
        let error = format!("{:#}", added.unwrap_err());
        assert!(error.contains("cannot log in"), "{error}");
        assert!(!error.contains("wrong"), "{error}");
        assert!(world.engine.status().await.unwrap().account.is_none());
        assert_eq!(world.password(&world.login()), None);

        world.seed(Some("old")).await;
        let mut add = world.add("ann@example.org", "wrong");
        add.user = Some("other".into());
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            drop(world.accept().await);
        });
        assert!(added.is_err());
        assert_eq!(world.account().await.user, "ann@example.org");
        assert_eq!(world.password(&world.login()).as_deref(), Some("old"));
    }

    /// Nothing can write the account row any more.
    fn break_the_account_table(world: &World) {
        let path = world._tmp.path().join("data/finchpost.db");
        let db = rusqlite::Connection::open(path).unwrap();
        for event in ["INSERT", "UPDATE"] {
            let sql = format!(
                "CREATE TRIGGER no_{event} BEFORE {event} ON accounts
                 BEGIN SELECT RAISE(ABORT, 'no room'); END"
            );
            db.execute_batch(&sql).unwrap();
        }
    }

    /// The same applies to one that is cut between the keychain and the store: the old row must
    /// never find a password that was checked for another server or user.
    #[tokio::test]
    async fn an_account_that_cannot_be_saved_keeps_its_password_and_settings() {
        let world = World::new().await;
        world.seed(Some("old")).await;
        break_the_account_table(&world);
        for user in ["ann@example.org", "other"] {
            let mut add = world.add("ann@example.org", "new");
            add.user = Some(user.into());
            let (added, ()) = tokio::join!(world.engine.account_add(add), async {
                serve_login(world.accept().await).await;
            });
            let error = format!("{:#}", added.unwrap_err());
            assert!(error.contains("no room"), "{error}");
            assert_eq!(world.account().await.user, "ann@example.org");
            assert_eq!(world.password(&world.login()).as_deref(), Some("old"));
        }
        let moved = Login {
            user: "other".into(),
            ..world.login()
        };
        assert_eq!(world.password(&moved), None);
    }

    #[tokio::test]
    async fn moving_the_account_leaves_no_password_for_the_old_server() {
        let world = World::new().await;
        world.seed(Some("old")).await;
        let mut add = world.add("ann@example.org", "new");
        add.user = Some("other".into());
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        assert!(added.unwrap().updated);
        let moved = Login {
            user: "other".into(),
            ..world.login()
        };
        assert_eq!(world.password(&moved).as_deref(), Some("new"));
        assert_eq!(world.password(&world.login()), None);
    }

    /// Windows ignores case in the name of an entry: removing the old one would remove the new.
    #[tokio::test]
    async fn a_name_that_differs_only_in_case_is_not_removed() {
        let world = World::new().await;
        world.seed(Some("old")).await;
        let mut add = world.add("ann@example.org", "new");
        add.user = Some("ANN@example.org".into());
        let (added, ()) = tokio::join!(world.engine.account_add(add), async {
            serve_login(world.accept().await).await;
        });
        added.unwrap();
        let renamed = Login {
            user: "ANN@example.org".into(),
            ..world.login()
        };
        assert_eq!(world.password(&renamed).as_deref(), Some("new"));
        assert!(world.password(&world.login()).is_some());
    }

    #[tokio::test]
    async fn a_second_account_is_refused_without_a_login() {
        let world = World::new().await;
        world.seed(Some("secret")).await;
        let add = world.add("bob@example.org", "other");
        let added = timeout(DEADLINE, world.engine.account_add(add)).await;
        let error = added.unwrap().unwrap_err().to_string();
        assert!(error.contains("ann@example.org"), "{error}");
        let bob = Login {
            address: "bob@example.org".into(),
            user: "bob@example.org".into(),
            ..world.login()
        };
        assert_eq!(world.password(&bob), None);
    }

    /// Puts these messages into INBOX, unread, as a sync would.
    async fn place(world: &World, mails: Vec<Vec<u8>>) {
        world.seed(None).await;
        with_store(&world.engine.store, move |store| {
            let account = store.accounts()?[0].id;
            let inbox = store.add_folder(account, "INBOX")?;
            let delta = Delta {
                upserts: (1..=mails.len() as u32).map(|uid| (uid, vec![])).collect(),
                ..Delta::default()
            };
            store.apply_delta(inbox, 1, None, &delta)?;
            let bodies: Vec<_> = (1..)
                .zip(mails)
                .map(|(uid, raw)| Body {
                    uid,
                    header: mime::header(&raw),
                    raw,
                })
                .collect();
            store.attach(inbox, 1, &bodies)?;
            Ok(())
        })
        .await
        .unwrap();
    }

    fn ls(folder: &str, limit: u32) -> ListMail {
        ListMail {
            folder: folder.into(),
            unread: false,
            limit,
        }
    }

    fn read(id: &str) -> ReadMail {
        ReadMail {
            id: id.into(),
            headers: false,
            html: false,
        }
    }

    fn why<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("it worked"))
    }

    fn reply_size(output: impl serde::Serialize) -> usize {
        let reply = Response::result(serde_json::Value::Null, output);
        serde_json::to_vec(&reply).unwrap().len()
    }

    #[tokio::test]
    async fn reading_says_what_is_missing() {
        let world = World::new().await;
        let show = ShowThread { id: "abcd".into() };
        for error in [
            why(world.engine.ls(ls("INBOX", 50)).await),
            why(world.engine.read(read("abcd")).await),
            why(world.engine.thread(show).await),
        ] {
            assert!(error.contains("account add"), "{error}");
        }
        world.seed(None).await;
        let error = why(world.engine.ls(ls("INBOX", 50)).await);
        assert!(error.contains("finchpost sync"), "{error}");
        place(&world, vec![b"Subject: one\r\n\r\n.".to_vec()]).await;
        let error = why(world.engine.ls(ls("inbox ", 50)).await);
        assert!(error.contains("the folders are: INBOX"), "{error}");
        // A client can send any number, whatever the CLI allows.
        for limit in [0, MAX_LIST + 1] {
            let error = why(world.engine.ls(ls("INBOX", limit)).await);
            assert!(error.contains("limit"), "{error}");
        }
        let both = ReadMail {
            headers: true,
            html: true,
            ..read("abcd")
        };
        assert!(why(world.engine.read(both).await).contains("not both"));
        assert_eq!(
            world.engine.ls(ls("InBox", 1)).await.unwrap().folder,
            "INBOX"
        );
    }

    #[tokio::test]
    async fn a_huge_message_is_cut_to_fit_a_reply() {
        let world = World::new().await;
        let mut raw = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\n".to_vec();
        // Each of these is six bytes of JSON.
        raw.extend(std::iter::repeat_n(1, MAX_SHOWN + 10));
        let name = "\u{1}".repeat(2000);
        for _ in 0..MAX_ATTACHMENTS + 100 {
            let part = format!(
                "\r\n--x\r\nContent-Type: a/b\r\n\
                 Content-Disposition: attachment; filename=\"{name}\"\r\n\r\nz"
            );
            raw.extend(part.into_bytes());
        }
        raw.extend(b"\r\n--x--\r\n");
        place(&world, vec![raw]).await;
        let id = world
            .engine
            .ls(ls("INBOX", 50))
            .await
            .unwrap()
            .messages
            .remove(0)
            .id;
        let mail = world.engine.read(read(&id)).await.unwrap();
        assert!(mail.truncated);
        assert_eq!(mail.text.as_ref().unwrap().len(), MAX_SHOWN);
        assert_eq!(mail.attachments.len(), MAX_ATTACHMENTS);
        assert_eq!(mail.attachments_left_out, 100);
        assert!(reply_size(mail) < rpc::MAX_REPLY);
    }

    /// The parser cuts a header block long before `MAX_SHOWN`.
    #[tokio::test]
    async fn a_header_block_that_was_cut_says_so() {
        let world = World::new().await;
        let pad = format!("X-Pad: {}\r\n", "x".repeat(990));
        let raw = format!("{}\r\nshort", pad.repeat(1100));
        place(&world, vec![raw.into_bytes()]).await;
        let id = world
            .engine
            .ls(ls("INBOX", 50))
            .await
            .unwrap()
            .messages
            .remove(0)
            .id;
        let headers = ReadMail {
            headers: true,
            ..read(&id)
        };
        assert!(world.engine.read(headers).await.unwrap().truncated);
        assert!(!world.engine.read(read(&id)).await.unwrap().truncated);
    }

    #[test]
    fn long_rows_are_left_out_of_a_reply() {
        let message = |n: u32| Message {
            hash: format!("{n:064x}"),
            subject: "\u{1}".repeat(16 * 1024),
            from: "\u{1}".repeat(16 * 1024),
            to: String::new(),
            cc: String::new(),
            date: Some(i64::MIN),
            thread: None,
        };
        let found = (0..MAX_LIST).map(|n| (message(n), true)).collect();
        let (messages, truncated) = rows(found);
        assert!(truncated);
        assert!(!messages.is_empty());
        let listing = Listing {
            folder: "INBOX".into(),
            messages,
            truncated,
        };
        assert!(reply_size(listing) < rpc::MAX_REPLY);
    }

    /// `ls` no longer shows it, and `read` still does.
    #[tokio::test]
    async fn a_thread_has_the_message_asked_for_even_when_the_server_removed_it() {
        let world = World::new().await;
        let one = b"Message-ID: <a@example.org>\r\nSubject: one\r\n\r\n.".to_vec();
        let two = b"In-Reply-To: <a@example.org>\r\nSubject: two\r\n\r\n.".to_vec();
        place(&world, vec![one, two]).await;
        let listed = world.engine.ls(ls("INBOX", 50)).await.unwrap().messages;
        let one = listed
            .iter()
            .find(|m| m.subject == "one")
            .unwrap()
            .id
            .clone();
        with_store(&world.engine.store, |store| {
            let account = store.accounts()?[0].id;
            let inbox = store.folder(account, "INBOX")?.unwrap().id;
            let delta = Delta {
                removed: std::iter::once(1..=1).collect(),
                ..Delta::default()
            };
            store.apply_delta(inbox, 1, None, &delta)
        })
        .await
        .unwrap();
        let show = ShowThread { id: one.clone() };
        let thread = world.engine.thread(show).await.unwrap();
        assert_eq!(thread.messages.len(), 2);
        assert!(!thread.truncated);
        let gone = thread.messages.iter().find(|m| m.id == one).unwrap();
        assert!(!gone.unread);
        assert_eq!(world.engine.read(read(&one)).await.unwrap().subject, "one");
    }

    #[tokio::test]
    async fn what_is_not_an_address_is_refused() {
        let world = World::new().await;
        for address in ["", "ann", "ann @example.org", "ann@example.org\n"] {
            let add = world.add(address, "secret");
            let added = timeout(DEADLINE, world.engine.account_add(add)).await;
            let error = added.unwrap().unwrap_err().to_string();
            assert!(error.contains("address"), "{address:?}: {error}");
        }
    }
}

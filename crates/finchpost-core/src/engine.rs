//! Account tasks: runs syncs and answers the daemon's actions.
//!
//! One task per account owns its [`Syncer`], and so its connection, and runs one pass at a time.
//! A request waits for a pass that started after it: those that arrive during one share the next.
//! A pass does not depend on anyone waiting for it.
//!
//! The futures here can be cut at any await, as a retiring daemon does.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use finchpost_proto::{AccountAdd, AccountAdded, AccountStatus, Secret, Status, Synced};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::{JoinHandle, spawn_blocking};

use crate::imap::{Connection, TIMEOUT, default_tls};
use crate::secrets::Keychain;
use crate::store::{Account, Login, SharedStore, Store, with_store};
use crate::sync::{Report, Syncer};

const NO_ACCOUNT: &str =
    "no account yet, add one with `finchpost account add <address> --host <host>`";

/// Called when a pass begins. What it returns is dropped when the pass is over.
pub type Busy = Arc<dyn Fn() -> Box<dyn Send> + Send + Sync>;

/// The mail of one data directory.
pub struct Engine {
    store: SharedStore,
    keychain: Arc<Keychain>,
    busy: Busy,
    /// Also held while the account is changed.
    worker: Mutex<Option<Worker>>,
}

/// The task of the account. It ends once `requests` is dropped and it has answered them all.
struct Worker {
    requests: mpsc::UnboundedSender<oneshot::Sender<Arc<Report>>>,
    task: JoinHandle<()>,
}

impl Engine {
    /// Opens the store in `dir` and the keychain. Blocks.
    pub fn open(dir: &Path, busy: Busy) -> Result<Engine> {
        Ok(Engine::new(Store::open(dir)?, Keychain::from_env()?, busy))
    }

    pub fn new(store: Store, keychain: Keychain, busy: Busy) -> Engine {
        Engine {
            store: Arc::new(Mutex::new(store)),
            keychain: Arc::new(keychain),
            busy,
            worker: Mutex::new(None),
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
            // One that panicked is replaced.
            worker.take_if(|worker| worker.requests.is_closed());
            let worker = worker.get_or_insert_with(|| self.spawn_worker());
            let (sender, reply) = oneshot::channel();
            // If it has just died, `reply` says so.
            let _ = worker.requests.send(sender);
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

    fn spawn_worker(&self) -> Worker {
        let (requests, received) = mpsc::unbounded_channel();
        let (store, keychain) = (self.store.clone(), self.keychain.clone());
        let task = tokio::spawn(work(store, keychain, self.busy.clone(), received));
        Worker { requests, task }
    }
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
    mut requests: mpsc::UnboundedReceiver<oneshot::Sender<Arc<Report>>>,
) {
    // Made anew until that works, and then kept with its connection.
    let mut syncer = None;
    while let Some(first) = requests.recv().await {
        let mut waiting = vec![first];
        waiting.extend(std::iter::from_fn(|| requests.try_recv().ok()));
        let _busy = busy();
        let report = Arc::new(pass(&store, &keychain, &mut syncer).await);
        for reply in waiting {
            let _ = reply.send(report.clone());
        }
    }
}

async fn pass(
    store: &SharedStore,
    keychain: &Arc<Keychain>,
    syncer: &mut Option<Syncer>,
) -> Report {
    let ready = match syncer {
        Some(ready) => ready,
        None => match new_syncer(store, keychain).await {
            Ok(new) => syncer.insert(new),
            Err(err) => {
                return Report {
                    errors: vec![format!("{err:#}")],
                    ..Report::default()
                };
            }
        },
    };
    ready.sync().await
}

/// With the password from the keychain. Why there is none is recorded for `status`.
async fn new_syncer(store: &SharedStore, keychain: &Arc<Keychain>) -> Result<Syncer> {
    let Account { id, login, .. } = account(store).await?.context(NO_ACCOUNT)?;
    let (name, keychain) = (entry_name(&login), keychain.clone());
    let secrets = spawn_blocking(move || {
        let password = keychain
            .get(&name)?
            .context("no password in the keychain, run `finchpost account add` again")?;
        anyhow::Ok((password, default_tls()?))
    })
    .await?;
    match secrets {
        Ok((password, tls)) => Ok(Syncer::new(store.clone(), id, login, password, tls)),
        Err(err) => {
            let error = format!("{err:#}");
            with_store(store, move |store| store.set_sync_error(id, &error)).await?;
            Err(err)
        }
    }
}

// Never `Keychain::Os`: tests must not touch the real keychain. Only debug builds have another.
#[cfg(all(test, debug_assertions))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{sleep, timeout};

    use super::*;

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

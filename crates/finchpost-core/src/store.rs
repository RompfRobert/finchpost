//! SQLite database and compressed message blobs.
//!
//! A message is an account plus the hash of its raw bytes; where it sits is a placement (folder,
//! UIDVALIDITY, UID). A folder has a current generation, which is what gets listed, and after a
//! UIDVALIDITY change a pending one, until [`Store::switch_generation`] replaces the current one.
//!
//! Everything here blocks: async callers go through [`with_store`]. No credentials are ever stored
//! here.

use std::fs;
use std::io::Write;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use finchpost_proto::transport::prepare_data_dir;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use sha2::{Digest, Sha256};

use crate::thread;

/// How to log in. The password is in the keychain, not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    pub address: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// `tls`, `starttls` or `plain`.
    pub security: String,
}

#[derive(Debug)]
pub struct Account {
    pub id: i64,
    pub login: Login,
    /// Unix seconds of the last sync that succeeded.
    pub last_sync: Option<i64>,
    /// Why the latest sync failed, if it did.
    pub last_error: Option<String>,
}

/// How much mail an account has.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Messages that a folder lists, each counted once.
    pub messages: u32,
    /// Placements still to download, in the newest generation of their folder.
    pub pending: u32,
    /// Placements given up on, see [`Store::mark_error`], in the same.
    pub skipped: u32,
}

#[derive(Debug)]
pub struct Folder {
    pub id: i64,
    pub name: String,
    /// `None` before the first sync. `Some(0)` after the login moved to another server or user:
    /// the server never reports 0, so the next sync starts a new generation.
    pub uidvalidity: Option<u32>,
    pub modseq: Option<u64>,
    pub pending_uidvalidity: Option<u32>,
    pub pending_modseq: Option<u64>,
}

/// What changed in a folder on the server.
#[derive(Debug, Default)]
pub struct Delta {
    /// `(uid, flags)` of new messages and of messages whose flags changed.
    pub upserts: Vec<(u32, Vec<String>)>,
    /// Removed UIDs. Unknown ones are ignored. A reversed range is empty, as in Rust.
    pub removed: Vec<RangeInclusive<u32>>,
}

/// The header fields of a message, filled in by whoever parses it.
#[derive(Debug, Default)]
pub struct Header {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    /// Unix seconds.
    pub date: Option<i64>,
    /// Every id in `Message-ID`, `In-Reply-To` and `References`.
    pub message_ids: Vec<String>,
}

/// A downloaded message, for the placement with this UID.
#[derive(Debug)]
pub struct Body {
    pub uid: u32,
    pub raw: Vec<u8>,
    pub header: Header,
}

#[derive(Debug)]
pub struct Message {
    /// SHA-256 of the raw bytes, in hex.
    pub hash: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: Option<i64>,
    pub thread: Option<i64>,
}

impl Message {
    /// The id that output shows.
    pub fn short_id(&self) -> &str {
        &self.hash[..8]
    }
}

/// A message where it sits in a folder.
#[derive(Debug)]
pub struct Listed {
    pub message: Message,
    pub uid: u32,
    pub flags: Vec<String>,
}

/// The key in `settings` that is there while the account is parked.
const PARKED: &str = "parked";

fn set_parked(db: &Connection, parked: bool) -> Result<()> {
    let sql = if parked {
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '')"
    } else {
        "DELETE FROM settings WHERE key = ?1"
    };
    db.execute(sql, [PARKED])?;
    Ok(())
}

/// Of a placement `p`.
const UNSEEN: &str = "instr(lower(' ' || p.flags || ' '), ' \\seen ') = 0";

/// One step per schema version, which is `PRAGMA user_version`. Only ever add to the end.
pub(crate) const MIGRATIONS: &[&str] = &["
CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    address TEXT NOT NULL UNIQUE,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    user TEXT NOT NULL,
    security TEXT NOT NULL,
    last_sync INTEGER,
    last_error TEXT
);
CREATE TABLE folders (
    id INTEGER PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts ON DELETE CASCADE,
    name TEXT NOT NULL,
    uidvalidity INTEGER,
    modseq INTEGER,
    pending_uidvalidity INTEGER,
    pending_modseq INTEGER,
    UNIQUE (account, name)
);
CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts ON DELETE CASCADE,
    sha256 TEXT NOT NULL,
    subject TEXT NOT NULL,
    sender TEXT NOT NULL,
    recipients TEXT NOT NULL,
    cc TEXT NOT NULL,
    date INTEGER,
    thread INTEGER,
    UNIQUE (account, sha256)
);
CREATE TABLE placements (
    folder INTEGER NOT NULL REFERENCES folders ON DELETE CASCADE,
    uidvalidity INTEGER NOT NULL,
    uid INTEGER NOT NULL CHECK (uid > 0),
    flags TEXT NOT NULL,
    message INTEGER REFERENCES messages ON DELETE CASCADE,
    error TEXT,
    PRIMARY KEY (folder, uidvalidity, uid)
) WITHOUT ROWID;
CREATE INDEX placements_message ON placements (message);
CREATE TABLE message_ids (
    account INTEGER NOT NULL REFERENCES accounts ON DELETE CASCADE,
    message_id TEXT NOT NULL,
    message INTEGER NOT NULL REFERENCES messages ON DELETE CASCADE,
    PRIMARY KEY (account, message_id, message)
) WITHOUT ROWID;
CREATE INDEX message_ids_message ON message_ids (message);
CREATE INDEX messages_thread ON messages (thread);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
"];

/// The columns [`message_from`] reads.
const MESSAGE: &str = "m.sha256, m.subject, m.sender, m.recipients, m.cc, m.date, m.thread";

/// The one store, as the async code shares it.
pub type SharedStore = Arc<tokio::sync::Mutex<Store>>;

/// Runs `work` on a blocking thread with the store locked. Dropping the future does not stop work
/// that has begun, and the lock is held until it ends, so the next caller sees all of it.
pub async fn with_store<T: Send + 'static>(
    store: &SharedStore,
    work: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut store = Arc::clone(store).lock_owned().await;
    tokio::task::spawn_blocking(move || work(&mut store)).await?
}

pub struct Store {
    db: Connection,
    blobs: PathBuf,
}

impl Store {
    /// Opens `finchpost.db` and `blobs/` in the data directory, creating and migrating them.
    pub fn open(dir: &Path) -> Result<Store> {
        prepare_data_dir(dir)?;
        let blobs = dir.join("blobs");
        prepare_data_dir(&blobs)?;
        let path = dir.join("finchpost.db");
        // SQLite gives the WAL files the mode of the database.
        private_file()
            .open(&path)
            .with_context(|| path.display().to_string())?;
        let mut db = Connection::open(&path)?;
        let version: usize = db
            .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?
            .try_into()?;
        ensure!(
            version <= MIGRATIONS.len(),
            "{} was written by a newer version of Finchpost",
            path.display()
        );
        db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        for (done, sql) in (1u32..).zip(MIGRATIONS).skip(version) {
            let tx = db.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", done)?;
            tx.commit()?;
        }
        Ok(Store { db, blobs })
    }

    /// Adds the account, or updates the one with this address, which also forgets why its last
    /// sync failed. A new host or user keeps the mail but makes every folder start a new
    /// generation.
    pub fn save_account(&mut self, login: &Login) -> Result<i64> {
        let tx = self.db.transaction()?;
        let moved: Option<bool> = tx
            .query_row(
                "SELECT host <> ?2 OR user <> ?3 FROM accounts WHERE address = ?1",
                params![login.address, login.host, login.user],
                |r| r.get(0),
            )
            .optional()?;
        let id = tx.query_row(
            "INSERT INTO accounts (address, host, port, user, security)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (address) DO UPDATE
             SET host = ?2, port = ?3, user = ?4, security = ?5, last_error = NULL
             RETURNING id",
            params![
                login.address,
                login.host,
                login.port,
                login.user,
                login.security
            ],
            |r| r.get(0),
        )?;
        if moved == Some(true) {
            forget_server_state(&tx, id)?;
        }
        set_parked(&tx, false)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut query = self.db.prepare(
            "SELECT id, address, host, port, user, security, last_sync, last_error
             FROM accounts ORDER BY id",
        )?;
        let rows = query.query_map([], |r| {
            Ok(Account {
                id: r.get(0)?,
                login: Login {
                    address: r.get(1)?,
                    host: r.get(2)?,
                    port: r.get(3)?,
                    user: r.get(4)?,
                    security: r.get(5)?,
                },
                last_sync: r.get(6)?,
                last_error: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn counts(&self, account: i64) -> Result<Counts> {
        Ok(self.db.query_row(
            "SELECT count(DISTINCT iif(p.uidvalidity = f.uidvalidity, p.message, NULL)),
                    count(*) FILTER (WHERE p.message IS NULL AND p.error IS NULL
                        AND p.uidvalidity = coalesce(f.pending_uidvalidity, f.uidvalidity)),
                    count(*) FILTER (WHERE p.message IS NULL AND p.error IS NOT NULL
                        AND p.uidvalidity = coalesce(f.pending_uidvalidity, f.uidvalidity))
             FROM folders f JOIN placements p ON p.folder = f.id
             WHERE f.account = ?1",
            [account],
            |r| {
                Ok(Counts {
                    messages: r.get(0)?,
                    pending: r.get(1)?,
                    skipped: r.get(2)?,
                })
            },
        )?)
    }

    pub fn set_synced(&mut self, account: i64, at: i64) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE accounts SET last_sync = ?2, last_error = NULL WHERE id = ?1",
            params![account, at],
        )?;
        set_parked(&tx, false)?;
        tx.commit()?;
        Ok(())
    }

    /// Whether only a request or `account add` may try the server and the keychain again, also
    /// after a restart.
    pub fn parked(&self) -> Result<bool> {
        Ok(self.setting(PARKED)?.is_some())
    }

    /// Records why a sync failed, and with `parked` that it must not be tried again by itself.
    pub fn set_sync_error(&mut self, account: i64, error: &str, parked: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE accounts SET last_error = ?2 WHERE id = ?1",
            params![account, error],
        )?;
        set_parked(&tx, parked)?;
        tx.commit()?;
        Ok(())
    }

    /// The folder's id, adding it if it is new.
    pub fn add_folder(&mut self, account: i64, name: &str) -> Result<i64> {
        self.db.execute(
            "INSERT OR IGNORE INTO folders (account, name) VALUES (?1, ?2)",
            params![account, name],
        )?;
        Ok(self.db.query_row(
            "SELECT id FROM folders WHERE account = ?1 AND name = ?2",
            params![account, name],
            |r| r.get(0),
        )?)
    }

    pub fn folder(&self, account: i64, name: &str) -> Result<Option<Folder>> {
        Ok(self.folders(account)?.into_iter().find(|f| f.name == name))
    }

    pub fn folders(&self, account: i64) -> Result<Vec<Folder>> {
        let mut query = self.db.prepare(
            "SELECT id, name, uidvalidity, modseq, pending_uidvalidity, pending_modseq
             FROM folders WHERE account = ?1 ORDER BY name",
        )?;
        let modseq = |r: &Row, column| -> rusqlite::Result<Option<u64>> {
            // Stored from a u64 that fitted in an i64, so never negative.
            Ok(r.get::<_, Option<i64>>(column)?.map(i64::cast_unsigned))
        };
        let rows = query.query_map([account], |r| {
            Ok(Folder {
                id: r.get(0)?,
                name: r.get(1)?,
                uidvalidity: r.get(2)?,
                modseq: modseq(r, 3)?,
                pending_uidvalidity: r.get(4)?,
                pending_modseq: modseq(r, 5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Removes the folder and its placements. The messages stay.
    pub fn remove_folder(&mut self, folder: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM folders WHERE id = ?1", [folder])?;
        Ok(())
    }

    /// The UIDs known in one generation, ascending.
    pub fn uids(&self, folder: i64, uidvalidity: u32) -> Result<Vec<u32>> {
        let mut query = self.db.prepare(
            "SELECT uid FROM placements WHERE folder = ?1 AND uidvalidity = ?2 ORDER BY uid",
        )?;
        let rows = query.query_map(params![folder, uidvalidity], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Applies a delta and saves its modseq in one transaction. The `uidvalidity` picks the
    /// generation: the current one (which discards a pending one), the pending one, or else a
    /// new pending one. The first one a folder sees is current at once. For a generation the folder
    /// does not have yet, the delta must list every UID, not only what changed since a modseq.
    pub fn apply_delta(
        &mut self,
        folder: i64,
        uidvalidity: u32,
        modseq: Option<u64>,
        delta: &Delta,
    ) -> Result<()> {
        ensure!(uidvalidity != 0, "the server reported UIDVALIDITY 0");
        let modseq = modseq.map(i64::try_from).transpose()?;
        let tx = self.db.transaction()?;
        let (current, pending): (Option<u32>, Option<u32>) = tx.query_row(
            "SELECT uidvalidity, pending_uidvalidity FROM folders WHERE id = ?1",
            [folder],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let is_current = current.is_none_or(|current| current == uidvalidity);
        if is_current || pending != Some(uidvalidity) {
            // Whatever was pending is stale.
            tx.execute(
                "DELETE FROM placements WHERE folder = ?1 AND uidvalidity <> ?2",
                params![folder, current.unwrap_or(uidvalidity)],
            )?;
        }
        tx.execute(
            if is_current {
                "UPDATE folders SET uidvalidity = ?2, modseq = ?3,
                 pending_uidvalidity = NULL, pending_modseq = NULL WHERE id = ?1"
            } else {
                "UPDATE folders SET pending_uidvalidity = ?2, pending_modseq = ?3 WHERE id = ?1"
            },
            params![folder, uidvalidity, modseq],
        )?;
        {
            // Only the flags: a known UID keeps its message.
            let mut upsert = tx.prepare(
                "INSERT INTO placements (folder, uidvalidity, uid, flags) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (folder, uidvalidity, uid) DO UPDATE SET flags = ?4",
            )?;
            for (uid, flags) in &delta.upserts {
                upsert.execute(params![folder, uidvalidity, uid, flags.join(" ")])?;
            }
            let mut remove = tx.prepare(
                "DELETE FROM placements
                 WHERE folder = ?1 AND uidvalidity = ?2 AND uid BETWEEN ?3 AND ?4",
            )?;
            for range in &delta.removed {
                remove.execute(params![folder, uidvalidity, range.start(), range.end()])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Makes the pending generation current, once each of its placements has a message or an
    /// error. Returns whether it did.
    pub fn switch_generation(&mut self, folder: i64, uidvalidity: u32) -> Result<bool> {
        let tx = self.db.transaction()?;
        let ready: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM folders WHERE id = ?1 AND pending_uidvalidity = ?2)
             AND NOT EXISTS (SELECT 1 FROM placements WHERE folder = ?1 AND uidvalidity = ?2
                             AND message IS NULL AND error IS NULL)",
            params![folder, uidvalidity],
            |r| r.get(0),
        )?;
        if !ready {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM placements WHERE folder = ?1 AND uidvalidity <> ?2",
            params![folder, uidvalidity],
        )?;
        tx.execute(
            "UPDATE folders SET uidvalidity = pending_uidvalidity, modseq = pending_modseq,
             pending_uidvalidity = NULL, pending_modseq = NULL WHERE id = ?1",
            [folder],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The UIDs still to download, newest first.
    pub fn needs_bodies(&self, folder: i64, uidvalidity: u32) -> Result<Vec<u32>> {
        let mut query = self.db.prepare(
            "SELECT uid FROM placements
             WHERE folder = ?1 AND uidvalidity = ?2 AND message IS NULL AND error IS NULL
             ORDER BY uid DESC",
        )?;
        let rows = query.query_map(params![folder, uidvalidity], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The UIDs that [`mark_error`](Self::mark_error) gave up on with this error, newest first.
    pub fn failed_with(&self, folder: i64, uidvalidity: u32, error: &str) -> Result<Vec<u32>> {
        let mut query = self.db.prepare(
            "SELECT uid FROM placements
             WHERE folder = ?1 AND uidvalidity = ?2 AND message IS NULL AND error = ?3
             ORDER BY uid DESC",
        )?;
        let rows = query.query_map(params![folder, uidvalidity, error], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Writes the blobs, then attaches the messages to their placements in one transaction.
    /// A placement that is gone is skipped. Returns how many were attached.
    pub fn attach(&mut self, folder: i64, uidvalidity: u32, bodies: &[Body]) -> Result<usize> {
        // Every blob is on disk before any row points to it.
        let hashes = bodies
            .iter()
            .map(|body| self.write_blob(&body.raw))
            .collect::<Result<Vec<_>>>()?;
        let tx = self.db.transaction()?;
        let account: Option<i64> = tx
            .query_row("SELECT account FROM folders WHERE id = ?1", [folder], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(account) = account else {
            return Ok(0);
        };
        let mut attached = 0;
        for (body, hash) in bodies.iter().zip(&hashes) {
            let placed: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM placements
                 WHERE folder = ?1 AND uidvalidity = ?2 AND uid = ?3)",
                params![folder, uidvalidity, body.uid],
                |r| r.get(0),
            )?;
            if !placed {
                continue;
            }
            let message = insert_message(&tx, account, hash, &body.header)?;
            attached += tx.execute(
                "UPDATE placements SET message = ?4, error = NULL
                 WHERE folder = ?1 AND uidvalidity = ?2 AND uid = ?3",
                params![folder, uidvalidity, body.uid, message],
            )?;
        }
        tx.commit()?;
        Ok(attached)
    }

    /// Gives up on a body. Returns `false` if the placement is gone or already has a message.
    pub fn mark_error(
        &mut self,
        folder: i64,
        uidvalidity: u32,
        uid: u32,
        error: &str,
    ) -> Result<bool> {
        let marked = self.db.execute(
            "UPDATE placements SET error = ?4
             WHERE folder = ?1 AND uidvalidity = ?2 AND uid = ?3 AND message IS NULL",
            params![folder, uidvalidity, uid, error],
        )?;
        Ok(marked > 0)
    }

    /// The folder's messages, newest first.
    pub fn list(&self, folder: i64, unread: bool, limit: u32) -> Result<Vec<Listed>> {
        let mut query = self.db.prepare(&format!(
            "SELECT {MESSAGE}, p.uid, p.flags
             FROM folders f
             JOIN placements p ON p.folder = f.id AND p.uidvalidity = f.uidvalidity
             JOIN messages m ON m.id = p.message
             WHERE f.id = ?1 AND (NOT ?2 OR {UNSEEN})
             ORDER BY m.date DESC, p.uid DESC LIMIT ?3"
        ))?;
        let rows = query.query_map(params![folder, unread, limit], |r| {
            Ok(Listed {
                message: message_from(r)?,
                uid: r.get(7)?,
                flags: r
                    .get::<_, String>(8)?
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The message whose hash starts with `id`: 4 or more hex characters.
    pub fn message(&self, account: i64, id: &str) -> Result<Message> {
        ensure!(
            (4..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{id:?} is not a message id: use 4 to 64 hex characters"
        );
        // `g` sorts after every hex digit, so this range is the prefix, and uses the index.
        let mut query = self.db.prepare(&format!(
            "SELECT {MESSAGE} FROM messages m
             WHERE m.account = ?1 AND m.sha256 >= ?2 AND m.sha256 < ?2 || 'g' LIMIT 2"
        ))?;
        let mut found = query
            .query_map(params![account, id.to_ascii_lowercase()], message_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            found.len() < 2,
            "{id} matches more than one message, use more characters"
        );
        found.pop().with_context(|| format!("no message {id}"))
    }

    /// The message with the hash `keep`, then those of the thread that some folder still lists,
    /// newest first, up to `limit` in all. Each with whether a folder lists it as unread.
    pub fn thread(
        &self,
        account: i64,
        thread: Option<i64>,
        keep: &str,
        limit: u32,
    ) -> Result<Vec<(Message, bool)>> {
        let listed = "SELECT 1 FROM placements p
             JOIN folders f ON f.id = p.folder AND f.uidvalidity = p.uidvalidity
             WHERE p.message = m.id";
        // The `+` keeps SQLite on the thread index: otherwise it walks the whole account.
        let mut query = self.db.prepare(&format!(
            "SELECT {MESSAGE}, EXISTS ({listed} AND {UNSEEN}) FROM messages m
             WHERE (m.account = ?1 AND m.sha256 = ?3)
                 OR (+m.account = ?1 AND m.thread = ?2 AND EXISTS ({listed}))
             ORDER BY m.sha256 = ?3 DESC, m.date DESC, m.sha256 DESC LIMIT ?4"
        ))?;
        let rows = query.query_map(params![account, thread, keep, limit], |r| {
            Ok((message_from(r)?, r.get(7)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The raw bytes of a message.
    pub fn blob(&self, hash: &str) -> Result<Vec<u8>> {
        // The hash becomes a path.
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("{hash:?} is not a message hash");
        }
        let path = self.blob_path(hash);
        let file = fs::File::open(&path).with_context(|| path.display().to_string())?;
        zstd::decode_all(file).with_context(|| path.display().to_string())
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }

    /// Writes the raw bytes under their hash, durably, and returns the hash.
    fn write_blob(&self, raw: &[u8]) -> Result<String> {
        let hash: String = Sha256::digest(raw)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let path = self.blob_path(&hash);
        let shard = self.blobs.join(&hash[..2]);
        prepare_data_dir(&shard)?;
        // A blob only gets its name once it is complete, so an existing one is kept.
        if !path.exists() {
            // One writer per store, so the name is free or left over from a crash.
            let temp = path.with_extension("tmp");
            let mut file = private_file().truncate(true).open(&temp)?;
            file.write_all(&zstd::encode_all(raw, 0)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &path).with_context(|| path.display().to_string())?;
        }
        // The new name, and the shard's own, must be as durable as the row that follows.
        sync_dir(&shard)?;
        sync_dir(&self.blobs)?;
        Ok(hash)
    }

    fn blob_path(&self, hash: &str) -> PathBuf {
        self.blobs.join(&hash[..2]).join(format!("{hash}.zst"))
    }
}

/// Options to create or open a file that only this user can read.
fn private_file() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Makes the names in a directory durable.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    // Windows cannot open a directory this way, and NTFS journals renames.
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// For a login that now reaches other mail: its UIDs and modseqs mean nothing there. The mail
/// stays listed, under UIDVALIDITY 0, until the new generation replaces it.
fn forget_server_state(tx: &Transaction, account: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM placements WHERE (folder, uidvalidity) IN
         (SELECT id, pending_uidvalidity FROM folders WHERE account = ?1)",
        [account],
    )?;
    tx.execute(
        "UPDATE placements SET uidvalidity = 0
         WHERE folder IN (SELECT id FROM folders WHERE account = ?1)",
        [account],
    )?;
    tx.execute(
        "UPDATE folders SET uidvalidity = iif(uidvalidity IS NULL, NULL, 0), modseq = NULL,
         pending_uidvalidity = NULL, pending_modseq = NULL WHERE account = ?1",
        [account],
    )?;
    Ok(())
}

/// The row of this message, which the account has once however often it is placed.
pub(crate) fn insert_message(
    tx: &Transaction,
    account: i64,
    hash: &str,
    header: &Header,
) -> rusqlite::Result<i64> {
    let new = tx.execute(
        "INSERT INTO messages (account, sha256, subject, sender, recipients, cc, date)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (account, sha256) DO NOTHING",
        params![
            account,
            hash,
            header.subject,
            header.from,
            header.to,
            header.cc,
            header.date
        ],
    )?;
    let message = tx.query_row(
        "SELECT id FROM messages WHERE account = ?1 AND sha256 = ?2",
        params![account, hash],
        |r| r.get(0),
    )?;
    if new > 0 {
        thread::assign(tx, account, message, &header.message_ids)?;
    }
    Ok(message)
}

/// Reads the columns of [`MESSAGE`].
fn message_from(r: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        hash: r.get(0)?,
        subject: r.get(1)?,
        from: r.get(2)?,
        to: r.get(3)?,
        cc: r.get(4)?,
        date: r.get(5)?,
        thread: r.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn login() -> Login {
        Login {
            address: "ann@example.org".into(),
            host: "imap.example.org".into(),
            port: 993,
            user: "ann@example.org".into(),
            security: "tls".into(),
        }
    }

    struct Fixture {
        store: Store,
        // Dropped after the store: Windows cannot remove open files.
        tmp: TempDir,
        account: i64,
        inbox: i64,
    }

    impl Fixture {
        fn new() -> Fixture {
            let tmp = tempfile::tempdir().unwrap();
            let mut store = Store::open(&tmp.path().join("data")).unwrap();
            let account = store.save_account(&login()).unwrap();
            let inbox = store.add_folder(account, "INBOX").unwrap();
            Fixture {
                tmp,
                store,
                account,
                inbox,
            }
        }

        fn reopen(self) -> Fixture {
            drop(self.store);
            let store = Store::open(&self.tmp.path().join("data")).unwrap();
            Fixture { store, ..self }
        }

        fn add(&mut self, uidvalidity: u32, uids: &[u32]) {
            let delta = upserts(uids, &[]);
            self.store
                .apply_delta(self.inbox, uidvalidity, Some(1), &delta)
                .unwrap();
        }

        /// Downloads the body `raw` for `uid`.
        fn fetch(&mut self, uidvalidity: u32, uid: u32, raw: &str) -> usize {
            self.store
                .attach(self.inbox, uidvalidity, &[body(uid, raw)])
                .unwrap()
        }

        fn folder(&self) -> Folder {
            self.store.folder(self.account, "INBOX").unwrap().unwrap()
        }

        fn subjects(&self) -> Vec<String> {
            let listed = self.store.list(self.inbox, false, 100).unwrap();
            listed.into_iter().map(|l| l.message.subject).collect()
        }

        fn count(&self, table: &str) -> i64 {
            let sql = format!("SELECT count(*) FROM {table}");
            self.store.db.query_row(&sql, [], |r| r.get(0)).unwrap()
        }
    }

    fn upserts(uids: &[u32], flags: &[&str]) -> Delta {
        let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
        Delta {
            upserts: uids.iter().map(|&uid| (uid, flags.clone())).collect(),
            removed: Vec::new(),
        }
    }

    /// The raw text doubles as the subject.
    fn body(uid: u32, raw: &str) -> Body {
        Body {
            uid,
            raw: raw.as_bytes().to_vec(),
            header: Header {
                subject: raw.into(),
                message_ids: vec![format!("{raw}@example.org"), format!("{raw}@example.org")],
                ..Header::default()
            },
        }
    }

    #[test]
    fn everything_survives_a_reopen() {
        let mut f = Fixture::new();
        f.store.set_setting("autostart", "on").unwrap();
        f.store.set_setting("autostart", "off").unwrap();
        f.add(7, &[1]);
        assert_eq!(f.fetch(7, 1, "hello"), 1);
        let f = f.reopen();

        assert_eq!(f.store.setting("autostart").unwrap().unwrap(), "off");
        assert_eq!(f.store.setting("other").unwrap(), None);
        assert_eq!(f.folder().uidvalidity, Some(7));
        assert_eq!(f.folder().modseq, Some(1));
        let listed = f.store.list(f.inbox, false, 10).unwrap();
        let hash = &listed[0].message.hash;
        assert_eq!(listed[0].message.short_id(), &hash[..8]);
        assert_eq!(f.store.blob(hash).unwrap(), b"hello");
        assert_eq!(f.count("message_ids"), 1);
        assert_eq!(f.store.accounts().unwrap()[0].login, login());
    }

    #[test]
    fn newer_database_is_refused_and_left_alone() {
        let f = Fixture::new();
        f.store.db.pragma_update(None, "user_version", 99).unwrap();
        let dir = f.tmp.path().join("data");
        drop(f.store);

        let error = Store::open(&dir).err().unwrap();
        assert!(error.to_string().contains("newer"), "{error}");
        let db = Connection::open(dir.join("finchpost.db")).unwrap();
        let version: u32 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 99);
    }

    #[test]
    fn database_is_wal_with_foreign_keys() {
        let f = Fixture::new();
        let mode: String = f
            .store
            .db
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let keys: bool = f
            .store
            .db
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert!(keys);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let mut f = Fixture::new();
        f.add(7, &[1]);
        f.fetch(7, 1, "hello");
        let dir = f.tmp.path().join("data");
        let hash = f.store.list(f.inbox, false, 1).unwrap()[0]
            .message
            .hash
            .clone();
        let blob = f.store.blob_path(&hash);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("blobs")), 0o700);
        assert_eq!(mode(blob.parent().unwrap()), 0o700);
        assert_eq!(mode(&blob), 0o600);
        assert_eq!(mode(&dir.join("finchpost.db")), 0o600);
        assert_eq!(mode(&dir.join("finchpost.db-wal")), 0o600);
    }

    #[test]
    fn crash_between_blob_and_row_is_repaired_by_the_next_sync() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        let hash = f.store.write_blob(b"hello").unwrap();
        let path = f.store.blob_path(&hash);
        // And a crash in the middle of writing the next one.
        let other = f.store.blob_path(&f.store.write_blob(b"other").unwrap());
        fs::remove_file(&other).unwrap();
        fs::write(other.with_extension("tmp"), b"half").unwrap();
        let mut f = f.reopen();

        assert_eq!(f.count("messages"), 0);
        assert_eq!(f.store.needs_bodies(f.inbox, 7).unwrap(), [1]);
        assert_eq!(f.fetch(7, 1, "hello"), 1);
        assert_eq!(f.store.blob(&hash).unwrap(), b"hello");
        assert!(path.ends_with(Path::new(&hash[..2]).join(format!("{hash}.zst"))));

        f.add(7, &[2]);
        f.fetch(7, 2, "other");
        assert_eq!(fs::read_dir(other.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(
            zstd::decode_all(&fs::read(other).unwrap()[..]).unwrap(),
            b"other"
        );
    }

    #[test]
    fn same_bytes_in_two_folders_are_one_message() {
        let mut f = Fixture::new();
        let archive = f.store.add_folder(f.account, "Archive").unwrap();
        assert_eq!(f.store.add_folder(f.account, "Archive").unwrap(), archive);
        f.add(7, &[1]);
        f.fetch(7, 1, "hello");
        f.store
            .apply_delta(archive, 3, None, &upserts(&[9], &[]))
            .unwrap();
        f.store.attach(archive, 3, &[body(9, "hello")]).unwrap();
        assert_eq!(f.count("messages"), 1);

        // Ids survive a move: removing the folder and the placement keeps the message.
        let hash = f.store.list(archive, false, 1).unwrap()[0]
            .message
            .hash
            .clone();
        f.store.remove_folder(archive).unwrap();
        let removed = Delta {
            removed: vec![1..=1, 5..=9],
            ..Delta::default()
        };
        f.store.apply_delta(f.inbox, 7, None, &removed).unwrap();
        assert_eq!(f.count("placements"), 0);
        assert_eq!(f.store.message(f.account, &hash).unwrap().subject, "hello");
        assert!(f.store.folder(f.account, "Archive").unwrap().is_none());
    }

    #[test]
    fn delta_updates_flags_and_removes_ranges() {
        let mut f = Fixture::new();
        f.add(7, &[1, 2, 3, 4]);
        f.fetch(7, 1, "one");
        f.store.mark_error(f.inbox, 7, 2, "too big").unwrap();

        let mut delta = upserts(&[1, 2], &["\\Seen", "$Label"]);
        // 99 is unknown, and VANISHED can send huge ranges.
        delta.removed = vec![3..=3, 5..=u32::MAX];
        f.store.apply_delta(f.inbox, 7, Some(2), &delta).unwrap();

        assert_eq!(f.store.uids(f.inbox, 7).unwrap(), [1, 2, 4]);
        assert_eq!(f.folder().modseq, Some(2));
        let listed = f.store.list(f.inbox, false, 10).unwrap();
        assert_eq!(listed[0].flags, ["\\Seen", "$Label"]);
        assert_eq!(listed[0].message.subject, "one");
        assert_eq!(f.store.needs_bodies(f.inbox, 7).unwrap(), [4]);
    }

    #[test]
    fn failed_delta_changes_nothing() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        // UID 0 does not exist, and comes after a valid row.
        let delta = upserts(&[2, 0], &[]);
        assert!(f.store.apply_delta(f.inbox, 7, Some(5), &delta).is_err());
        assert_eq!(f.folder().modseq, Some(1));
        assert_eq!(f.store.uids(f.inbox, 7).unwrap(), [1]);

        assert!(f.store.apply_delta(f.inbox, 8, Some(5), &delta).is_err());
        assert_eq!(f.folder().pending_uidvalidity, None);
        assert!(f.store.apply_delta(f.inbox, 0, None, &delta).is_err());
    }

    #[test]
    fn bodies_are_wanted_newest_first_until_attached_or_failed() {
        let mut f = Fixture::new();
        f.add(7, &[1, 3, 2]);
        assert_eq!(f.store.needs_bodies(f.inbox, 7).unwrap(), [3, 2, 1]);

        f.fetch(7, 3, "three");
        assert!(f.store.mark_error(f.inbox, 7, 2, "too big").unwrap());
        assert!(!f.store.mark_error(f.inbox, 7, 3, "too big").unwrap());
        assert!(!f.store.mark_error(f.inbox, 7, 9, "too big").unwrap());
        assert!(!f.store.mark_error(f.inbox, 8, 1, "too big").unwrap());
        assert_eq!(f.store.needs_bodies(f.inbox, 7).unwrap(), [1]);

        // Gone, or from another generation: skipped, and not recreated.
        assert_eq!(f.fetch(7, 9, "gone"), 0);
        assert_eq!(f.fetch(8, 1, "other"), 0);
        assert_eq!(f.count("messages"), 1);
        assert_eq!(f.count("placements"), 3);
        f.store.remove_folder(f.inbox).unwrap();
        assert_eq!(f.fetch(7, 1, "one"), 0);
    }

    #[test]
    fn new_uidvalidity_switches_only_when_complete() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        f.fetch(7, 1, "old");
        f.add(8, &[1, 2]);
        assert_eq!(f.folder().uidvalidity, Some(7));
        assert_eq!(f.folder().pending_uidvalidity, Some(8));
        assert_eq!(f.folder().pending_modseq, Some(1));

        f.fetch(8, 2, "new");
        assert_eq!(f.subjects(), ["old"]);
        assert!(!f.store.switch_generation(f.inbox, 8).unwrap());

        // An interrupted sync resumes: the bodies it has stay.
        let mut f = f.reopen();
        f.add(8, &[1, 2]);
        assert_eq!(f.store.needs_bodies(f.inbox, 8).unwrap(), [1]);
        f.store.mark_error(f.inbox, 8, 1, "too big").unwrap();
        assert!(!f.store.switch_generation(f.inbox, 7).unwrap());
        assert!(f.store.switch_generation(f.inbox, 8).unwrap());

        assert_eq!(f.subjects(), ["new"]);
        assert_eq!(f.folder().uidvalidity, Some(8));
        assert_eq!(f.folder().pending_uidvalidity, None);
        assert_eq!(f.folder().pending_modseq, None);
        assert_eq!(f.count("placements"), 2);
        assert!(!f.store.switch_generation(f.inbox, 8).unwrap());
    }

    #[test]
    fn empty_new_generation_can_switch() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        f.add(8, &[]);
        assert!(f.store.switch_generation(f.inbox, 8).unwrap());
        assert_eq!(f.count("placements"), 0);
    }

    #[test]
    fn another_uidvalidity_discards_the_pending_generation() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        f.add(8, &[5]);
        f.add(9, &[6]);
        assert_eq!(f.folder().pending_uidvalidity, Some(9));
        assert!(f.store.uids(f.inbox, 8).unwrap().is_empty());
        assert_eq!(f.store.uids(f.inbox, 7).unwrap(), [1]);

        // Back to the current one: the pending generation is stale.
        f.add(7, &[2]);
        assert_eq!(f.folder().pending_uidvalidity, None);
        assert!(f.store.uids(f.inbox, 9).unwrap().is_empty());
        assert_eq!(f.store.uids(f.inbox, 7).unwrap(), [1, 2]);
    }

    #[test]
    fn new_server_starts_new_generations_even_with_the_same_uidvalidity() {
        let mut f = Fixture::new();
        f.add(7, &[1]);
        f.fetch(7, 1, "old");
        f.add(8, &[1]);

        // A new port or security is the same server.
        let mut moved = Login {
            port: 143,
            security: "starttls".into(),
            ..login()
        };
        assert_eq!(f.store.save_account(&moved).unwrap(), f.account);
        assert_eq!(f.folder().uidvalidity, Some(7));

        moved.host = "other.example.org".into();
        assert_eq!(f.store.save_account(&moved).unwrap(), f.account);
        assert_eq!(f.store.accounts().unwrap()[0].login, moved);
        assert_eq!(f.folder().uidvalidity, Some(0));
        assert_eq!(f.folder().modseq, None);
        assert_eq!(f.folder().pending_uidvalidity, None);
        assert_eq!(f.subjects(), ["old"]);
        assert_eq!(f.count("placements"), 1);

        f.add(7, &[1]);
        assert_eq!(f.folder().pending_uidvalidity, Some(7));
        assert_eq!(f.store.needs_bodies(f.inbox, 7).unwrap(), [1]);
        assert_eq!(f.subjects(), ["old"]);

        moved.user = "bob".into();
        f.store.save_account(&moved).unwrap();
        assert_eq!(f.folder().pending_uidvalidity, None);
        assert_eq!(f.subjects(), ["old"]);

        f.add(7, &[1]);
        f.fetch(7, 1, "new");
        assert!(f.store.switch_generation(f.inbox, 7).unwrap());
        assert_eq!(f.folder().uidvalidity, Some(7));
        assert_eq!(f.subjects(), ["new"]);
        assert_eq!(f.count("placements"), 1);
    }

    #[test]
    fn new_server_before_the_first_sync_has_no_generation_to_replace() {
        let mut f = Fixture::new();
        let mut moved = login();
        moved.host = "other.example.org".into();
        f.store.save_account(&moved).unwrap();
        assert_eq!(f.folder().uidvalidity, None);
        f.add(7, &[1]);
        assert_eq!(f.folder().uidvalidity, Some(7));
    }

    #[test]
    fn list_is_newest_first_with_unread_and_limit() {
        let mut f = Fixture::new();
        f.add(7, &[1, 2, 3, 4]);
        let mut bodies = [body(1, "b"), body(2, "c"), body(3, "a"), body(4, "undated")];
        for (body, date) in bodies.iter_mut().zip([Some(20), Some(20), Some(30), None]) {
            body.header.date = date;
        }
        f.store.attach(f.inbox, 7, &bodies).unwrap();
        f.store
            .apply_delta(f.inbox, 7, None, &upserts(&[3], &["\\SEEN"]))
            .unwrap();

        assert_eq!(f.subjects(), ["a", "c", "b", "undated"]);
        let unread = f.store.list(f.inbox, true, 2).unwrap();
        let uids: Vec<u32> = unread.iter().map(|l| l.uid).collect();
        assert_eq!(uids, [2, 1]);
    }

    #[test]
    fn id_prefix_must_be_hex_and_unique() {
        let f = Fixture::new();
        for hash in ["abcd1111", "abcd2222"] {
            f.store
                .db
                .execute(
                    "INSERT INTO messages (account, sha256, subject, sender, recipients, cc)
                     VALUES (?1, ?2, ?2, '', '', '')",
                    params![f.account, hash],
                )
                .unwrap();
        }
        let find = |id: &str| f.store.message(f.account, id);
        assert_eq!(find("abcd1").unwrap().hash, "abcd1111");
        assert_eq!(find("ABCD2222").unwrap().hash, "abcd2222");
        let error = |id: &str| find(id).unwrap_err().to_string();
        assert!(error("abcd").contains("more than one"));
        assert!(error("ffff").contains("no message"));
        for bad in ["abc", "abcg", "ab%_", "abcd' OR 1", "", &"a".repeat(65)] {
            assert!(error(bad).contains("not a message id"), "{bad}");
        }
        // Another account's mail is not visible.
        assert!(f.store.message(f.account + 1, "abcd1").is_err());
        assert!(f.store.blob("../../finchpost.db").is_err());
    }

    #[test]
    fn a_thread_lists_each_placed_message_once_oldest_first() {
        let mut f = Fixture::new();
        f.add(7, &[1, 2, 3, 4]);
        let mut bodies = [
            body(1, "reply"),
            body(2, "root"),
            body(3, "gone"),
            body(4, "alone"),
        ];
        for (body, date) in bodies.iter_mut().zip([30, 10, 20, 40]) {
            body.header.date = Some(date);
        }
        bodies[0].header.message_ids.push("root@example.org".into());
        bodies[2].header.message_ids.push("root@example.org".into());
        f.store.attach(f.inbox, 7, &bodies).unwrap();
        // The root is also in another folder.
        let archive = f.store.add_folder(f.account, "Archive").unwrap();
        f.store
            .apply_delta(archive, 3, None, &upserts(&[9], &[]))
            .unwrap();
        let mut copy = body(9, "root");
        copy.header.date = Some(10);
        f.store.attach(archive, 3, &[copy]).unwrap();

        let listed = f.store.list(f.inbox, false, 10).unwrap();
        let find = |subject: &str| {
            let found = listed.iter().find(|l| l.message.subject == subject);
            found.unwrap().message.thread.unwrap()
        };
        let thread = find("reply");
        assert_eq!(find("root"), thread);
        assert_ne!(find("alone"), thread);
        let subjects = |f: &Fixture, account: i64| -> Vec<String> {
            let messages = f.store.thread(account, Some(thread), "", 100).unwrap();
            // Newest first.
            messages.into_iter().rev().map(|(m, _)| m.subject).collect()
        };
        assert_eq!(subjects(&f, f.account), ["root", "gone", "reply"]);
        assert!(subjects(&f, f.account + 1).is_empty());
        // The one asked for stays when the limit cuts, although it is the oldest.
        let root = listed.iter().find(|l| l.message.subject == "root").unwrap();
        let cut = f
            .store
            .thread(f.account, Some(thread), &root.message.hash, 2)
            .unwrap();
        let cut: Vec<_> = cut.iter().map(|(m, _)| m.subject.as_str()).collect();
        assert_eq!(cut, ["root", "reply"]);

        // A message that left every folder is not listed, and still links its thread.
        let removed = Delta {
            removed: std::iter::once(3..=3).collect(),
            ..Delta::default()
        };
        f.store.apply_delta(f.inbox, 7, None, &removed).unwrap();
        assert_eq!(subjects(&f, f.account), ["root", "reply"]);
        // A generation that is not listed yet does not count.
        f.add(8, &[1]);
        let mut pending = body(1, "new");
        pending.header.message_ids = vec!["gone@example.org".into()];
        f.store.attach(f.inbox, 8, &[pending]).unwrap();
        assert_eq!(subjects(&f, f.account), ["root", "reply"]);
        assert!(f.store.switch_generation(f.inbox, 8).unwrap());
        assert_eq!(subjects(&f, f.account), ["new", "root"]);
    }

    #[test]
    fn a_failed_sync_keeps_the_last_success() {
        let mut f = Fixture::new();
        f.store.set_synced(f.account, 100).unwrap();
        f.store.set_sync_error(f.account, "offline", false).unwrap();
        let account = &f.store.accounts().unwrap()[0];
        assert_eq!(account.last_sync, Some(100));
        assert_eq!(account.last_error.as_deref(), Some("offline"));

        f.store.set_synced(f.account, 200).unwrap();
        let account = &f.store.accounts().unwrap()[0];
        assert_eq!(account.last_sync, Some(200));
        assert_eq!(account.last_error, None);
    }

    #[test]
    fn saving_the_account_again_drops_the_old_error() {
        let mut f = Fixture::new();
        f.store.set_synced(f.account, 100).unwrap();
        f.store
            .set_sync_error(f.account, "wrong password", true)
            .unwrap();
        f.store.save_account(&login()).unwrap();
        let account = &f.store.accounts().unwrap()[0];
        assert_eq!((account.last_sync, &account.last_error), (Some(100), &None));
    }

    #[test]
    fn parked_follows_the_latest_sync_and_ends_with_account_add() {
        let mut f = Fixture::new();
        assert!(!f.store.parked().unwrap());
        let park = |f: &mut Fixture| {
            f.store.set_sync_error(f.account, "refused", true).unwrap();
            assert!(f.store.parked().unwrap());
        };
        park(&mut f);
        f.store.set_sync_error(f.account, "offline", false).unwrap();
        assert!(!f.store.parked().unwrap());
        park(&mut f);
        f.store.set_synced(f.account, 1).unwrap();
        assert!(!f.store.parked().unwrap());
        park(&mut f);
        f.store.save_account(&login()).unwrap();
        assert!(!f.store.parked().unwrap());
    }

    #[test]
    fn counts_mail_listed_pending_and_skipped() {
        let mut f = Fixture::new();
        let counts = |f: &Fixture| {
            let counts = f.store.counts(f.account).unwrap();
            (counts.messages, counts.pending, counts.skipped)
        };
        assert_eq!(counts(&f), (0, 0, 0));
        f.add(7, &[1, 2, 3, 4]);
        f.fetch(7, 1, "one");
        f.fetch(7, 2, "two");
        f.store.mark_error(f.inbox, 7, 3, "too large").unwrap();
        assert_eq!(counts(&f), (2, 1, 1));

        // The same mail in a second folder is one message, and is waited for there on its own.
        let other = f.store.add_folder(f.account, "Archive").unwrap();
        f.store
            .apply_delta(other, 9, None, &upserts(&[5, 6], &[]))
            .unwrap();
        f.store.attach(other, 9, &[body(5, "one")]).unwrap();
        assert_eq!(counts(&f), (2, 2, 1));

        // Removed from the server, its row stays and it is no longer counted.
        let delta = Delta {
            removed: std::iter::once(2..=2).collect(),
            ..Delta::default()
        };
        f.store.apply_delta(f.inbox, 7, None, &delta).unwrap();
        assert_eq!(counts(&f), (1, 2, 1));

        // A generation that is not listed yet has mail to download, and none to count.
        // What the old one still lacked, or gave up on, is not asked for any more.
        f.add(8, &[1]);
        assert_eq!(counts(&f), (1, 2, 0));
        f.fetch(8, 1, "new");
        assert_eq!(counts(&f), (1, 1, 0));
    }
}

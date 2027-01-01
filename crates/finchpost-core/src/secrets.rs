//! Passwords in the OS keychain, one per account address.
//!
//! The calls block, and may wait for the user to unlock the keychain: run them in
//! `spawn_blocking`.

#[cfg(debug_assertions)]
use std::collections::HashMap;
#[cfg(debug_assertions)]
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use finchpost_proto::Secret;
use keyring::{Entry, Error};

const SERVICE: &str = "finchpost";

pub enum Keychain {
    Os,
    /// Forgotten when the process ends. Only in debug builds, for tests.
    #[cfg(debug_assertions)]
    Memory(Mutex<HashMap<String, String>>),
}

impl Keychain {
    /// The OS keychain. A debug build takes `FINCHPOST_KEYCHAIN=memory` to stay away from it.
    pub fn from_env() -> Result<Keychain> {
        #[cfg(debug_assertions)]
        return Keychain::from_var(std::env::var_os("FINCHPOST_KEYCHAIN"));
        #[cfg(not(debug_assertions))]
        Ok(Keychain::Os)
    }

    #[cfg(debug_assertions)]
    fn from_var(value: Option<std::ffi::OsString>) -> Result<Keychain> {
        match value {
            None => Ok(Keychain::Os),
            Some(value) if value == "memory" => Ok(Keychain::Memory(Mutex::default())),
            Some(_) => Err(anyhow!("FINCHPOST_KEYCHAIN can only be `memory`")),
        }
    }

    pub fn set(&self, address: &str, password: &Secret) -> Result<()> {
        match self {
            Self::Os => entry(address)?
                .set_password(password.expose())
                .map_err(hidden),
            #[cfg(debug_assertions)]
            Self::Memory(map) => {
                lock(map).insert(address.to_owned(), password.expose().to_owned());
                Ok(())
            }
        }
    }

    /// `None` if there is no password for this address.
    pub fn get(&self, address: &str) -> Result<Option<Secret>> {
        match self {
            Self::Os => match entry(address)?.get_password() {
                Ok(password) => Ok(Some(Secret::new(password))),
                Err(Error::NoEntry) => Ok(None),
                Err(err) => Err(hidden(err)),
            },
            #[cfg(debug_assertions)]
            Self::Memory(map) => Ok(lock(map).get(address).cloned().map(Secret::new)),
        }
    }

    /// Succeeds if there is none.
    pub fn delete(&self, address: &str) -> Result<()> {
        match self {
            Self::Os => match entry(address)?.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => Ok(()),
                Err(err) => Err(hidden(err)),
            },
            #[cfg(debug_assertions)]
            Self::Memory(map) => {
                lock(map).remove(address);
                Ok(())
            }
        }
    }
}

#[cfg(debug_assertions)]
fn lock(
    map: &Mutex<HashMap<String, String>>,
) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn entry(address: &str) -> Result<Entry> {
    // `Entry::new` only says that there is no store, not why.
    if let Err(err) = Entry::store_status() {
        return Err(anyhow!("the OS keychain is not available: {err}"));
    }
    Entry::new(SERVICE, address).map_err(hidden)
}

/// Only the message: some `keyring` errors hold the password's bytes, which `Debug` would print.
fn hidden(err: Error) -> anyhow::Error {
    anyhow!("the OS keychain failed: {err}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(debug_assertions)]
    fn password(text: &str) -> Secret {
        Secret::new(text.into())
    }

    // Never `Keychain::Os`: tests must not touch the real keychain.
    #[cfg(debug_assertions)]
    #[test]
    fn the_memory_store_keeps_one_password_per_account() {
        let keychain = Keychain::Memory(Default::default());
        let get = |address| {
            keychain
                .get(address)
                .unwrap()
                .map(|found| found.expose().to_owned())
        };
        assert_eq!(get("a@example.org"), None);
        keychain.set("a@example.org", &password("first")).unwrap();
        keychain.set("b@example.org", &password("other")).unwrap();
        keychain.set("a@example.org", &password("second")).unwrap();
        assert_eq!(get("a@example.org").as_deref(), Some("second"));
        keychain.delete("a@example.org").unwrap();
        keychain.delete("a@example.org").unwrap();
        assert_eq!(get("a@example.org"), None);
        assert_eq!(get("b@example.org").as_deref(), Some("other"));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn only_the_word_memory_replaces_the_os_keychain() {
        let from = |value: Option<&str>| Keychain::from_var(value.map(Into::into));
        assert!(matches!(from(None), Ok(Keychain::Os)));
        assert!(matches!(from(Some("memory")), Ok(Keychain::Memory(_))));
        // A typo must not write to the real keychain.
        assert!(from(Some("mem")).is_err());
    }

    #[test]
    fn a_keychain_error_does_not_print_the_password() {
        let err = hidden(keyring::Error::BadEncoding(b"hunter2".to_vec()));
        let shown = format!("{err} {err:#} {err:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("104, 117"),
            "{shown}"
        );
        assert!(shown.contains("keychain"), "{shown}");
    }
}

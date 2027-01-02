//! Passwords in the OS keychain, each under a name that the caller gives.
//!
//! The calls block, and may wait for the user to unlock the keychain: run them in
//! `spawn_blocking`.

#[cfg(debug_assertions)]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(debug_assertions)]
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use finchpost_proto::Secret;
use keyring_core::{CredentialStore, Entry, Error};

const SERVICE: &str = "finchpost";

pub enum Keychain {
    Os,
    /// Forgotten when the process ends. Only in debug builds, for tests.
    #[cfg(debug_assertions)]
    Memory(Mutex<HashMap<String, String>>),
    /// Reads fail as long as there is a [`Fault`], and then come from the other keychain.
    #[cfg(all(test, debug_assertions))]
    Faulty(Mutex<Option<Fault>>, Box<Keychain>),
}

#[cfg(all(test, debug_assertions))]
#[derive(Clone, Copy)]
pub enum Fault {
    Unreachable,
    Get,
}

/// The store of the OS could not be set up. Nothing was asked of the user, so trying again is
/// harmless, unlike after any other failure.
#[derive(Debug)]
pub(crate) struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the OS keychain is not available: {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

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

    pub fn set(&self, name: &str, password: &Secret) -> Result<()> {
        match self {
            Self::Os => entry(name)?.set_password(password.expose()).map_err(hidden),
            #[cfg(debug_assertions)]
            Self::Memory(map) => {
                lock(map).insert(name.to_owned(), password.expose().to_owned());
                Ok(())
            }
            #[cfg(all(test, debug_assertions))]
            Self::Faulty(_, then) => then.set(name, password),
        }
    }

    /// `None` if there is no password under this name.
    pub fn get(&self, name: &str) -> Result<Option<Secret>> {
        match self {
            Self::Os => match entry(name)?.get_password() {
                Ok(password) => Ok(Some(Secret::new(password))),
                Err(Error::NoEntry) => Ok(None),
                Err(err) => Err(hidden(err)),
            },
            #[cfg(debug_assertions)]
            Self::Memory(map) => Ok(lock(map).get(name).cloned().map(Secret::new)),
            #[cfg(all(test, debug_assertions))]
            Self::Faulty(fault, then) => match *fault.lock().unwrap() {
                Some(Fault::Unreachable) => Err(Unreachable("no bus".into()).into()),
                Some(Fault::Get) => Err(anyhow!("the OS keychain failed: access denied")),
                None => then.get(name),
            },
        }
    }

    /// Succeeds if there is none.
    pub fn delete(&self, name: &str) -> Result<()> {
        match self {
            Self::Os => match entry(name)?.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => Ok(()),
                Err(err) => Err(hidden(err)),
            },
            #[cfg(debug_assertions)]
            Self::Memory(map) => {
                lock(map).remove(name);
                Ok(())
            }
            #[cfg(all(test, debug_assertions))]
            Self::Faulty(_, then) => then.delete(name),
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

fn entry(name: &str) -> Result<Entry> {
    connect(open_os_store)?;
    Entry::new(SERVICE, name).map_err(hidden)
}

/// Makes the store the default one, unless there is one. A failure is not kept: the next call
/// tries again, as the keyring may start after the daemon.
fn connect(open: impl FnOnce() -> keyring_core::Result<Arc<CredentialStore>>) -> Result<()> {
    if keyring_core::get_default_store().is_none() {
        let store = open().map_err(|err| Unreachable(err.to_string()))?;
        keyring_core::set_default_store(store);
    }
    Ok(())
}

// None of these prompts: the Secret Service one only connects to the session bus and opens a
// session, and the others cannot fail. Unlocking is asked for when an entry is used.

#[cfg(target_os = "macos")]
fn open_os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

#[cfg(target_os = "windows")]
fn open_os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
fn open_os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    Ok(zbus_secret_service_keyring_store::Store::new()?)
}

/// Only the message: some `keyring_core` errors hold the password's bytes, which `Debug` would
/// print.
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

    // The only test that sets the default store, which is global. Never with `open_os_store`.
    #[test]
    fn a_store_that_could_not_be_set_up_is_tried_again() {
        let err = connect(|| Err(Error::PlatformFailure("no bus".into()))).unwrap_err();
        assert!(err.is::<Unreachable>(), "{err:?}");
        assert!(err.to_string().contains("no bus"), "{err}");
        connect(|| Ok(keyring_core::mock::Store::new()?)).unwrap();
        connect(|| panic!("the store is set up already")).unwrap();
        keyring_core::unset_default_store();
    }

    #[test]
    fn a_keychain_error_does_not_print_the_password() {
        let err = hidden(Error::BadEncoding(b"hunter2".to_vec()));
        let shown = format!("{err} {err:#} {err:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("104, 117"),
            "{shown}"
        );
        assert!(shown.contains("keychain"), "{shown}");
    }
}

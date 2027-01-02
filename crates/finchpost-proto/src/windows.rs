//! Windows named pipe transport, open to the current user only.
#![allow(unsafe_code)]

use std::fs;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Console::{
    FreeConsole, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::paths;

/// The two ends of a connection are different types here.
pub type ServerStream = NamedPipeServer;
pub type ClientStream = NamedPipeClient;

/// Creates the data directory if needed. Its access is not checked: `%APPDATA%` is private to
/// the user by default, and the pipe has its own protection.
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))
}

pub struct Listener {
    name: String,
    user: User,
    /// The instance the next client gets.
    current: NamedPipeServer,
}

impl Listener {
    /// The caller must hold the daemon lock, as on Unix: the pipe name may still exist because a
    /// client of a dead daemon holds an instance, and it is then used again. Must be called
    /// inside a tokio runtime.
    pub fn bind(dir: &Path) -> io::Result<Listener> {
        let user = User::current()?;
        let name = pipe_name(dir, &user)?;
        let taken = |why: &str| {
            let message = format!("another user took the pipe name {name}: {why}");
            io::Error::new(ErrorKind::PermissionDenied, message)
        };
        let current = create(&name, &user).map_err(|e| match e.kind() {
            ErrorKind::PermissionDenied => taken(&e.to_string()),
            _ => e,
        })?;
        // All instances of a name share the security descriptor that its first creator set, so
        // a name that someone else created shows them as the owner here.
        if !is_owned_by(&current, &user)? {
            return Err(taken("they own it"));
        }
        Ok(Listener {
            name,
            user,
            current,
        })
    }

    /// The next connection. The pipe's DACL keeps other users out. Cancel safe, and after an
    /// error it can simply be called again.
    pub async fn accept(&mut self) -> io::Result<ServerStream> {
        if let Err(e) = self.current.connect().await {
            // This instance may never work again, so replace it if that works now.
            if let Ok(fresh) = create(&self.name, &self.user) {
                self.current = fresh;
            }
            return Err(e);
        }
        // The next instance exists before this one is served, so clients never see a missing
        // pipe. If this fails, `current` stays connected and the next call hands it out.
        let next = create(&self.name, &self.user)?;
        Ok(std::mem::replace(&mut self.current, next))
    }
}

/// A pipe name goes away with its last handle, so there is nothing to remove.
pub fn remove_socket(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Leaves the console, then forgets the std handles.
///
/// `finchpostd` is a console program, so a start at login gives it a window, and closing that
/// would end it. A client starts it without one.
///
/// A daemon started without handle inheritance still gets from std the numbers of the client's
/// handles, which are invalid here, or later name something else. Must be called before anything
/// prints or opens a file.
pub fn clear_std_handles() {
    // SAFETY: takes no arguments. It fails if there is no console, which is what is wanted.
    unsafe { FreeConsole() };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only changes which handle the process counts as standard. Null means none,
        // which std treats as a closed stream. Nothing has taken the old value yet.
        unsafe { SetStdHandle(which, null_mut()) };
    }
}

/// Prepares the data directory and connects to the daemon serving it. A busy pipe is
/// `WouldBlock`.
pub async fn connect(dir: &Path) -> io::Result<ClientStream> {
    prepare_data_dir(dir)?;
    let user = User::current()?;
    let pipe = ClientOptions::new()
        .open(pipe_name(dir, &user)?)
        .map_err(|e| {
            if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                io::Error::new(ErrorKind::WouldBlock, e)
            } else {
                e
            }
        })?;
    // Another user could have created the name first.
    if !is_owned_by(&pipe, &user)? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the other end of the pipe belongs to another user",
        ));
    }
    Ok(pipe)
}

/// One per data directory, however its path is spelled.
fn pipe_name(dir: &Path, user: &User) -> io::Result<String> {
    let dir = fs::canonicalize(dir)?;
    let hash = paths::dir_hash(dir.as_os_str().encode_wide());
    Ok(format!(r"\\.\pipe\finchpost-{}-{hash:016x}", user.text))
}

/// A new pipe instance that only `user` can open. Remote clients are rejected, as tokio does by
/// default.
fn create(name: &str, user: &User) -> io::Result<NamedPipeServer> {
    let sid = &user.text;
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})\0")
        .encode_utf16()
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: `sddl` is NUL terminated and `descriptor` receives a LocalAlloc'ed block.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let descriptor = Local(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: `attributes` and the descriptor it points to outlive the call.
    unsafe {
        ServerOptions::new().create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    }
}

fn is_owned_by(pipe: &impl AsRawHandle, user: &User) -> io::Result<bool> {
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the handle is open, and only the two requested outputs are passed.
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // `owner` points into this block.
    let _descriptor = Local(descriptor);
    // SAFETY: both are valid SIDs.
    Ok(unsafe { EqualSid(owner, user.sid()) } != 0)
}

/// The user this process runs as.
struct User {
    /// A `TOKEN_USER` with its SID behind it. Boxed, because it points into itself.
    token_user: Box<[u64; 16]>,
    /// The SID as `S-1-...`.
    text: String,
}

impl User {
    fn current() -> io::Result<User> {
        let mut token = null_mut();
        // SAFETY: the pseudo handle of this process is always valid, `token` receives a handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh handle that nothing else owns.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };

        // Room for a TOKEN_USER and the longest SID (68 bytes).
        let mut user = User {
            token_user: Box::new([0; 16]),
            text: String::new(),
        };
        let mut length = 0;
        // SAFETY: the buffer is writable, aligned and as long as stated.
        let read = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.token_user.as_mut_ptr().cast(),
                size_of_val(&*user.token_user) as u32,
                &mut length,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut text = null_mut();
        // SAFETY: the SID is valid, `text` receives a LocalAlloc'ed string.
        if unsafe { ConvertSidToStringSidW(user.sid(), &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _text = Local(text.cast());
        // SAFETY: `text` is NUL terminated and lives until `_text` is dropped.
        user.text = unsafe {
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
        };
        Ok(user)
    }

    fn sid(&self) -> PSID {
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER.
        unsafe { (*self.token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

/// Memory that Windows allocated with `LocalAlloc`.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: only built from blocks the caller owns and no longer uses.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
        GetAce, GetAclInformation, GetSecurityDescriptorControl, SE_DACL_PROTECTED,
    };

    fn run(future: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future);
    }

    #[test]
    fn only_the_current_user_owns_and_may_open_the_pipe() {
        run(async {
            let dir = tempfile::tempdir().unwrap();
            let listener = Listener::bind(dir.path()).unwrap();
            let user = User::current().unwrap();
            assert!(user.text.starts_with("S-1-"), "{}", user.text);

            let mut owner = null_mut();
            let mut dacl = null_mut();
            let mut descriptor = null_mut();
            // SAFETY: the handle is open, and only the requested outputs are passed.
            let status = unsafe {
                GetSecurityInfo(
                    listener.current.as_raw_handle(),
                    SE_KERNEL_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut owner,
                    null_mut(),
                    &mut dacl,
                    null_mut(),
                    &mut descriptor,
                )
            };
            assert_eq!(status, ERROR_SUCCESS);
            let _descriptor = Local(descriptor);
            assert!(!dacl.is_null());

            let (mut control, mut revision) = (0, 0);
            let mut size = ACL_SIZE_INFORMATION::default();
            let mut ace = null_mut();
            // SAFETY: descriptor and DACL are valid, the outputs have the stated types.
            unsafe {
                assert_ne!(EqualSid(owner, user.sid()), 0);
                let ok = GetSecurityDescriptorControl(descriptor, &mut control, &mut revision);
                assert_ne!(ok, 0);
                let ok = GetAclInformation(
                    dacl,
                    (&raw mut size).cast(),
                    size_of_val(&size) as u32,
                    AclSizeInformation,
                );
                assert_ne!(ok, 0);
            }
            assert_ne!(control & SE_DACL_PROTECTED, 0, "{control:#x}");
            assert_eq!(size.AceCount, 1);
            // SAFETY: there is exactly one ACE, and an allow ACE holds its SID from `SidStart`.
            unsafe {
                assert_ne!(GetAce(dacl, 0, &mut ace), 0);
                let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                // ACCESS_ALLOWED_ACE_TYPE
                assert_eq!((*ace).Header.AceType, 0);
                let sid = (&raw mut (*ace).SidStart).cast();
                assert_ne!(EqualSid(sid, user.sid()), 0);
            }
        });
    }

    /// What a killed daemon leaves behind while one of its clients is still connected.
    #[test]
    fn bind_works_while_a_client_holds_an_instance_of_a_dropped_listener() {
        run(async {
            let dir = tempfile::tempdir().unwrap();
            let mut old = Listener::bind(dir.path()).unwrap();
            let _held = connect(dir.path()).await.unwrap();
            drop(old.accept().await.unwrap());
            drop(old);
            // Lets the dropped server end finish closing, as a dead process would have.
            tokio::time::sleep(Duration::from_millis(100)).await;

            let mut new = Listener::bind(dir.path()).unwrap();
            let mut client = connect(dir.path()).await.unwrap();
            let mut server = timeout(Duration::from_secs(10), new.accept())
                .await
                .expect("the client did not reach the new listener")
                .unwrap();
            client.write_all(b"x").await.unwrap();
            let mut byte = [0];
            server.read_exact(&mut byte).await.unwrap();
            assert_eq!(&byte, b"x");
        });
    }
}

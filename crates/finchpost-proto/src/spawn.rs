//! Starting `finchpostd`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The `finchpostd` next to the running program. Never one from `PATH`.
pub fn daemon_path() -> io::Result<PathBuf> {
    let name = format!("finchpostd{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe()?;
    // macOS names the symlink that a program was run through, but `finchpostd` is next to its
    // target. The fallback is for a binary replaced on Linux, whose name ends in " (deleted)".
    #[cfg(unix)]
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Ok(exe.with_file_name(name))
}

/// Starts a daemon for `dir`, cut loose from the terminal and the pipes of this process.
///
/// ponytail: on Unix the daemon still inherits descriptors above 2 that the caller left
/// inheritable, so `finchpost ping 3>&1 | cat` waits for the idle exit. Closing them takes
/// `unsafe`; do it if it ever bites.
pub(crate) fn spawn(daemon: &Path, dir: &Path) -> io::Result<Child> {
    let mut command = Command::new(daemon);
    command
        // Makes the daemon drop its std handles on Windows, see `clear_std_handles`.
        .arg("--background")
        .current_dir(dir)
        .env("FINCHPOST_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A Ctrl-C for the client must not reach the daemon.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
        command
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            // Or the daemon keeps the pipes of whoever reads our output open.
            .inherit_handles(false);
    }
    command.spawn().map_err(|e| {
        let message = format!("cannot start {}: {e}", daemon.display());
        io::Error::new(e.kind(), message)
    })
}

//! Unix socket transport, open to the current user only.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};

/// The two ends of a connection are different types on Windows.
pub type ServerStream = UnixStream;
pub type ClientStream = UnixStream;

/// Creates the data directory as 0700 if needed, and refuses one that others can reach.
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    let context = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", dir.display()));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(context)?;
    let metadata = fs::metadata(dir).map_err(context)?;
    let problem = if metadata.uid() != euid() {
        format!(
            "{} belongs to another user, set FINCHPOST_DIR to a directory of your own",
            dir.display()
        )
    } else if metadata.mode() & 0o077 != 0 {
        format!(
            "{0} is open to other users, fix it with: chmod 700 '{0}'",
            dir.display()
        )
    } else {
        return Ok(());
    };
    Err(io::Error::new(ErrorKind::PermissionDenied, problem))
}

pub struct Listener(UnixListener);

impl Listener {
    /// Removes a leftover socket first, so the caller must hold the daemon lock.
    /// Must be called inside a tokio runtime.
    pub fn bind(dir: &Path) -> io::Result<Listener> {
        remove_socket(dir)?;
        UnixListener::bind(socket_path(dir)?).map(Listener)
    }

    /// The next connection from the current user. Others are closed unanswered.
    pub async fn accept(&mut self) -> io::Result<ServerStream> {
        loop {
            let (stream, _) = self.0.accept().await?;
            if check_peer(&stream).is_ok() {
                return Ok(stream);
            }
        }
    }
}

/// Removes the socket, if there is one. The caller must hold the daemon lock.
pub fn remove_socket(dir: &Path) -> io::Result<()> {
    let path = socket_path(dir)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        ));
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Windows only.
pub fn clear_std_handles() {}

/// Prepares the data directory and connects to the daemon serving it.
pub async fn connect(dir: &Path) -> io::Result<ClientStream> {
    prepare_data_dir(dir)?;
    let stream = UnixStream::connect(socket_path(dir)?).await?;
    check_peer(&stream)?;
    Ok(stream)
}

fn socket_path(dir: &Path) -> io::Result<PathBuf> {
    let path = dir.join("finchpostd.sock");
    // Fails if the path does not fit into `sun_path`, about 104 bytes on macOS.
    if std::os::unix::net::SocketAddr::from_pathname(&path).is_err() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "socket path is too long, set FINCHPOST_DIR to a shorter directory: {}",
                path.display()
            ),
        ));
    }
    Ok(path)
}

fn check_peer(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() == euid() {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the other end of the socket belongs to another user",
        ))
    }
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

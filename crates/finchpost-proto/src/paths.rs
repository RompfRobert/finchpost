//! Where the data directory is.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

/// `FINCHPOST_DIR` if set, otherwise the platform's usual place (DESIGN §5). Always absolute.
pub fn data_dir() -> io::Result<PathBuf> {
    resolve(
        std::env::var_os("FINCHPOST_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::home_dir(),
        cfg!(target_os = "macos"),
    )
}

fn resolve(
    finchpost_dir: Option<OsString>,
    xdg_data_home: Option<OsString>,
    home: Option<PathBuf>,
    macos: bool,
) -> io::Result<PathBuf> {
    if let Some(dir) = finchpost_dir.filter(|dir| !dir.is_empty()) {
        return std::path::absolute(dir);
    }
    // The XDG spec says to ignore relative values.
    let xdg = xdg_data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    if let Some(xdg) = xdg.filter(|_| !macos) {
        return Ok(xdg.join("finchpost"));
    }
    let home = home.filter(|home| home.is_absolute()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no home directory, set FINCHPOST_DIR",
        )
    })?;
    Ok(home.join(if macos {
        "Library/Application Support/Finchpost"
    } else {
        ".local/share/finchpost"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn dir(finchpost: Option<&str>, xdg: Option<&str>, home: Option<&str>, macos: bool) -> PathBuf {
        resolve(
            finchpost.map(Into::into),
            xdg.map(Into::into),
            home.map(Into::into),
            macos,
        )
        .unwrap()
    }

    #[test]
    fn data_directory_resolution() {
        let home = Some("/home/a");
        assert_eq!(dir(Some("/x"), Some("/y"), home, false), Path::new("/x"));
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(dir(Some("rel"), None, None, false), cwd.join("rel"));

        let linux = Path::new("/home/a/.local/share/finchpost");
        assert_eq!(dir(None, None, home, false), linux);
        assert_eq!(dir(Some(""), Some(""), home, false), linux);
        assert_eq!(dir(None, Some("rel"), home, false), linux);
        assert_eq!(
            dir(None, Some("/y"), home, false),
            Path::new("/y/finchpost")
        );

        assert_eq!(
            dir(None, Some("/y"), home, true),
            Path::new("/home/a/Library/Application Support/Finchpost")
        );
        for bad in [None, Some(""), Some("rel")] {
            assert!(resolve(None, None, bad.map(Into::into), false).is_err());
        }
    }
}

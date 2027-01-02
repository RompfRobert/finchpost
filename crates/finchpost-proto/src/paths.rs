//! Where the data directory is.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

/// `FINCHPOST_DIR` if set, otherwise the platform's usual place (DESIGN §5). Always absolute.
pub fn data_dir() -> io::Result<PathBuf> {
    resolve(
        std::env::var_os("FINCHPOST_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("APPDATA"),
        std::env::home_dir(),
        std::env::consts::OS,
    )
}

/// Where the data directory is for a process that has neither `FINCHPOST_DIR` nor
/// `XDG_DATA_HOME`, as one started at login may not.
pub fn default_dir() -> io::Result<PathBuf> {
    resolve(
        None,
        None,
        std::env::var_os("APPDATA"),
        std::env::home_dir(),
        std::env::consts::OS,
    )
}

fn resolve(
    finchpost_dir: Option<OsString>,
    xdg_data_home: Option<OsString>,
    appdata: Option<OsString>,
    home: Option<PathBuf>,
    os: &str,
) -> io::Result<PathBuf> {
    if let Some(dir) = finchpost_dir.filter(|dir| !dir.is_empty()) {
        return std::path::absolute(dir);
    }
    // Relative values are ignored, as the XDG spec says.
    let absolute = |dir: Option<PathBuf>| dir.filter(|dir| dir.is_absolute());
    let missing = |what: &str| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no {what}, set FINCHPOST_DIR"),
        )
    };
    if os == "windows" {
        let appdata =
            absolute(appdata.map(PathBuf::from)).ok_or_else(|| missing("APPDATA directory"))?;
        return Ok(appdata.join("Finchpost"));
    }
    let macos = os == "macos";
    if let Some(xdg) = absolute(xdg_data_home.map(PathBuf::from)).filter(|_| !macos) {
        return Ok(xdg.join("finchpost"));
    }
    let home = absolute(home).ok_or_else(|| missing("home directory"))?;
    Ok(home.join(if macos {
        "Library/Application Support/Finchpost"
    } else {
        ".local/share/finchpost"
    }))
}

/// 64-bit FNV-1a over the UTF-16 units of a path, each as two bytes, low byte first. It is part of
/// the Windows pipe name, so it must never change, or a new client cannot find an old daemon.
/// Std's hasher gives no such promise.
#[cfg(any(windows, test))]
pub(crate) fn dir_hash(utf16: impl IntoIterator<Item = u16>) -> u64 {
    utf16
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// What makes a path absolute here.
    const ROOT: &str = if cfg!(windows) { "C:" } else { "" };

    fn abs(path: &str) -> String {
        format!("{ROOT}{path}")
    }

    fn dir(
        finchpost: Option<&str>,
        xdg: Option<&str>,
        appdata: Option<&str>,
        home: Option<&str>,
        os: &str,
    ) -> io::Result<PathBuf> {
        resolve(
            finchpost.map(Into::into),
            xdg.map(Into::into),
            appdata.map(Into::into),
            home.map(Into::into),
            os,
        )
    }

    #[test]
    fn data_directory_resolution() {
        let (x, y, roaming) = (abs("/x"), abs("/y"), abs("/roaming"));
        let (x, y, roaming) = (Some(x.as_str()), Some(y.as_str()), Some(roaming.as_str()));
        let home = abs("/home/a");
        let home = Some(home.as_str());
        let at = |path: &str| PathBuf::from(abs(path));
        for os in ["linux", "macos", "windows"] {
            assert_eq!(dir(x, y, roaming, home, os).unwrap(), at("/x"));
            let cwd = std::env::current_dir().unwrap();
            let relative = dir(Some("rel"), None, None, None, os).unwrap();
            assert_eq!(relative, cwd.join("rel"));
        }

        let linux = at("/home/a/.local/share/finchpost");
        let resolved = |finchpost, xdg| dir(finchpost, xdg, roaming, home, "linux").unwrap();
        assert_eq!(resolved(None, None), linux);
        assert_eq!(resolved(Some(""), Some("")), linux);
        assert_eq!(resolved(None, Some("rel")), linux);
        assert_eq!(resolved(None, y), at("/y/finchpost"));

        assert_eq!(
            dir(None, y, roaming, home, "macos").unwrap(),
            Path::new(&abs("/home/a/Library/Application Support/Finchpost"))
        );
        assert_eq!(
            dir(None, y, roaming, home, "windows").unwrap(),
            at("/roaming/Finchpost")
        );
        for bad in [None, Some(""), Some("rel")] {
            assert!(dir(None, None, roaming, bad, "linux").is_err());
            assert!(dir(None, None, bad, home, "windows").is_err());
        }
    }

    /// The Windows pipe name contains this, so the values must never change.
    #[test]
    fn dir_hash_is_stable() {
        let hash = |text: &str| dir_hash(text.encode_utf16());
        assert_eq!(hash(""), 0xcbf29ce484222325);
        assert_eq!(hash(r"C:\Users\a"), 0xb09f52d361fcb10f);
        assert_eq!(
            hash("\\\\?\\C:\\Users\\Bj\u{f6}rn\\\u{1f426}"),
            0xe7cb591abbb61af4
        );
    }
}

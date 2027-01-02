//! Starting `finchpostd` at login.
//!
//! The login item is a LaunchAgent (macOS), a systemd user unit (Linux) or a value under the
//! `Run` key (Windows). None of them restarts the daemon: that would fight retirement and exit
//! code 10. All three are built and tested on every system.

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use finchpost_proto::{Autostart, paths, spawn};
use tokio::task::spawn_blocking;

use crate::Daemon;

/// The key in the store's settings.
pub const SETTING: &str = "autostart";

const UNIT: &str = "finchpostd.service";
const PLIST: &str = "finchpostd.plist";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Finchpost";
/// The longest command line that Windows runs from the `Run` key.
const RUN_LIMIT: usize = 260;

/// Runs a program: whether it succeeded, and what it wrote to stderr.
type Run = Box<dyn Fn(&str, &[&str]) -> io::Result<(bool, String)> + Send>;

/// The login item of one system.
struct LoginItem {
    /// As in [`std::env::consts::OS`]. Anything but `macos` and `windows` has systemd.
    os: &'static str,
    /// What is started.
    exe: PathBuf,
    /// Where the file goes. Not used on Windows.
    folder: PathBuf,
    run: Run,
}

/// Turns the start at login on or off.
pub async fn set(daemon: Daemon, on: bool) -> Result<Autostart> {
    let item = LoginItem::here(&daemon.dir)?;
    // One piece of blocking work, so that a retiring daemon gives all of it time to finish.
    spawn_blocking(move || apply(&daemon, &item, on)).await?
}

/// One at a time, so that the item and the setting cannot end up saying different things. Blocks.
fn apply(daemon: &Daemon, item: &LoginItem, on: bool) -> Result<Autostart> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // The store is not held while a command runs: the sync needs it.
    let store = daemon.engine.store();
    let was = enabled(store.blocking_lock().setting(SETTING)?);
    change(item, on, was, || {
        let value = if on { "1" } else { "0" };
        store.blocking_lock().set_setting(SETTING, value)
    })?;
    daemon.state.send_modify(|state| state.stay = on);
    Ok(Autostart {
        enabled: on,
        item: item.place(),
    })
}

/// Whether the stored setting is on.
pub fn enabled(setting: Option<String>) -> bool {
    setting.as_deref() == Some("1")
}

/// Changes the login item, then saves the setting. If that fails, the item goes back to what the
/// setting still says.
fn change(item: &LoginItem, on: bool, was: bool, save: impl FnOnce() -> Result<()>) -> Result<()> {
    let set = |on| if on { item.enable() } else { item.disable() };
    set(on)?;
    let Err(err) = save() else { return Ok(()) };
    let err = err.context("the setting could not be saved");
    if on != was
        && let Err(undo) = set(was)
    {
        let state = if on { "in place" } else { "removed" };
        return Err(err.context(format!(
            "the login item at {} is left {state} ({undo:#}), run the command again",
            item.place()
        )));
    }
    Err(err)
}

/// A start at login gets no `FINCHPOST_DIR`, so it serves the default directory only.
fn check_default(dir: &Path, default: &Path) -> Result<()> {
    let same = matches!(
        (fs::canonicalize(dir), fs::canonicalize(default)),
        (Ok(dir), Ok(default)) if dir == default
    );
    ensure!(
        same,
        "start at login only works with the default data directory, {}, and this is {}: run it \
         without FINCHPOST_DIR or XDG_DATA_HOME",
        default.display(),
        dir.display()
    );
    Ok(())
}

/// A LaunchAgent. No `KeepAlive`.
fn plist(exe: &str) -> String {
    // `&` first, or it would escape the others again.
    let exe = exe
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>finchpostd</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>--background</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
</dict>
</plist>
"#
    )
}

/// A systemd user unit. No `Restart=`.
fn unit(exe: &str) -> Result<String> {
    ensure!(
        !exe.contains(['\'', '"', '\\']),
        "systemd cannot start {exe}: its path has a quote or a backslash"
    );
    // `%` starts a specifier. The `:` leaves `$` alone, also in the program's own path.
    let exe = exe.replace('%', "%%");
    // Exit code 10: a client was quicker, and its daemon serves.
    Ok(format!(
        r#"[Unit]
Description=Finchpost mail daemon

[Service]
ExecStart=:"{exe}" --background
SuccessExitStatus=10

[Install]
WantedBy=default.target
"#
    ))
}

/// The command line under the `Run` key. A Windows path has no `"`.
fn run_value(exe: &str) -> Result<String> {
    let value = format!(r#""{exe}" --background"#);
    ensure!(
        value.encode_utf16().count() <= RUN_LIMIT,
        "Windows starts no command line over {RUN_LIMIT} characters at login: {value}"
    );
    Ok(value)
}

impl LoginItem {
    /// For this system, if `dir` is the directory that a start at login would serve.
    fn here(dir: &Path) -> Result<LoginItem> {
        check_default(dir, &paths::default_dir()?)?;
        let os = std::env::consts::OS;
        let home = std::env::home_dir()
            .filter(|home| home.is_absolute())
            .context("no home directory")?;
        let folder = if os == "macos" {
            home.join("Library/LaunchAgents")
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|config| config.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user")
        };
        // ponytail: the resolved path, so a versioned install needs `enable` again after an update.
        let exe = spawn::daemon_path()?;
        Ok(LoginItem {
            os,
            exe,
            folder,
            run: Box::new(command),
        })
    }

    fn file(&self) -> PathBuf {
        self.folder
            .join(if self.os == "macos" { PLIST } else { UNIT })
    }

    /// Where it is, for people.
    fn place(&self) -> String {
        match self.os {
            "windows" => format!(r"{RUN_KEY}\{RUN_VALUE}"),
            _ => self.file().display().to_string(),
        }
    }

    /// Can be repeated.
    fn enable(&self) -> Result<()> {
        let exe = self
            .exe
            .to_str()
            .filter(|exe| !exe.chars().any(char::is_control))
            .with_context(|| format!("a login item cannot hold the path {:?}", self.exe))?;
        match self.os {
            "windows" => {
                let value = run_value(exe)?;
                let args = [
                    "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f",
                ];
                self.succeed("reg.exe", &args)
            }
            "macos" => write(&self.file(), &plist(exe)),
            _ => {
                let text = unit(exe)?;
                let file = self.file();
                let new = !file.exists();
                write(&file, &text)?;
                let enabled = self.succeed("systemctl", &["--user", "enable", UNIT]);
                // A unit that was there before stays: it may be enabled.
                if new && enabled.is_err() {
                    remove(&file)?;
                }
                enabled
            }
        }
    }

    /// Can be repeated.
    fn disable(&self) -> Result<()> {
        match self.os {
            "windows" => {
                let args = ["delete", RUN_KEY, "/v", RUN_VALUE, "/f"];
                let (deleted, said) = self.start("reg.exe", &args)?;
                // It also fails if there is no such value, which only `query` can tell apart.
                let query = ["query", RUN_KEY, "/v", RUN_VALUE];
                if !deleted && self.start("reg.exe", &query)?.0 {
                    bail!("reg.exe could not remove {}: {said}", self.place());
                }
                Ok(())
            }
            "macos" => remove(&self.file()),
            _ => {
                let file = self.file();
                if !file.exists() {
                    return Ok(());
                }
                self.succeed("systemctl", &["--user", "disable", UNIT])?;
                remove(&file)
            }
        }
    }

    fn start(&self, program: &str, args: &[&str]) -> Result<(bool, String)> {
        (self.run)(program, args).with_context(|| format!("cannot run {program}"))
    }

    fn succeed(&self, program: &str, args: &[&str]) -> Result<()> {
        let (succeeded, said) = self.start(program, args)?;
        ensure!(succeeded, "{program} failed: {said}");
        Ok(())
    }
}

/// Windows would run a `reg.exe` that lies next to `finchpostd` instead of its own.
fn resolve_program(program: &str, system_root: Option<OsString>) -> PathBuf {
    match system_root {
        Some(root) if program.ends_with(".exe") => Path::new(&root).join("System32").join(program),
        _ => program.into(),
    }
}

/// Runs the real program.
fn command(program: &str, args: &[&str]) -> io::Result<(bool, String)> {
    let mut command = Command::new(resolve_program(program, std::env::var_os("SystemRoot")));
    command.args(args).stdin(Stdio::null());
    // Or a console program started by a daemon that has none opens a window.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let out = command.output()?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Ok((out.status.success(), said))
}

/// The whole file or the old one, never half of it.
fn write(file: &Path, text: &str) -> Result<()> {
    let temp = file.with_extension("tmp");
    let written = || -> io::Result<()> {
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&temp, text)?;
        // launchd refuses a file that others may write to, whatever the umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o644))?;
        }
        fs::rename(&temp, file)
    };
    written().with_context(|| format!("cannot write {}", file.display()))
}

/// A file that is not there is removed already.
fn remove(file: &Path) -> Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", file.display()))
        }
        _ => Ok(()),
    }
}

// Nothing here may touch a real login item: temporary folders and fake commands only.
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;

    /// A login item in a temporary folder, with commands that are only written down.
    struct Fake {
        item: LoginItem,
        calls: Arc<Mutex<Vec<String>>>,
        /// Commands that start with one of these fail.
        failing: Arc<Mutex<Vec<&'static str>>>,
        tmp: TempDir,
    }

    fn fake(os: &'static str) -> Fake {
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let failing = Arc::new(Mutex::new(Vec::<&str>::new()));
        let (log, fail) = (calls.clone(), failing.clone());
        let item = LoginItem {
            os,
            exe: "/opt/finch post/finchpostd".into(),
            folder: tmp.path().join("items"),
            run: Box::new(move |program, args| {
                let line = format!("{program} {}", args.join(" "));
                let failed = fail.lock().unwrap().iter().any(|f| line.starts_with(f));
                log.lock().unwrap().push(line);
                Ok((
                    !failed,
                    if failed {
                        "denied".into()
                    } else {
                        String::new()
                    },
                ))
            }),
        };
        Fake {
            item,
            calls,
            failing,
            tmp,
        }
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }

        fn fail(&self, prefixes: &[&'static str]) {
            *self.failing.lock().unwrap() = prefixes.to_vec();
        }

        fn text(&self) -> Option<String> {
            fs::read_to_string(self.item.file()).ok()
        }
    }

    #[test]
    fn the_plist_starts_the_daemon_once_and_escapes_its_path() {
        let text = plist("/a <b> & c/finchpostd");
        assert!(
            text.contains("<string>/a &lt;b&gt; &amp; c/finchpostd</string>"),
            "{text}"
        );
        assert!(text.contains("<string>--background</string>"), "{text}");
        assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"), "{text}");
        assert!(!text.contains("KeepAlive"), "{text}");
    }

    /// What macOS itself reads from it.
    #[cfg(target_os = "macos")]
    #[test]
    fn plutil_reads_back_the_path() {
        let exe = "/Users/a b/<&amp;>\"'$HOME %h ]]>/finchpostd";
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("item.plist");
        fs::write(&file, plist(exe)).unwrap();
        let read = |key: &str| {
            let out = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(&file)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(read("ProgramArguments.0"), format!("{exe}\n"));
        assert_eq!(read("ProgramArguments.1"), "--background\n");
    }

    #[test]
    fn the_unit_takes_the_path_as_it_is() {
        // Checked against `systemd-analyze verify` of systemd 257: with `:`, `$` stays as it is.
        let text = unit("/home/a b/100% $HOME ${x};#/finchpostd").unwrap();
        let exec = r#"ExecStart=:"/home/a b/100%% $HOME ${x};#/finchpostd" --background"#;
        assert!(text.contains(exec), "{text}");
        assert!(text.contains("WantedBy=default.target"), "{text}");
        assert!(!text.contains("Restart"), "{text}");
        // systemd runs no program with these in its path.
        for bad in ["/a'b/x", "/a\"b/x", "/a\\b/x"] {
            assert!(unit(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_run_value_quotes_the_path_and_fits() {
        let value = run_value(r"C:\Program Files\%x%\finchpostd.exe").unwrap();
        assert_eq!(
            value,
            r#""C:\Program Files\%x%\finchpostd.exe" --background"#
        );
        let path = |units: usize| "x".repeat(units - r#""" --background"#.len());
        assert_eq!(run_value(&path(RUN_LIMIT)).unwrap().len(), RUN_LIMIT);
        assert!(run_value(&path(RUN_LIMIT + 1)).is_err());
    }

    #[test]
    fn a_launch_agent_is_one_file_and_no_command() {
        let fake = fake("macos");
        for _ in 0..2 {
            fake.item.enable().unwrap();
            assert_eq!(fake.text().unwrap(), plist("/opt/finch post/finchpostd"));
        }
        assert_eq!(fs::read_dir(&fake.item.folder).unwrap().count(), 1);
        assert!(fake.item.place().ends_with(PLIST));
        for _ in 0..2 {
            fake.item.disable().unwrap();
            assert_eq!(fake.text(), None);
        }
        assert_eq!(fake.calls(), [""; 0]);
    }

    #[test]
    fn a_systemd_unit_is_written_enabled_disabled_and_removed() {
        let fake = fake("linux");
        for _ in 0..2 {
            fake.item.enable().unwrap();
            assert_eq!(
                fake.text().unwrap(),
                unit("/opt/finch post/finchpostd").unwrap()
            );
            // Without `--now`: the daemon that is asked must go on.
            assert_eq!(fake.calls(), ["systemctl --user enable finchpostd.service"]);
        }
        fake.item.disable().unwrap();
        assert_eq!(
            fake.calls(),
            ["systemctl --user disable finchpostd.service"]
        );
        assert_eq!(fake.text(), None);
        fake.item.disable().unwrap();
        assert_eq!(fake.calls(), [""; 0]);
    }

    #[test]
    fn a_failed_systemctl_leaves_what_was_there() {
        let fake = fake("linux");
        fake.fail(&["systemctl"]);
        let error = fake.item.enable().unwrap_err();
        assert!(format!("{error:#}").contains("denied"), "{error:#}");
        assert_eq!(fake.text(), None);

        fake.fail(&[]);
        fake.item.enable().unwrap();
        fake.fail(&["systemctl"]);
        assert!(fake.item.enable().is_err());
        assert!(
            fake.text().is_some(),
            "a failed repeat removed a working item"
        );
        assert!(fake.item.disable().is_err());
        assert!(fake.text().is_some());
    }

    #[test]
    fn the_run_key_is_changed_with_reg() {
        let fake = fake("windows");
        fake.item.enable().unwrap();
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let value = r#""/opt/finch post/finchpostd" --background"#;
        assert_eq!(
            fake.calls(),
            [format!(
                "reg.exe add {key} /v Finchpost /t REG_SZ /d {value} /f"
            )]
        );
        assert_eq!(fake.item.place(), format!(r"{key}\Finchpost"));
        fake.item.disable().unwrap();
        assert_eq!(
            fake.calls(),
            [format!("reg.exe delete {key} /v Finchpost /f")]
        );
        assert!(!fake.item.folder.exists());

        // Not there: `delete` fails, and so does `query`.
        fake.fail(&["reg.exe"]);
        assert!(fake.item.enable().is_err());
        fake.item.disable().unwrap();
        // Still there.
        fake.fail(&["reg.exe delete"]);
        let error = fake.item.disable().unwrap_err();
        assert!(format!("{error:#}").contains("denied"), "{error:#}");
    }

    #[test]
    fn a_windows_tool_comes_from_the_system_folder() {
        let reg = resolve_program("reg.exe", Some("root".into()));
        assert_eq!(reg, Path::new("root").join("System32").join("reg.exe"));
        let systemctl = resolve_program("systemctl", Some("root".into()));
        assert_eq!(systemctl, Path::new("systemctl"));
    }

    #[test]
    fn a_path_with_a_control_character_is_refused() {
        for os in ["macos", "linux", "windows"] {
            let mut fake = fake(os);
            fake.item.exe = "/a\nExecStartPre=/bin/false/finchpostd".into();
            assert!(fake.item.enable().is_err(), "{os}");
            assert_eq!(fake.calls(), [""; 0]);
            assert_eq!(fake.text(), None);
        }
    }

    #[test]
    fn only_the_default_data_directory_can_start_at_login() {
        let tmp = tempfile::tempdir().unwrap();
        let (default, other) = (tmp.path().join("default"), tmp.path().join("other"));
        fs::create_dir(&default).unwrap();
        fs::create_dir(&other).unwrap();
        check_default(&default, &default).unwrap();
        // Spelled another way.
        check_default(&other.join("..").join("default"), &default).unwrap();
        let error = check_default(&other, &default).unwrap_err().to_string();
        assert!(error.contains("FINCHPOST_DIR"), "{error}");
        // A default that is not there is not this one.
        assert!(check_default(&other, &tmp.path().join("none")).is_err());
        // Makes no item, so this is safe to run.
        assert!(LoginItem::here(tmp.path()).is_err());
    }

    #[test]
    fn a_setting_that_cannot_be_saved_puts_the_item_back() {
        let fake = fake("macos");
        let refused = || -> Result<()> { bail!("disk full") };
        assert!(change(&fake.item, true, false, refused).is_err());
        assert_eq!(fake.text(), None);
        // It was on: the item stays.
        assert!(change(&fake.item, true, true, refused).is_err());
        assert!(fake.text().is_some());
        assert!(change(&fake.item, false, true, refused).is_err());
        assert!(fake.text().is_some());

        let stuck = fake_linux_without_disable();
        let error = change(&stuck.item, true, false, refused).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("disk full"), "{error}");
        assert!(error.contains(&stuck.item.place()), "what is left: {error}");
    }

    fn fake_linux_without_disable() -> Fake {
        let fake = fake("linux");
        fake.fail(&["systemctl --user disable"]);
        fake
    }

    #[test]
    fn the_setting_and_the_daemon_follow_the_item() {
        let fake = fake("macos");
        let (state, changes) = tokio::sync::watch::channel(crate::State::default());
        let daemon = Daemon::new(&fake.tmp.path().join("data"), state).unwrap();
        let setting = || {
            let store = daemon.engine.store().try_lock().unwrap();
            store.setting(SETTING).unwrap()
        };
        for on in [true, true, false, false] {
            let done = apply(&daemon, &fake.item, on).unwrap();
            assert_eq!(done.enabled, on);
            assert_eq!(done.item, fake.item.place());
            assert_eq!(fake.text().is_some(), on);
            assert_eq!(setting().as_deref(), Some(if on { "1" } else { "0" }));
            assert_eq!(changes.borrow().stay, on);
        }
        // A new daemon reads it.
        apply(&daemon, &fake.item, true).unwrap();
        let (state, changes) = tokio::sync::watch::channel(crate::State::default());
        let next = Daemon::new(&fake.tmp.path().join("data"), state).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(next.restore())
            .unwrap();
        assert!(changes.borrow().stay);
    }
}

//! Every feature of Finchpost, defined once.
//!
//! [`AnyAction`] lists them. The CLI gets its subcommands from it, the daemon its dispatch.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{rpc, text};

/// Implements [`trait@Action`] for a struct. Its doc comment is the help text (first paragraph).
///
/// `name`, `tier` and `output` are required, `human_only` is a flag. The name is `word` or
/// `group_verb`: `account_add` is the JSON-RPC method, and `finchpost account add` in the CLI.
///
/// One field may be `#[action(secret)]`. It is a [`Secret`] that the CLI asks for instead of
/// taking it as an argument, so it needs `#[arg(skip)]` too.
pub use finchpost_macros::Action;

/// A password or token. `Debug` shows nothing of it, and on the wire it is a plain string.
// No `FromStr` or `From<String>`: clap would then accept it as an argument.
#[derive(Default, Serialize, Deserialize)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Secret {
        Secret(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// What a caller must be allowed to do to run an action (DESIGN §8). Not enforced yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Read,
    Organize,
    Draft,
    Send,
    Admin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionMeta {
    /// The JSON-RPC method: `word`, or `group_verb` for the CLI's `group verb`.
    pub name: &'static str,
    /// The help text.
    pub about: &'static str,
    pub tier: Tier,
    /// Never offered through MCP.
    pub human_only: bool,
    /// The [`Secret`] field, which is not a CLI argument.
    pub secret: Option<&'static str>,
}

/// One feature. Derive it, then list it in [`AnyAction`].
///
/// A complete action:
///
/// ```
/// use finchpost_proto::{Action, Pong};
/// use serde::{Deserialize, Serialize};
///
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct A {}
/// ```
///
/// `name`, `tier` and `output` are required:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", output = Pong)]
/// struct A {}
/// ```
///
/// A key cannot be repeated:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", tier = "read", output = Pong)]
/// struct A {}
/// ```
///
/// Nor invented:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong, hidden)]
/// struct A {}
/// ```
///
/// The tier is one of DESIGN §8:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "root", output = Pong)]
/// struct A {}
/// ```
///
/// A grouped action, with a password that is never on the command line:
///
/// ```
/// use finchpost_proto::{Action, Pong, Secret};
/// use serde::{Deserialize, Serialize};
///
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a_b", tier = "admin", output = Pong)]
/// struct A {
///     #[action(secret)]
///     #[arg(skip)]
///     password: Secret,
/// }
/// ```
///
/// A secret field must be a [`Secret`]:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "admin", output = Pong)]
/// struct A {
///     #[action(secret)]
///     #[arg(skip)]
///     password: String,
/// }
/// ```
///
/// A name is `word` or `group_verb`, and `hello` belongs to the transport:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a.b", tier = "read", output = Pong)]
/// struct A {}
/// ```
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "hello", tier = "read", output = Pong)]
/// struct A {}
/// ```
///
/// The doc comment is required:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct A {}
/// ```
///
/// Only structs, without generics:
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// enum A {}
/// ```
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct A<const N: usize> {}
/// ```
pub trait Action: Serialize + DeserializeOwned + clap::Args {
    const META: ActionMeta;
    /// What the daemon answers. `Display` is what the CLI prints without `--json`.
    type Output: Serialize + DeserializeOwned + fmt::Display;

    /// The field named by `META.secret`.
    fn secret_mut(&mut self) -> Option<&mut Secret> {
        None
    }
}

/// Turns a list of actions into an enum with one variant each, which is a registry:
///
/// - `ALL`: the metadata, in list order.
/// - `mcp_actions()`: the metadata for MCP.
/// - `decode(method, params)`: a request, as the daemon reads it. The error is the JSON-RPC code
///   and message.
/// - `request()`: the method and params, as a client sends them.
/// - `secret_mut()`: the secret a client has to fill in before that, with its field name.
/// - `render(result, json)`: the daemon's answer, as the CLI prints it.
/// - `clap::Subcommand`: the CLI subcommands, `group_verb` nested as `group verb`.
///
/// Names are unique, and no group has the name of an action:
///
/// ```
/// # use finchpost_proto::{Action, Pong, actions};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct A {}
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "b", tier = "read", output = Pong)]
/// struct B {}
/// actions! { enum Registry { A, B } }
/// ```
///
/// ```compile_fail
/// # use finchpost_proto::{Action, Pong, actions};
/// # use serde::{Deserialize, Serialize};
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct A {}
/// /// Help.
/// #[derive(Action, clap::Args, Serialize, Deserialize)]
/// #[action(name = "a", tier = "read", output = Pong)]
/// struct B {}
/// actions! { enum Registry { A, B } }
/// ```
#[macro_export]
macro_rules! actions {
    ($vis:vis enum $registry:ident { $($action:ident),+ $(,)? }) => {
        $vis enum $registry {
            $($action($action)),+
        }

        const _: () = $crate::actions::check_names(&$registry::ALL);

        impl $registry {
            $vis const ALL: [$crate::ActionMeta; [$(stringify!($action)),+].len()] =
                [$(<$action as $crate::Action>::META),+];

            /// The only list the MCP server may build its tools from: human-only actions are
            /// not in it.
            ///
            /// This is not an access control. Another process of the same user can still call
            /// the daemon or the CLI directly. That is on purpose: the CLI acts as the user (DESIGN §8).
            $vis fn mcp_actions() -> impl Iterator<Item = $crate::ActionMeta> {
                Self::ALL.into_iter().filter(|meta| !meta.human_only)
            }

            $vis fn decode(
                method: &str,
                params: $crate::serde_json::Value,
            ) -> ::std::result::Result<Self, (i64, String)> {
                $(
                    if method == <$action as $crate::Action>::META.name {
                        return $crate::actions::decode(params).map(Self::$action);
                    }
                )+
                Err(($crate::rpc::METHOD_NOT_FOUND, "unknown method".into()))
            }

            $vis fn request(
                &self,
            ) -> $crate::serde_json::Result<(&'static str, $crate::serde_json::Value)> {
                match self {
                    $(Self::$action(action) => $crate::actions::request(action)),+
                }
            }

            $vis fn secret_mut(
                &mut self,
            ) -> ::std::option::Option<(&'static str, &mut $crate::Secret)> {
                match self {
                    $(Self::$action(action) => {
                        let name = <$action as $crate::Action>::META.secret?;
                        $crate::Action::secret_mut(action).map(|secret| (name, secret))
                    }),+
                }
            }

            $vis fn render(
                &self,
                result: $crate::serde_json::Value,
                json: bool,
            ) -> $crate::serde_json::Result<String> {
                match self {
                    $(Self::$action(_) => $crate::actions::render::<$action>(result, json)),+
                }
            }
        }

        impl $crate::clap::Subcommand for $registry {
            fn augment_subcommands(command: $crate::clap::Command) -> $crate::clap::Command {
                $(let command = $crate::actions::add_subcommand::<$action>(command);)+
                command
            }

            fn augment_subcommands_for_update(
                command: $crate::clap::Command,
            ) -> $crate::clap::Command {
                Self::augment_subcommands(command)
            }

            fn has_subcommand(name: &str) -> bool {
                Self::ALL
                    .iter()
                    .any(|meta| meta.name.split('_').next() == Some(name))
            }
        }

        impl $crate::clap::FromArgMatches for $registry {
            fn from_arg_matches(
                matches: &$crate::clap::ArgMatches,
            ) -> ::std::result::Result<Self, $crate::clap::Error> {
                $(
                    if let Some(matches) =
                        $crate::actions::matched(<$action as $crate::Action>::META.name, matches)
                    {
                        return <$action as $crate::clap::FromArgMatches>::from_arg_matches(matches)
                            .map(Self::$action);
                    }
                )+
                Err($crate::clap::Error::new(
                    $crate::clap::error::ErrorKind::InvalidSubcommand,
                ))
            }

            fn update_from_arg_matches(
                &mut self,
                matches: &$crate::clap::ArgMatches,
            ) -> ::std::result::Result<(), $crate::clap::Error> {
                *self = Self::from_arg_matches(matches)?;
                Ok(())
            }
        }
    };
}

// What `actions!` expands to calls these.

/// Fails the build on a name that is listed twice, that the transport or clap already use, or
/// that is also a group.
#[doc(hidden)]
pub const fn check_names(actions: &[ActionMeta]) {
    const fn same(a: &str, b: &str) -> bool {
        let (a, b) = (a.as_bytes(), b.as_bytes());
        let mut i = 0;
        while i < a.len() && i < b.len() && a[i] == b[i] {
            i += 1;
        }
        i == a.len() && i == b.len()
    }
    const fn in_group(name: &str, group: &str) -> bool {
        name.len() > group.len()
            && name.as_bytes()[group.len()] == b'_'
            && same(name.split_at(group.len()).0, group)
    }
    const fn is_help_verb(name: &str) -> bool {
        name.len() >= 5 && same(name.split_at(name.len() - 5).1, "_help")
    }
    let mut i = 0;
    while i < actions.len() {
        let name = actions[i].name;
        // The derive refuses these too, but `Action` can be implemented by hand.
        assert!(
            !same(name, "hello")
                && !same(name, "help")
                && !in_group(name, "help")
                && !is_help_verb(name),
            "reserved action name"
        );
        let mut j = i + 1;
        while j < actions.len() {
            let other = actions[j].name;
            assert!(!same(name, other), "duplicate action name");
            assert!(
                !in_group(name, other) && !in_group(other, name),
                "a group has the name of an action"
            );
            j += 1;
        }
        i += 1;
    }
}

/// Params that are absent or null count as `{}`.
#[doc(hidden)]
pub fn decode<A: Action>(params: Value) -> Result<A, (i64, String)> {
    let invalid = |message| (rpc::INVALID_PARAMS, message);
    let params = match params {
        Value::Null => Value::Object(Map::new()),
        // Serde would also fill the fields from an array.
        params if params.is_object() => params,
        _ => return Err(invalid("params must be an object".into())),
    };
    serde_json::from_value(params).map_err(|e| {
        invalid(match A::META.secret {
            // serde repeats a value it did not expect, which may be the secret.
            Some(_) => "invalid params, details withheld as this action takes a secret".into(),
            None => e.to_string(),
        })
    })
}

#[doc(hidden)]
pub fn request<A: Action>(action: &A) -> serde_json::Result<(&'static str, Value)> {
    Ok((A::META.name, serde_json::to_value(action)?))
}

#[doc(hidden)]
pub fn render<A: Action>(result: Value, json: bool) -> serde_json::Result<String> {
    let output: A::Output = serde_json::from_value(result)?;
    if json {
        Ok(text::json(&serde_json::to_string(&output)?))
    } else {
        Ok(output.to_string())
    }
}

#[doc(hidden)]
pub fn add_subcommand<A: Action>(command: clap::Command) -> clap::Command {
    let name = A::META.name;
    let (group, verb) = match name.split_once('_') {
        Some((group, verb)) => (Some(group), verb),
        None => (None, name),
    };
    // Set afterwards: clap's derive takes the same from the doc comment, with its own rules.
    let leaf = A::augment_args(clap::Command::new(verb))
        .about(A::META.about)
        .long_about(None);
    let Some(group) = group else {
        return command.subcommand(leaf);
    };
    let command = if command.find_subcommand(group).is_some() {
        command
    } else {
        command.subcommand(
            clap::Command::new(group)
                .about(format!("{group} commands"))
                .subcommand_required(true)
                .arg_required_else_help(true),
        )
    };
    command.mut_subcommand(group, |group| group.subcommand(leaf))
}

/// The arguments of the action `name`, if that is the one on the command line.
#[doc(hidden)]
pub fn matched<'a>(name: &str, mut matches: &'a clap::ArgMatches) -> Option<&'a clap::ArgMatches> {
    for word in name.split('_') {
        let (found, below) = matches.subcommand()?;
        if found != word {
            return None;
        }
        matches = below;
    }
    Some(matches)
}

/// Check that the daemon is running.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "ping", tier = "read", output = Pong)]
pub struct Ping {}

/// Result of [`Ping`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Pong {
    pub pid: u32,
    pub version: String,
}

impl fmt::Display for Pong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "finchpostd {} (pid {})", self.version, self.pid)
    }
}

/// Add the mail account, or change how to log in to it.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "account_add", tier = "admin", output = AccountAdded, human_only)]
pub struct AccountAdd {
    /// The mail address
    pub address: String,
    /// The IMAP server
    #[arg(long)]
    pub host: String,
    /// The IMAP port
    #[arg(long, default_value_t = 993)]
    pub port: u16,
    /// The login name, if it is not the address
    #[arg(long)]
    pub user: Option<String>,
    /// How to encrypt the connection; plain only reaches this computer
    #[arg(long, default_value = "tls", value_parser = ["tls", "starttls", "plain"])]
    pub security: String,
    #[action(secret)]
    #[arg(skip)]
    pub password: Secret,
}

/// Result of [`AccountAdd`].
#[derive(Debug, Serialize, Deserialize)]
pub struct AccountAdded {
    pub address: String,
    /// The account was there already.
    pub updated: bool,
}

impl fmt::Display for AccountAdded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = text::line(&self.address);
        if self.updated {
            write!(f, "account {address} updated")
        } else {
            write!(
                f,
                "account {address} added, run `finchpost sync` to download its mail"
            )
        }
    }
}

/// Download new mail and wait until that is done.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "sync", tier = "read", output = Synced)]
pub struct SyncMail {}

/// Result of [`SyncMail`]. A sync with errors is a failed action instead.
#[derive(Debug, Serialize, Deserialize)]
pub struct Synced {
    pub folders: usize,
    /// Messages downloaded, counting each folder they are in.
    pub downloaded: usize,
}

impl fmt::Display for Synced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Synced {
            folders,
            downloaded,
        } = self;
        write!(f, "synced {folders} folders, {downloaded} new messages")
    }
}

/// Show the account, its mail and how the last sync went.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "status", tier = "read", output = Status)]
pub struct GetStatus {}

/// Result of [`GetStatus`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    /// `None` before `account add`.
    pub account: Option<AccountStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccountStatus {
    pub address: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub security: String,
    /// Messages that a folder lists, each counted once.
    pub messages: u32,
    /// Listed by the server and not downloaded yet, counting each folder.
    pub pending: u32,
    /// Given up on, counting each folder.
    pub skipped: u32,
    /// Unix seconds of the last sync without errors.
    pub last_sync: Option<i64>,
    /// Why the latest sync failed, if it did.
    pub last_error: Option<String>,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(account) = &self.account else {
            return f.write_str(
                "no account yet, add one with `finchpost account add <address> --host <host>`",
            );
        };
        writeln!(f, "account: {}", text::line(&account.address))?;
        writeln!(
            f,
            "server: {} at {}:{} ({})",
            text::line(&account.user),
            text::line(&account.host),
            account.port,
            text::line(&account.security)
        )?;
        writeln!(f, "messages: {}", account.messages)?;
        writeln!(f, "pending: {}", account.pending)?;
        writeln!(f, "skipped: {}", account.skipped)?;
        let synced = account.last_sync.and_then(local_time);
        write!(f, "last sync: {}", synced.as_deref().unwrap_or("never"))?;
        if let Some(error) = &account.last_error {
            write!(f, "\nlast error: {}", text::line(error))?;
        }
        Ok(())
    }
}

/// Unix seconds as the date and time here. `None` if no calendar has them.
fn local_time(at: i64) -> Option<String> {
    let at = chrono::DateTime::from_timestamp(at, 0)?.with_timezone(&chrono::Local);
    Some(at.format("%Y-%m-%d %H:%M").to_string())
}

/// A field of a mail on one line, safe to print, or `empty` if nothing is left of it.
fn field(text: &str, empty: &str) -> String {
    let line = text::line(text);
    if line.trim().is_empty() {
        empty.into()
    } else {
        line
    }
}

/// The part of a message's id that output shows.
fn short(id: &str) -> String {
    field(id, "").chars().take(8).collect()
}

const NO_DATE: &str = "(no date)";
const NO_SENDER: &str = "(no sender)";
const NO_SUBJECT: &str = "(no subject)";

/// Most messages in one `ls` or `thread`.
pub const MAX_LIST: u32 = 1000;

/// List the messages of a folder, newest first.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "ls", tier = "read", output = Listing)]
pub struct ListMail {
    /// The folder
    #[arg(long, default_value = "INBOX")]
    pub folder: String,
    /// Only unread messages
    #[arg(long)]
    pub unread: bool,
    /// How many at most, up to 1000
    #[arg(long, default_value_t = 50,
          value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_LIST)))]
    pub limit: u32,
}

/// One message in a list.
#[derive(Debug, Serialize, Deserialize)]
pub struct Summary {
    /// The whole id. Any unique start of 4 characters or more names the message.
    pub id: String,
    /// Unix seconds, as the sender wrote it.
    pub date: Option<i64>,
    pub from: String,
    pub subject: String,
    pub unread: bool,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {:16}  {:30}  {}",
            short(&self.id),
            if self.unread { '*' } else { ' ' },
            self.date.and_then(local_time).as_deref().unwrap_or(NO_DATE),
            field(&self.from, NO_SENDER)
                .chars()
                .take(30)
                .collect::<String>(),
            field(&self.subject, NO_SUBJECT),
        )
    }
}

/// One line for each.
fn rows(f: &mut fmt::Formatter<'_>, messages: &[Summary]) -> fmt::Result {
    for (n, message) in messages.iter().enumerate() {
        if n > 0 {
            f.write_str("\n")?;
        }
        fmt::Display::fmt(message, f)?;
    }
    Ok(())
}

/// Result of [`ListMail`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Listing {
    pub folder: String,
    pub messages: Vec<Summary>,
    /// Fewer than asked for, because the reply would be too large.
    pub truncated: bool,
}

impl fmt::Display for Listing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.messages.is_empty() {
            return write!(f, "no messages to show in {}", text::line(&self.folder));
        }
        rows(f, &self.messages)?;
        if self.truncated {
            f.write_str("\n(cut: the rest would make the reply too large)")?;
        }
        Ok(())
    }
}

/// Show a message: its headers, attachments and text.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "read", tier = "read", output = Mail)]
pub struct ReadMail {
    /// The message id, or 4 or more characters from its start
    pub id: String,
    /// Only the header block, as it was written
    #[arg(long, conflicts_with = "html")]
    pub headers: bool,
    /// Only the HTML body, as it was written
    #[arg(long)]
    pub html: bool,
}

/// Result of [`ReadMail`]. One of `text`, `html` and `headers` is there. All of it is what the
/// sender wrote, and so untrusted.
#[derive(Debug, Serialize, Deserialize)]
pub struct Mail {
    pub id: String,
    pub date: Option<i64>,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub attachments: Vec<AttachmentInfo>,
    /// Attachments there was no room for.
    pub attachments_left_out: usize,
    pub text: Option<String>,
    pub html: Option<String>,
    pub headers: Option<String>,
    /// The body or header block is longer than what is here.
    pub truncated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AttachmentInfo {
    pub name: Option<String>,
    /// `type/subtype`, as the sender declared it.
    pub content_type: String,
    /// Bytes after transfer decoding.
    pub size: u64,
}

impl fmt::Display for Mail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(raw) = self.headers.as_ref().or(self.html.as_ref()) {
            f.write_str(text::body(raw).trim_end())?;
        } else {
            writeln!(f, "id: {}", short(&self.id))?;
            let date = self.date.and_then(local_time);
            writeln!(f, "date: {}", date.as_deref().unwrap_or(NO_DATE))?;
            writeln!(f, "from: {}", field(&self.from, NO_SENDER))?;
            for (name, value) in [("to", &self.to), ("cc", &self.cc)] {
                let value = text::line(value);
                if !value.is_empty() {
                    writeln!(f, "{name}: {value}")?;
                }
            }
            writeln!(f, "subject: {}", field(&self.subject, NO_SUBJECT))?;
            // Above the body, which can then not pass its own lines off as these.
            for attachment in &self.attachments {
                writeln!(
                    f,
                    "attachment: {} ({}, {} bytes)",
                    field(attachment.name.as_deref().unwrap_or_default(), "(no name)"),
                    text::line(&attachment.content_type),
                    attachment.size
                )?;
            }
            if self.attachments_left_out > 0 {
                writeln!(f, "and {} more attachments", self.attachments_left_out)?;
            }
            let body = text::body(self.text.as_deref().unwrap_or_default());
            write!(f, "\n{}", body.trim_end())?;
        }
        if self.truncated {
            f.write_str("\n(cut: the message is longer than what is shown)")?;
        }
        Ok(())
    }
}

/// Show the messages of a conversation, oldest first.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "thread", tier = "read", output = Conversation)]
pub struct ShowThread {
    /// The id of any message in it, or 4 or more characters from its start
    pub id: String,
}

/// Result of [`ShowThread`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Conversation {
    pub messages: Vec<Summary>,
    /// The conversation is longer: the oldest are left out, but not the one asked for.
    pub truncated: bool,
}

impl fmt::Display for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.truncated {
            f.write_str("(cut: older messages of this conversation are left out)\n")?;
        }
        rows(f, &self.messages)
    }
}

/// Start finchpostd at login and keep it running.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "autostart_enable", tier = "admin", output = Autostart)]
pub struct AutostartEnable {}

/// Stop starting finchpostd at login, and let it exit when unused.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "autostart_disable", tier = "admin", output = Autostart)]
pub struct AutostartDisable {}

/// Result of [`AutostartEnable`] and [`AutostartDisable`].
#[derive(Debug, Serialize, Deserialize)]
pub struct Autostart {
    pub enabled: bool,
    /// Where the login item is, or was.
    pub item: String,
}

impl fmt::Display for Autostart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let item = text::line(&self.item);
        if self.enabled {
            write!(
                f,
                "finchpostd now starts at login and keeps running ({item})"
            )
        } else {
            write!(
                f,
                "finchpostd no longer starts at login and exits when unused (removed {item})"
            )
        }
    }
}

crate::actions! {
    pub enum AnyAction {
        Ping, AccountAdd, SyncMail, GetStatus, ListMail, ReadMail, ShowThread, AutostartEnable,
        AutostartDisable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "x\u{1b}]0;title\u{7}\r\ny\u{202e}";
    const CLEAN: &str = "x]0;titley";

    fn status(last_sync: Option<i64>, last_error: Option<&str>) -> Status {
        Status {
            account: Some(AccountStatus {
                address: HOSTILE.into(),
                host: HOSTILE.into(),
                port: 993,
                user: HOSTILE.into(),
                security: "tls".into(),
                messages: 3,
                pending: 2,
                skipped: 1,
                last_sync,
                last_error: last_error.map(Into::into),
            }),
        }
    }

    #[test]
    fn server_text_is_safe_to_print_and_exact_as_json() {
        let shown = status(Some(0), Some(HOSTILE)).to_string();
        assert!(
            !shown.replace('\n', "").chars().any(char::is_control),
            "{shown:?}"
        );
        assert!(!shown.contains('\u{202e}'), "{shown:?}");
        assert_eq!(shown.matches(CLEAN).count(), 4, "{shown:?}");
        let json = serde_json::to_value(status(None, Some(HOSTILE))).unwrap();
        assert_eq!(json["account"]["last_error"], HOSTILE);

        let added = AccountAdded {
            address: HOSTILE.into(),
            updated: false,
        };
        assert!(added.to_string().contains(CLEAN), "{added}");
    }

    #[test]
    fn empty_mail_fields_get_a_placeholder_and_cuts_are_said() {
        let row = Summary {
            id: "0123456789abcdef".into(),
            date: Some(i64::MAX),
            // Nothing is left of it once it is safe.
            from: "\u{1b}\u{202e} ".into(),
            subject: String::new(),
            unread: true,
        };
        let shown = row.to_string();
        for part in ["01234567 * ", "(no date)", "(no sender)", "(no subject)"] {
            assert!(shown.contains(part), "{part:?} in {shown:?}");
        }
        let listing = Listing {
            folder: HOSTILE.into(),
            messages: vec![],
            truncated: false,
        };
        assert_eq!(
            listing.to_string(),
            format!("no messages to show in {CLEAN}")
        );
        let thread = Conversation {
            messages: vec![row],
            truncated: true,
        };
        assert!(thread.to_string().starts_with("(cut"), "{thread}");
        let mut mail = Mail {
            id: "ab".into(),
            date: None,
            from: String::new(),
            to: String::new(),
            cc: HOSTILE.into(),
            subject: String::new(),
            attachments: vec![AttachmentInfo {
                name: None,
                content_type: HOSTILE.into(),
                size: 1,
            }],
            attachments_left_out: 2,
            text: Some("body\n".into()),
            html: None,
            headers: None,
            truncated: true,
        };
        assert_eq!(
            mail.to_string(),
            format!(
                "id: ab\ndate: (no date)\nfrom: (no sender)\ncc: {CLEAN}\nsubject: (no subject)\n\
                 attachment: (no name) ({CLEAN}, 1 bytes)\nand 2 more attachments\n\nbody\n\
                 (cut: the message is longer than what is shown)"
            )
        );
        mail.html = Some("<p>\u{1b}</p>\n".into());
        mail.truncated = false;
        assert_eq!(mail.to_string(), "<p></p>");
    }

    /// serde_json escapes only the C0 range: DEL, C1 and bidi would reach the terminal.
    #[test]
    fn json_escapes_what_a_terminal_obeys_and_keeps_the_text() {
        let subject = "a\u{7f}\u{9b}31mb\u{202e}\u{2028}\u{200b}\\u009b é \u{1f600}";
        let listing = Listing {
            folder: subject.into(),
            messages: vec![],
            truncated: false,
        };
        let value = serde_json::to_value(listing).unwrap();
        let shown = render::<ListMail>(value.clone(), true).unwrap();
        assert_eq!(text::line(&shown), shown);
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), value);
    }

    #[test]
    fn status_without_an_account_says_how_to_add_one() {
        let none = Status { account: None };
        assert!(none.to_string().contains("finchpost account add"), "{none}");
    }

    #[test]
    fn status_shows_counts_and_when() {
        let shown = status(None, None).to_string();
        for line in [
            "messages: 3",
            "pending: 2",
            "skipped: 1",
            "last sync: never",
        ] {
            assert!(shown.contains(line), "{line:?} in {shown}");
        }
        assert!(!shown.contains("last error"), "{shown}");
        // The year, whatever the local time zone is.
        let shown = status(Some(1_800_000_000), None).to_string();
        assert!(shown.contains("last sync: 2027-01-"), "{shown}");
    }
}

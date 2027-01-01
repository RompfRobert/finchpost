//! Every feature of Finchpost, defined once.
//!
//! [`AnyAction`] lists them. The CLI gets its subcommands from it, the daemon its dispatch.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::rpc;

/// Implements [`trait@Action`] for a struct. Its doc comment is the help text (first paragraph).
///
/// `name` (one lowercase word), `tier` and `output` are required, `human_only` is a flag.
pub use finchpost_macros::Action;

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
    /// The CLI subcommand and the JSON-RPC method.
    pub name: &'static str,
    /// The help text.
    pub about: &'static str,
    pub tier: Tier,
    /// Never offered through MCP.
    pub human_only: bool,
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
/// A name is one lowercase word, and `hello` belongs to the transport:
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
}

/// Turns a list of actions into an enum with one variant each, which is a registry:
///
/// - `ALL`: the metadata, in list order.
/// - `mcp_actions()`: the metadata for MCP.
/// - `decode(method, params)`: a request, as the daemon reads it. The error is the JSON-RPC code
///   and message.
/// - `request()`: the method and params, as a client sends them.
/// - `render(result, json)`: the daemon's answer, as the CLI prints it.
/// - `clap::Subcommand`: the CLI subcommands.
///
/// Names are unique:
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
            /// the daemon or the CLI directly, which is an open Decide item in ROADMAP M2.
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
                command$(.subcommand($crate::actions::subcommand::<$action>()))+
            }

            fn augment_subcommands_for_update(
                command: $crate::clap::Command,
            ) -> $crate::clap::Command {
                Self::augment_subcommands(command)
            }

            fn has_subcommand(name: &str) -> bool {
                Self::ALL.iter().any(|meta| meta.name == name)
            }
        }

        impl $crate::clap::FromArgMatches for $registry {
            fn from_arg_matches(
                matches: &$crate::clap::ArgMatches,
            ) -> ::std::result::Result<Self, $crate::clap::Error> {
                $(
                    if let Some((name, matches)) = matches.subcommand()
                        && name == <$action as $crate::Action>::META.name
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

/// Fails the build on a name that is listed twice, or that the transport or clap already use.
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
    let mut i = 0;
    while i < actions.len() {
        let name = actions[i].name;
        // The derive refuses these too, but `Action` can be implemented by hand.
        assert!(
            !same(name, "hello") && !same(name, "help"),
            "reserved action name"
        );
        let mut j = i + 1;
        while j < actions.len() {
            assert!(!same(name, actions[j].name), "duplicate action name");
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
    serde_json::from_value(params).map_err(|e| invalid(e.to_string()))
}

#[doc(hidden)]
pub fn request<A: Action>(action: &A) -> serde_json::Result<(&'static str, Value)> {
    Ok((A::META.name, serde_json::to_value(action)?))
}

#[doc(hidden)]
pub fn render<A: Action>(result: Value, json: bool) -> serde_json::Result<String> {
    let output: A::Output = serde_json::from_value(result)?;
    if json {
        serde_json::to_string(&output)
    } else {
        Ok(output.to_string())
    }
}

#[doc(hidden)]
pub fn subcommand<A: Action>() -> clap::Command {
    // Set afterwards: clap's derive takes the same from the doc comment, with its own rules.
    A::augment_args(clap::Command::new(A::META.name))
        .about(A::META.about)
        .long_about(None)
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

crate::actions! {
    pub enum AnyAction { Ping }
}

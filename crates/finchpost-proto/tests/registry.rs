//! The registry, on its own and with human-only, grouped and secret fixtures.

use clap::{CommandFactory, Parser, Subcommand};
use finchpost_proto::actions::check_names;
use finchpost_proto::{Action, ActionMeta, AnyAction, Ping, Pong, Secret, Tier, actions, rpc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Approve a fixture.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "approvefixture", tier = "send", output = Pong, human_only)]
struct ApproveFixture {
    id: u32,
}

actions! { enum Fixtures { Ping, ApproveFixture } }

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    action: Fixtures,
}

const PING: ActionMeta = ActionMeta {
    name: "ping",
    about: "Check that the daemon is running",
    tier: Tier::Read,
    human_only: false,
    secret: None,
};

fn code(method: &str, params: Value) -> Option<i64> {
    Fixtures::decode(method, params).err().map(|(code, _)| code)
}

#[test]
fn ping_metadata() {
    assert_eq!(Ping::META, PING);
    assert_eq!(
        AnyAction::ALL.map(|meta| meta.name),
        [
            "ping",
            "account_add",
            "sync",
            "status",
            "ls",
            "read",
            "thread",
            "autostart_enable",
            "autostart_disable"
        ]
    );
    assert_eq!(AnyAction::ALL[0], PING);
    let [_, add, ..] = AnyAction::ALL;
    assert_eq!((add.tier, add.secret), (Tier::Admin, Some("password")));
    // A new action changes the wire format.
    assert_eq!(finchpost_proto::PROTOCOL, 4);
}

#[test]
fn human_only_actions_are_in_the_cli_but_not_for_mcp() {
    let command = Cli::command();
    let subcommands: Vec<_> = command.get_subcommands().map(|c| c.get_name()).collect();
    assert_eq!(subcommands, ["ping", "approvefixture"]);
    assert_eq!(
        Fixtures::ALL.map(|meta| meta.name),
        ["ping", "approvefixture"]
    );
    assert!(Fixtures::ALL[1].human_only);
    assert_eq!(Fixtures::mcp_actions().collect::<Vec<_>>(), [PING]);
}

#[test]
fn arguments_survive_the_trip_to_the_daemon() {
    let cli = Cli::try_parse_from(["x", "approvefixture", "7"]).unwrap();
    let (method, params) = cli.action.request().unwrap();
    assert_eq!((method, &params), ("approvefixture", &json!({ "id": 7 })));
    let decoded = Fixtures::decode(method, params);
    assert!(matches!(
        decoded,
        Ok(Fixtures::ApproveFixture(ApproveFixture { id: 7 }))
    ));
}

#[test]
fn an_unknown_method_is_not_invalid_params() {
    assert_eq!(code("nope", json!({})), Some(rpc::METHOD_NOT_FOUND));
    assert_eq!(code("hello", json!({})), Some(rpc::METHOD_NOT_FOUND));
    for params in [json!({ "id": "seven" }), json!({}), json!([7]), json!(7)] {
        assert_eq!(
            code("approvefixture", params.clone()),
            Some(rpc::INVALID_PARAMS),
            "{params}"
        );
    }
    // Serde alone would read a struct from an array.
    assert_eq!(code("ping", json!([])), Some(rpc::INVALID_PARAMS));
}

#[test]
fn no_params_are_empty_params() {
    for params in [Value::Null, json!({})] {
        assert_eq!(code("ping", params), None);
    }
}

#[test]
fn results_print_as_the_typed_output() {
    let action = Fixtures::decode("ping", json!({})).unwrap();
    let result = json!({ "version": "1.2.3", "pid": 4, "added_later": true });
    let text = action.render(result.clone(), false).unwrap();
    assert_eq!(text, "finchpostd 1.2.3 (pid 4)");
    let json = action.render(result, true).unwrap();
    assert_eq!(json, r#"{"pid":4,"version":"1.2.3"}"#);
    assert!(action.render(Value::Null, false).is_err());
}

/// Add a fixture.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "fixture_add", tier = "admin", output = Pong, human_only)]
struct FixtureAdd {
    address: String,
    #[arg(long, default_value_t = 993)]
    port: u16,
    #[action(secret)]
    #[arg(skip)]
    password: Secret,
}

/// Remove a fixture.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "fixture_remove", tier = "admin", output = Pong)]
struct FixtureRemove {}

// Another action between the two verbs, which must still share one group.
actions! { enum Grouped { FixtureAdd, Ping, FixtureRemove } }

#[derive(Parser)]
struct GroupedCli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Grouped,
}

fn parse(args: &[&str]) -> Result<GroupedCli, clap::Error> {
    GroupedCli::try_parse_from(["x"].iter().chain(args))
}

#[test]
fn grouped_actions_nest_under_their_group() {
    let command = GroupedCli::command();
    let mut names: Vec<_> = command.get_subcommands().map(|c| c.get_name()).collect();
    names.sort_unstable();
    assert_eq!(names, ["fixture", "ping"]);
    let group = command.find_subcommand("fixture").unwrap();
    let verbs: Vec<_> = group.get_subcommands().map(|c| c.get_name()).collect();
    assert_eq!(verbs, ["add", "remove"]);
    command.debug_assert();
    assert!(Grouped::has_subcommand("fixture"));
    assert!(!Grouped::has_subcommand("fixture_add"));
    // A group alone is a usage error.
    assert_eq!(parse(&["fixture"]).err().unwrap().exit_code(), 2);
}

#[test]
fn a_grouped_action_survives_the_trip_to_the_daemon() {
    let cli = parse(&["fixture", "add", "a@example.org", "--port", "143", "--json"]).unwrap();
    assert!(cli.json);
    let (method, params) = cli.action.request().unwrap();
    assert_eq!(method, "fixture_add");
    assert_eq!(
        params,
        json!({ "address": "a@example.org", "port": 143, "password": "" })
    );
    assert!(matches!(
        Grouped::decode(method, params),
        Ok(Grouped::FixtureAdd(FixtureAdd { port: 143, .. }))
    ));
    let cli = parse(&["fixture", "remove"]).unwrap();
    assert_eq!(cli.action.request().unwrap().0, "fixture_remove");
    assert_eq!(
        Grouped::mcp_actions().map(|m| m.name).collect::<Vec<_>>(),
        ["ping", "fixture_remove"]
    );
}

#[test]
fn a_secret_is_not_an_argument() {
    assert_eq!(FixtureAdd::META.secret, Some("password"));
    let command = GroupedCli::command();
    let add = command
        .find_subcommand("fixture")
        .unwrap()
        .find_subcommand("add")
        .unwrap();
    assert!(add.get_arguments().all(|arg| arg.get_id() != "password"));
    assert!(parse(&["fixture", "add", "a", "--password", "hunter2"]).is_err());
    assert!(parse(&["fixture", "add", "a", "hunter2"]).is_err());
}

#[test]
fn a_secret_is_filled_in_through_the_registry() {
    let mut cli = parse(&["fixture", "add", "a"]).unwrap();
    let (name, slot) = cli.action.secret_mut().unwrap();
    assert_eq!(name, "password");
    *slot = Secret::new("hunter2".into());
    assert_eq!(format!("{slot:?}"), "Secret(..)");
    let (method, params) = cli.action.request().unwrap();
    // A plain string on the wire.
    assert_eq!(params["password"], "hunter2");
    let Ok(Grouped::FixtureAdd(add)) = Grouped::decode(method, params) else {
        panic!("not decoded");
    };
    assert_eq!(add.password.expose(), "hunter2");
    for args in [&["ping"][..], &["fixture", "remove"]] {
        assert!(parse(args).unwrap().action.secret_mut().is_none());
    }
}

#[test]
fn a_decode_error_never_repeats_a_secret() {
    for params in [
        json!({ "address": "a", "port": 1, "password": 123456 }),
        // Put in the wrong field by a hand-written client.
        json!({ "address": "a", "port": "123456", "password": "x" }),
        json!({ "address": 123456 }),
    ] {
        let (code, message) = Grouped::decode("fixture_add", params).err().unwrap();
        assert_eq!(code, rpc::INVALID_PARAMS);
        assert!(!message.contains("123456"), "{message}");
    }
}

/// The message with which `check_names` refuses this list.
fn refusal(names: &[&'static str]) -> Option<&'static str> {
    let actions: Vec<_> = names
        .iter()
        .map(|&name| ActionMeta { name, ..PING })
        .collect();
    let panic = std::panic::catch_unwind(|| check_names(&actions)).err()?;
    Some(*panic.downcast().unwrap())
}

#[test]
fn names_that_would_clash_are_refused() {
    for names in [["account", "account_add"], ["account_add", "account"]] {
        assert_eq!(refusal(&names), Some("a group has the name of an action"));
    }
    for name in ["hello", "help", "help_add", "account_help"] {
        assert_eq!(refusal(&[name]), Some("reserved action name"), "{name}");
    }
    assert_eq!(refusal(&["a_b", "a_b"]), Some("duplicate action name"));
    let fine = [
        "account_add",
        "account_remove",
        "accounts",
        "acc",
        "a_hello",
    ];
    assert_eq!(refusal(&fine), None);
}

/// `actions!` must not pick up a `Result` alias of the module it is used in.
mod beside_a_result_alias {
    use finchpost_proto::{Ping, actions};

    #[allow(dead_code)]
    type Result<T> = std::result::Result<T, ()>;

    actions! { pub enum Registry { Ping } }
}

#[test]
fn account_add_takes_its_password_from_no_argument() {
    let parse = |args: &[&str]| {
        #[derive(Parser)]
        struct Real {
            #[command(subcommand)]
            action: AnyAction,
        }
        Real::try_parse_from(["x", "account", "add"].iter().chain(args)).map(|cli| cli.action)
    };
    let action = parse(&["ann@example.org", "--host", "imap.example.org"]).unwrap();
    assert_eq!(
        action.request().unwrap().1,
        json!({
            "address": "ann@example.org", "host": "imap.example.org", "port": 993,
            "user": null, "security": "tls", "password": ""
        })
    );
    for bad in [
        &["ann@example.org"][..],
        &["ann@example.org", "--host", "h", "--security", "none"],
        &["ann@example.org", "--host", "h", "--password", "hunter2"],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn mcp_gets_no_account_add_but_does_get_autostart() {
    let mcp: Vec<ActionMeta> = AnyAction::mcp_actions().collect();
    let names: Vec<_> = mcp.iter().map(|meta| meta.name).collect();
    assert!(!names.contains(&"account_add"), "{names:?}");
    // A password would pass through the model's context.
    assert!(mcp.iter().all(|meta| meta.secret.is_none()), "{names:?}");
    for name in ["autostart_enable", "autostart_disable"] {
        let meta = mcp.iter().find(|meta| meta.name == name);
        assert_eq!(meta.map(|meta| meta.tier), Some(Tier::Admin), "{name}");
    }
}

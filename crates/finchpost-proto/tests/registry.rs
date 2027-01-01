//! The registry, on its own and with a human-only fixture.

use clap::{CommandFactory, Parser};
use finchpost_proto::{Action, ActionMeta, AnyAction, Ping, Pong, Tier, actions, rpc};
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
};

fn code(method: &str, params: Value) -> Option<i64> {
    Fixtures::decode(method, params).err().map(|(code, _)| code)
}

#[test]
fn ping_metadata() {
    assert_eq!(Ping::META, PING);
    assert_eq!(AnyAction::ALL, [PING]);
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

/// `actions!` must not pick up a `Result` alias of the module it is used in.
mod beside_a_result_alias {
    use finchpost_proto::{Ping, actions};

    #[allow(dead_code)]
    type Result<T> = std::result::Result<T, ()>;

    actions! { pub enum Registry { Ping } }
}

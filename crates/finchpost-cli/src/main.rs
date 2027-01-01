//! The `finchpost` command line client.
//!
//! Exit codes: 0 success, 1 error, 2 usage, 3 daemon unavailable, 4 version mismatch.

use std::io::Write;
use std::process::ExitCode;

use clap::Parser;
use finchpost_proto::client::{Client, Error};
use finchpost_proto::{AnyAction, paths, spawn};
use serde_json::Value;

#[derive(Parser)]
#[command(name = "finchpost", version, about = "Finchpost mail client")]
struct Cli {
    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: AnyAction,
}

fn main() -> ExitCode {
    // clap exits with 2 on a usage error.
    let cli = Cli::parse();
    let Err(error) = run(&cli) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("finchpost: {error:#}");
    ExitCode::from(match error.downcast_ref::<Error>() {
        Some(Error::Unavailable(_)) => 3,
        Some(Error::Mismatch(_) | Error::Retiring(_) | Error::Outdated(_)) => 4,
        _ => 1,
    })
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    let dir = paths::data_dir()?;
    let daemon = spawn::daemon_path()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (method, params) = cli.action.request()?;
    let result: Value = runtime.block_on(async {
        let mut client = Client::connect_or_start(&dir, &daemon).await?;
        client.call(method, params).await
    })?;
    // Unlike `println!`, does not panic when stdout is closed.
    writeln!(
        std::io::stdout(),
        "{}",
        cli.action.render(result, cli.json)?
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// An action argument called `json` takes the place of the global flag, and clap panics.
    #[test]
    fn no_action_argument_clashes_with_json() {
        for action in Cli::command().get_subcommands() {
            let clash = action
                .get_arguments()
                .any(|arg| arg.get_id() == "json" || arg.get_long() == Some("json"));
            assert!(!clash, "{}", action.get_name());
        }
        Cli::command().debug_assert();
    }
}

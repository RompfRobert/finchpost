//! The `finchpost` command line client.
//!
//! Exit codes: 0 success, 1 error, 2 usage, 3 daemon unavailable, 4 version mismatch.

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use clap::Parser;
use finchpost_proto::client::{Client, Error};
use finchpost_proto::{AnyAction, Secret, paths, spawn};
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
    let mut cli = Cli::parse();
    let Err(error) = run(&mut cli) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("finchpost: {error:#}");
    ExitCode::from(match error.downcast_ref::<Error>() {
        Some(Error::Unavailable(_)) => 3,
        Some(Error::Mismatch(_) | Error::Retiring(_) | Error::Outdated(_)) => 4,
        _ => 1,
    })
}

fn run(cli: &mut Cli) -> anyhow::Result<()> {
    let dir = paths::data_dir()?;
    let daemon = spawn::daemon_path()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // Asked before connecting, so that a slow typist does not keep the daemon waiting.
    if let Some((name, secret)) = cli.action.secret_mut() {
        *secret = read_secret(name)?;
    }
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

/// A hidden prompt on a terminal, otherwise one line of stdin. Never from the command line.
fn read_secret(name: &str) -> io::Result<Secret> {
    let stdin = io::stdin();
    let value = if stdin.is_terminal() {
        // The prompt goes to the terminal itself, so stdout stays clean for `--json`.
        let typed = rpassword::prompt_password(format!("{name}: "))?;
        first_line(typed.as_bytes())?
    } else {
        first_line(stdin.lock())?
    };
    Ok(Secret::new(value))
}

/// The line without its ending. Anything else, spaces included, is part of the secret.
fn first_line(mut input: impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let line = line.strip_suffix('\n').unwrap_or(&line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "expected a non-empty line",
        ));
    }
    Ok(line.to_owned())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    /// The first subcommand, at any depth, with its own `json` argument.
    fn json_clash(command: &clap::Command) -> Option<&str> {
        command.get_subcommands().find_map(|sub| {
            let clash = sub
                .get_arguments()
                .any(|arg| arg.get_id() == "json" || arg.get_long() == Some("json"));
            clash.then(|| sub.get_name()).or_else(|| json_clash(sub))
        })
    }

    /// An action argument called `json` takes the place of the global flag, and clap panics.
    #[test]
    fn no_action_argument_clashes_with_json() {
        assert_eq!(json_clash(&Cli::command()), None);
        Cli::command().debug_assert();
    }

    #[test]
    fn the_clash_check_reaches_grouped_verbs() {
        let verb = clap::Command::new("add").arg(clap::Arg::new("json").long("json"));
        let group = clap::Command::new("account").subcommand(verb);
        let command = clap::Command::new("x").subcommand(group);
        assert_eq!(json_clash(&command), Some("add"));
    }

    #[test]
    fn a_piped_secret_is_one_line() {
        for (input, secret) in [
            ("pass word \nrest\n", "pass word "),
            ("pw\r\n", "pw"),
            ("pw", "pw"),
        ] {
            assert_eq!(first_line(input.as_bytes()).unwrap(), secret);
        }
        // An empty password is never sent by accident.
        for input in ["", "\n", "\r\n"] {
            assert!(first_line(input.as_bytes()).is_err(), "{input:?}");
        }
    }
}

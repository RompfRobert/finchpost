//! The `finchpost` command line client.
//!
//! Exit codes: 0 success, 1 error, 2 usage, 3 daemon unavailable, 4 version mismatch.

use std::io::Write;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use finchpost_proto::client::{Client, Error};
use finchpost_proto::{Pong, paths};

#[derive(Parser)]
#[command(name = "finchpost", version, about = "Finchpost mail client")]
struct Cli {
    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check that the daemon is running
    Ping,
}

fn main() -> ExitCode {
    // clap exits with 2 on a usage error.
    let cli = Cli::parse();
    let Err(error) = run(&cli) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("finchpost: {error:#}");
    ExitCode::from(match error.downcast_ref::<Error>() {
        Some(Error::Unavailable(_)) => {
            eprintln!("Start it with `finchpostd`.");
            3
        }
        Some(Error::Mismatch(_)) => 4,
        _ => 1,
    })
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    let dir = paths::data_dir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match cli.command {
        Command::Ping => {
            let pong: Pong = runtime.block_on(async {
                let mut client = Client::connect(&dir).await?;
                client.call("ping", serde_json::json!({})).await
            })?;
            // Unlike `println!`, does not panic when stdout is closed.
            let mut out = std::io::stdout();
            if cli.json {
                writeln!(out, "{}", serde_json::to_string(&pong)?)?;
            } else {
                writeln!(out, "finchpostd {} (pid {})", pong.version, pong.pid)?;
            }
        }
    }
    Ok(())
}

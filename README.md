# Finchpost

A minimalist, fast, local-first mail client in Rust: Outlook's workflow without the bloat, with a GUI, a CLI and an MCP server that can all do everything, so AI agents can manage your mail as easily as you can.

Status: early development. It can read mail from one IMAP account on the command line, online or offline; it cannot send or change mail yet, and there is no GUI or MCP server. There are no releases. Read the [design](docs/DESIGN.md) and the [roadmap](ROADMAP.md).

```sh
cargo build --release --workspace
target/release/finchpost account add you@example.org --host imap.example.org
target/release/finchpost sync
target/release/finchpost ls                 # then: read <id>, thread <id>
target/release/finchpost autostart enable   # optional: keep syncing from login
```

- One engine (`finchpostd`), three equal faces: desktop GUI (Tauri), `finchpost` CLI, `finchpost mcp` server.
- Open standards first: IMAP, JMAP, SMTP, Sieve. No vendor account, no telemetry.
- Built for agents, safely: permission tiers, send approval queue, audit log.
- Linux, macOS, Windows.

## License

[AGPL-3.0-or-later](LICENSE). If you distribute a modified version, or let others use one over a network, you must share its source under the same license.

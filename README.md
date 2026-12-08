# Pigeon

A minimalist, fast, local-first mail client in Rust: Outlook's workflow without the bloat, with a GUI, a CLI and an MCP server that can all do everything, so AI agents can manage your mail as easily as you can.

Status: design phase. Read [docs/DESIGN.md](docs/DESIGN.md).

- One engine (`pigeond`), three equal faces: desktop GUI (Tauri), `pigeon` CLI, `pigeon mcp` server.
- Open standards first: IMAP, JMAP, SMTP, Sieve. No vendor account, no telemetry.
- Built for agents, safely: permission tiers, send approval queue, audit log.
- Linux, macOS, Windows.

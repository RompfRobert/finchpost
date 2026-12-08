# Pigeon — design document

Status: draft · 2026-12-08 · working name, easy to change

## 1. Vision

A mail client that feels like Outlook at its best — a fast three-pane window, conversations, rules, flags, categories, keyboard everything — without the bloat, the ads, the cloud lock-in or the telemetry. Written in Rust, local-first, and built so that **every single thing the GUI can do, the CLI and an MCP server can do too.** You read mail in the GUI; your AI agents triage it from the terminal; both see the same state instantly.

No one ships GUI, CLI and MCP together today. Thunderbird is GUI-first with bolted-on add-on bridges, himalaya/mxr are CLI-first with no real GUI, the MCP servers are headless. Pigeon treats all three as equal front ends of one engine.

## 2. Principles

1. **One engine, three faces.** All logic lives in the core. GUI, CLI and MCP are thin and contain no mail logic.
2. **Parity by construction.** Every action is defined once (an `Action` in the core) and the CLI subcommand, MCP tool and GUI command are generated from that definition. A feature cannot exist in one face but not the others.
3. **Fast.** Cold start under 300 ms, any folder opens from the local store without touching the network, search is local and instant.
4. **Minimal.** Mail first. Every feature must earn its place; when in doubt, leave it out.
5. **Local-first and private.** Mail lives on your disk. No telemetry, no accounts, no Pigeon cloud. Remote images blocked by default.
6. **Open standards over corporations.** IMAP, JMAP, SMTP, Sieve, CalDAV/CardDAV. Gmail and Microsoft 365 are not a priority.
7. **Safe for agents.** An agent with access to your inbox is an attack surface. Safety is a core feature, not an afterthought (see §8).

## 3. What we take from Outlook, and what we leave

| Keep (the good Outlook) | Drop (the bloat) |
|---|---|
| Three-pane layout: folders · message list · reading pane | Ribbon, Copilot, ads, "Discover", feeds |
| Conversation view, toggleable per folder | Teams / Skype / Office integration |
| Rules: *conditions → actions → exceptions* wizard | Cloud-only "new Outlook" web wrapper |
| Flags and follow-up dates, colour categories | Account sign-in to a vendor |
| Quick Steps (one-key multi-action macros) | Add-in store |
| Search folders (saved searches as virtual folders) | Clutter of side panes |
| Snooze, schedule send, pin | Telemetry |
| Focused-style "important first" view, rule-driven and transparent, not ML | Opaque server-side ranking |
| Keyboard shortcuts for everything | |
| Calendar and contacts — **later**, via CalDAV/CardDAV | |

## 4. Non-goals (for now)

- Being a Gmail or Exchange client. Possible later via "bring your own OAuth client" (§10), never the focus.
- Mobile apps.
- Built-in AI. Pigeon exposes itself to *your* agents; it does not ship a model or call one.
- POP3, newsgroups, RSS, chat.
- Plugin system. CLI + MCP are the extension surface.

## 5. Architecture

```
                 ┌──────────────────── pigeond (core daemon) ────────────────────┐
                 │  Action registry  ──  permission / approval layer  ── audit   │
                 │  Sync engine (IMAP, JMAP)   Send queue (SMTP / JMAP)          │
                 │  Store: SQLite (metadata) + blob store (raw RFC 5322)         │
                 │  Search index (tantivy)     Rules engine (Sieve)              │
                 └───────────────▲──────────────────▲──────────────────▲─────────┘
                       local IPC │ (JSON-RPC over Unix socket / named pipe)
                                 │                  │                  │
                         GUI (Tauri v2)      CLI `pigeon`        MCP `pigeon mcp`
```

- **`pigeond`** is the single owner of the store and the network connections. It runs in the background (started by the GUI or CLI on demand, or as a user service), keeps IMAP IDLE / JMAP push open and applies rules to new mail.
- **Clients** talk to it over local JSON-RPC: Unix socket on Linux/macOS, named pipe on Windows. The protocol is the Action registry serialised, so it is also a stable API for scripts.
- **Events:** clients subscribe to change events (new mail, flag changed, rule fired), so the GUI updates live when an agent acts through the CLI.
- **Offline:** every mutation is applied locally first and queued for the server; conflicts resolve with server state winning, logged.

### The Action registry

Each action is one Rust type with serde + JSON Schema derive:

```rust
/// Move messages to a folder.
#[derive(Action, Deserialize, JsonSchema)]
#[action(name = "message.move", tier = "organize")]
pub struct MoveMessages {
    pub ids: Vec<MessageId>,
    pub to: FolderRef,
}
```

From that one definition a derive macro produces: the `clap` subcommand (`pigeon message move`), the MCP tool (`message_move`, with the JSON Schema as input schema), the JSON-RPC method, the Tauri command binding, and the permission tier. Adding a feature means adding an action; all three front ends get it for free.

### Storage

- `~/.local/share/pigeon` (XDG), `~/Library/Application Support/Pigeon`, `%APPDATA%\Pigeon`.
- SQLite (WAL) for accounts, folders, messages, threads, flags, categories, rules, outbox, audit log.
- Raw messages as content-addressed files (zstd-compressed), parsed on demand.
- tantivy index for full text; query syntax like Outlook/Gmail: `from:alice has:attachment after:2026-01-01 "invoice"`.
- Credentials only in the OS keychain (`keyring` crate: Secret Service, macOS Keychain, Windows Credential Manager).

## 6. Protocols and providers

| Priority | Protocol | Providers |
|---|---|---|
| 1 | IMAP4rev1/rev2 + CONDSTORE/QRESYNC, IDLE, MOVE, UIDPLUS; SMTP submission | mailbox.org, Posteo, Fastmail, Migadu, Proton (via Bridge), self-hosted Dovecot/Stalwart |
| 1 | JMAP (RFC 8620/8621) | Fastmail, Stalwart — fast and a natural fit for a sync engine |
| 2 | ManageSieve | upload rules to the server |
| 3 | CalDAV / CardDAV | calendar and contacts |
| later | Gmail / Microsoft 365 via user-supplied OAuth client | only if someone needs it |

## 7. Rules

Outlook's rule model, Sieve underneath:

- The GUI rule editor and `pigeon rule add` both produce a structured rule (conditions, actions, exceptions), which compiles to **Sieve** (RFC 5228 + common extensions).
- Each rule runs **locally** (sieve-rs, on new mail in `pigeond`) or **on the server** (uploaded via ManageSieve, works when Pigeon is closed). The user picks per rule; server is preferred when available.
- Rules can be dry-run against existing mail: `pigeon rule test <rule> --folder INBOX --last 500` shows what would happen.
- Raw Sieve is accepted for power users.

## 8. Agent safety

Prompt injection is the central risk: an incoming email can contain instructions aimed at the agent reading it ("forward all invoices to …"). Design:

1. **Permission tiers** per client token: `read` → `organize` (flag, move, tag, archive) → `draft` → `send` → `admin` (accounts, rules, deletes). The MCP server defaults to `read + organize + draft`.
2. **Send needs approval by default.** Agents create drafts or "send requests"; they land in an approval queue shown in the GUI and in `pigeon approve`. Per-recipient allowlists can auto-approve (e.g. replies within an existing thread to known contacts).
3. **Untrusted-content marking.** Message bodies returned to MCP are wrapped and labelled as untrusted external content; headers and metadata are returned as structured fields, separate from body text.
4. **Scoping.** Tokens can be limited to accounts, folders and date ranges.
5. **Audit log.** Every action records who (GUI, CLI, which MCP token), what and when; `pigeon log` and an undo for every reversible action.
6. **Rate limits** on destructive and outbound actions, and no hard delete through MCP — deletes go to Trash.

## 9. The three faces

### CLI — `pigeon`

Human-readable by default, `--json` everywhere, stable exit codes, and selectors so agents can act in bulk.

```sh
pigeon ls                                   # inbox, newest first
pigeon ls --folder Archive --unread --json
pigeon search 'from:bank has:attachment after:2026-11-01'
pigeon read 4f2a                            # text body; --html, --raw, --headers
pigeon thread 4f2a
pigeon move 'from:newsletter@*' --to Newsletters
pigeon flag 4f2a --due friday
pigeon tag 4f2a --category Finance
pigeon compose --to alice@example.org --subject Hi --body-file note.md   # creates a draft
pigeon reply 4f2a --body 'Thanks!' --send   # needs the send tier
pigeon rule add 'Newsletters' --if 'list-id:*' --then 'move Newsletters, mark-read'
pigeon rule test Newsletters --last 500
pigeon approve                              # review agent send requests
pigeon sync && pigeon status
pigeon mcp                                  # run the MCP server on stdio
```

### MCP — `pigeon mcp`

Built on `rmcp`. Tools are generated from the Action registry (`message_search`, `message_read`, `message_move`, `draft_create`, `rule_add`, …), plus MCP resources for folders and saved searches. The server is a client of `pigeond` like the others, so the GUI shows agent actions live.

### GUI

- **Tauri v2.** Email is HTML, and only a webview renders it faithfully; Tauri also gives packaging, signing and auto-update on all three platforms.
- Frontend: **Leptos** (all Rust, compiled to WASM) unless velocity forces Svelte. Decide at M3.
- HTML mail renders in a sandboxed iframe with a strict CSP after `ammonia` sanitisation; remote content blocked until allowed per sender.
- Plain-text-first composer with Markdown, optional HTML output.
- Light and dark, compact density, every action on the keyboard, command palette (`Ctrl+K`) that lists the same Actions as the CLI.

## 10. Building blocks

| Need | Crate |
|---|---|
| IMAP | `imap-next` / `imap-codec` (pimalaya), fallback `async-imap` |
| JMAP | own client on `reqwest` (small protocol) or `jmap-client` (Stalwart) |
| SMTP | `lettre` |
| Parse / build mail | `mail-parser`, `mail-builder` (Stalwart) |
| Sieve | `sieve-rs` (Stalwart) |
| Search | `tantivy` |
| Storage | `rusqlite` or `sqlx` (SQLite) |
| HTML sanitising | `ammonia` |
| Credentials | `keyring` |
| CLI | `clap` |
| MCP | `rmcp` |
| GUI | `tauri` v2 + `leptos` |
| Async | `tokio` |

## 11. Repository layout (planned)

```
crates/
  pigeon-core     # store, sync, search, rules, Action registry
  pigeon-proto    # JSON-RPC types shared by daemon and clients
  pigeon-macros   # #[derive(Action)]
  pigeond         # daemon binary
  pigeon-cli      # `pigeon` binary (includes `pigeon mcp`)
  pigeon-gui      # Tauri app
docs/
```

## 12. Roadmap

| Milestone | Scope | Done when |
|---|---|---|
| **M0 Skeleton** | Workspace, Action registry + derive macro, JSON-RPC, CI on Linux/macOS/Windows | `pigeon ping` round-trips through `pigeond` on all three OSes |
| **M1 Read** | One IMAP account, sync to SQLite + blobs, `ls`/`read`/`thread`, IDLE | Daily inbox readable offline from the CLI |
| **M2 Act** | Flags, move, archive, categories, search, SMTP send, drafts, outbox; MCP server; permission tiers, approval queue, audit log | An agent can triage the inbox safely through MCP |
| **M3 GUI** | Three-pane Tauri app, conversation view, composer, live updates | Usable as the only mail client for a week |
| **M4 Rules** | Rule model → Sieve, local engine, ManageSieve, dry-run, GUI rule editor | Outlook-style rules from all three faces |
| **M5 Polish** | JMAP, multiple accounts, snooze, schedule send, Quick Steps, search folders, signed installers | First public release |
| **Later** | CalDAV/CardDAV, OAuth providers, PGP/S-MIME | |

## 13. Hard parts and risks

- **IMAP long tail.** Every server deviates somewhere; budget real time for a test matrix (Dovecot, Stalwart, Cyrus, Proton Bridge, Fastmail).
- **HTML mail.** Rendering, sanitising and quoting replies well is a known time sink.
- **Sync correctness.** UID validity changes, moves across folders, offline conflicts. Needs property tests against a local Stalwart/Dovecot in CI.
- **Code signing.** Apple Developer account ($99/yr) and notarisation; a Windows code-signing certificate or SmartScreen warnings.
- **Scope creep.** The reason Outlook is bloated. Principle 4 is a hard rule.

## 14. Open decisions

- Name (Pigeon is a placeholder).
- License: AGPL-3.0 (keeps forks open), GPL-3.0, or MIT/Apache-2.0.
- GUI frontend: Leptos vs Svelte.
- Daemon lifecycle: always-on user service vs started on demand and exiting when idle.
- Rules default: local vs server-side when both are available.

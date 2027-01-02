# Finchpost — design document

Status: draft · 2027-01-02

## 1. Vision

A mail client that feels like Outlook at its best — a fast three-pane window, conversations, rules, flags, categories, keyboard everything — without the bloat, the ads, the cloud lock-in or the telemetry. Written in Rust, local-first, and built so that **every single thing the GUI can do, the CLI and an MCP server can do too** (apart from the few human-only actions in §8). You read mail in the GUI; your AI agents triage it from the terminal; both see the same state instantly.

No one ships GUI, CLI and MCP together today. Thunderbird is GUI-first with bolted-on add-on bridges, himalaya/mxr are CLI-first with no real GUI, the MCP servers are headless. Finchpost treats all three as equal front ends of one engine.

## 2. Principles

1. **One engine, three faces.** All logic lives in the core. GUI, CLI and MCP are thin and contain no mail logic.
2. **Parity by construction.** Every action is defined once (an `Action` in `finchpost-proto`, handled in the daemon) and the CLI subcommand, MCP tool and GUI command are generated from that definition. A feature cannot exist in one face but not the others, except that MCP never gets the human-only actions (§8).
3. **Fast.** Cold start under 300 ms, any folder opens from the local store without touching the network, search is local and instant.
4. **Minimal.** Mail first. Every feature must earn its place; when in doubt, leave it out.
5. **Local-first and private.** Mail lives on your disk. No telemetry, no accounts, no Finchpost cloud. Remote images blocked by default.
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
- Built-in AI. Finchpost exposes itself to *your* agents; it does not ship a model or call one.
- POP3, newsgroups, RSS, chat.
- Plugin system. CLI + MCP are the extension surface.

## 5. Architecture

```
                 ┌──────────────────── finchpostd (core daemon) ─────────────────┐
                 │  Action registry  ──  permission / approval layer  ── audit   │
                 │  Sync engine (IMAP, JMAP)   Send queue (SMTP / JMAP)          │
                 │  Store: SQLite (metadata) + blob store (raw RFC 5322)         │
                 │  Search index (tantivy)     Rules engine (Sieve)              │
                 └───────────────▲──────────────────▲──────────────────▲─────────┘
                       local IPC │ (JSON-RPC over Unix socket / named pipe)
                                 │                  │                  │
                         GUI (Tauri v2)      CLI `finchpost`     MCP `finchpost mcp`
```

- **`finchpostd`** is the single owner of the store and the network connections. By default any client starts it on demand, and it exits when idle with no clients connected. An opt-in setting, `finchpost autostart enable`, starts it at login and turns the idle exit off. While running, it keeps IMAP IDLE open (later also JMAP push) and, from M4, applies rules to new mail. While it is stopped, nothing that depends on it happens: no new mail, local rules, snooze or scheduled sends until the next start.
- **Clients** talk to it over local JSON-RPC: Unix socket on Linux/macOS, named pipe on Windows. The protocol is the Action registry serialised, so it is also a stable API for scripts.
- **Version mismatch:** a client that is newer than the running daemon replaces it if no other client is connected, and otherwise asks the user to close the others. An older client never replaces a newer daemon; it is told to restart or update.
- **Events:** clients subscribe to change events (new mail, flag changed, rule fired), so the GUI updates live when an agent acts through the CLI.
- **Offline:** every mutation is applied locally first and queued for the server; conflicts resolve with server state winning, logged.

### Sync

- **Read-only on the server until M2:** folders are opened with `EXAMINE` and bodies fetched with `BODY.PEEK[]`, so reading mail in Finchpost marks nothing as read.
- All selectable folders, full mail, INBOX and newest first. QRESYNC, CONDSTORE only, or neither give the same result. After a UIDVALIDITY change the new copy of a folder is built next to the old one and swapped in. A message is identified by account and content hash, so its id survives moves and UID resets.
- One task per account. It syncs everything, waits in IDLE on INBOX for up to 10 minutes (or polls at that interval without IDLE), and starts over. A change in INBOX syncs INBOX. Network failures back off from 5 s to 5 min.
- A refused login, or a keychain that gives no password, **parks** the account, also across restarts: only `sync` or `account add` tries again. Repeated wrong passwords get accounts locked, and every keychain read can prompt the user. A keychain that cannot be reached at all (on Linux, no Secret Service yet when the daemon starts at login) parks nothing: it was asked nothing, so it is tried again like a network failure.
- Waiting is not busy, so an on-demand daemon still exits. An INBOX that changes more than once a minute keeps it running.
- Messages over 100 MB are skipped and counted in `status`. One bad message never stops a sync.
- Plaintext connections are allowed to loopback addresses only.
- Retiring for a newer client does not wait for a sync; every step is safe to cut off.

### Start at login

A LaunchAgent on macOS, a systemd user unit on Linux, a `Run` registry value on Windows. None restarts the daemon, which would fight the replacement by a newer client. It works only with the default data directory, because a login start would not know `FINCHPOST_DIR`. A versioned install (such as a Homebrew Cellar path) needs `autostart enable` again after an update.

### The Action registry

Each action is one Rust type. It is defined in `finchpost-proto`, so that clients do not link the engine, and handled in the daemon:

```rust
/// Check that the daemon is running.
#[derive(Action, clap::Args, Serialize, Deserialize)]
#[action(name = "ping", tier = "read", output = Pong)]
pub struct Ping {}

actions! { pub enum AnyAction { Ping } }
```

The derive records name, help text (the doc comment), permission tier, output type and `human_only`. The one list in `actions!` produces the `clap` subcommand, the JSON-RPC method and the output format (text or `--json`), and the daemon does not compile until every listed action has a handler. The MCP tool with its JSON Schema as input schema (`rule_add`) arrives in M2 and the Tauri command binding in M3, from the same definition. Mail verbs are one word (`ls`, `read`, `thread`, `move`, `search`, `flag`, `tag`, `compose`, `reply`, `approve`, `sync`, `status`, `ping`) and management commands are grouped (`account add`, `rule add`, `rule test`, `autostart enable`): the action `account_add` is that JSON-RPC method, and `finchpost account add` in the CLI. A field marked `#[action(secret)]`, such as a password, is never a command line argument: the CLI asks for it with a hidden prompt, or reads one line from stdin. Adding a feature means adding an action; all three front ends get it for free, unless it is human-only (§8).

### Storage

- `~/.local/share/finchpost` (XDG), `~/Library/Application Support/Finchpost`, `%APPDATA%\Finchpost`.
- SQLite (WAL) for accounts, folders, messages, threads, flags, categories, rules, outbox, audit log.
- Raw messages as content-addressed files (zstd-compressed), parsed on demand.
- tantivy index for full text; query syntax like Outlook/Gmail: `from:alice has:attachment after:2026-01-01 "invoice"`.
- Credentials only in the OS keychain (`keyring-core` with one store crate per OS: Secret Service, macOS Keychain, Windows Credential Manager).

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

- The GUI rule editor and `finchpost rule add` both produce a structured rule (conditions, actions, exceptions), which compiles to **Sieve** (RFC 5228 + common extensions).
- Each rule runs **locally** (sieve-rs, on new mail in `finchpostd`) or **on the server** (uploaded via ManageSieve, works when Finchpost is closed). The user picks per rule; server is preferred when available.
- Rules can be dry-run against existing mail: `finchpost rule test <rule> --folder INBOX --last 500` shows what would happen.
- Raw Sieve is accepted for power users.

## 8. Agent safety

Prompt injection is the central risk: an incoming email can contain instructions aimed at the agent reading it ("forward all invoices to …"). Design:

1. **Permission tiers** per MCP token: `read` → `organize` (flag, move, tag, archive) → `draft` → `send` → `admin` (accounts, rules, deletes). The MCP server defaults to `read + organize + draft`, so `autostart enable` and `autostart disable` need a token that was given `admin` (enforced from M2). The daemon enforces the tiers. A client without a token acts as the user and may do anything, so `finchpost mcp` must always send one and fail rather than run without it.
2. **Send needs approval by default.** Agents create drafts or "send requests"; they land in an approval queue shown in the GUI and in `finchpost approve`. From M5, allowlists of exact recipient addresses can auto-approve. Thread membership never counts, because it can be forged. Approving sends, editing these allowlists and `account add` are the exceptions to parity (§2): they are human-only and never exposed through MCP. `account add` takes a password, which as a tool argument would pass through the model's context, and running it again can point the account at another server, which a hostile mail must not be able to ask for. Such actions are marked `human_only` in the registry, which leaves them out of the list MCP tools are built from. That limits what MCP offers and is not access control. The CLI acts as the user on purpose: `approve`, `reply --send` and `account add` work there without further checks, so an agent with shell access is not contained. The limits in this section protect agents that only have MCP.
3. **Untrusted-content marking.** Message bodies returned to MCP are wrapped and labelled as untrusted external content; headers and metadata are returned as structured fields, separate from body text.
4. **Scoping.** Tokens can be limited to accounts, folders and date ranges.
5. **Audit log.** Every action records who (GUI, CLI, which MCP token), what and when; `finchpost log` and an undo for every reversible action.
6. **Rate limits** on destructive and outbound actions, and no hard delete through MCP — deletes go to Trash.
7. **Threads are a view, never a target.** A hostile mail can name another thread's message id and join the two. Actions that change mail take explicit message ids, so "the whole thread" means the messages the caller was shown. Token scope is checked for each message of a thread.

## 9. The three faces

### CLI — `finchpost`

Human-readable by default, `--json` everywhere, stable exit codes, and selectors so agents can act in bulk. Text from mail or a server has control, escape and bidirectional-override characters removed before it reaches the terminal; `--json` keeps the values and writes such characters as `\uXXXX`.

```sh
finchpost ls                                   # inbox, newest first
finchpost ls --folder Archive --unread --json
finchpost search 'from:bank has:attachment after:2026-11-01'
finchpost read 4f2a                            # text body; --html or --headers instead
finchpost thread 4f2a
finchpost move 'from:newsletter@*' --to Newsletters
finchpost flag 4f2a --due friday
finchpost tag 4f2a --category Finance
finchpost compose --to alice@example.org --subject Hi --body-file note.md   # creates a draft
finchpost reply 4f2a --body 'Thanks!' --send   # sends directly; through MCP this needs the send tier
finchpost rule add 'Newsletters' --if 'list-id:*' --then 'move Newsletters, mark-read'
finchpost rule test Newsletters --last 500
finchpost approve                              # review agent send requests
finchpost sync && finchpost status
finchpost account add alice@example.org --host imap.example.org
finchpost autostart enable                     # keep syncing from login
finchpost mcp                                  # run the MCP server on stdio
```

### MCP — `finchpost mcp`

Built on `rmcp`. Tools are generated from the Action registry (`search`, `read`, `move`, `compose`, `rule_add`, …), plus MCP resources for folders and saved searches. The server is a client of `finchpostd` like the others, so the GUI shows agent actions live.

### GUI

- **Tauri v2.** Email is HTML, and only a webview renders it faithfully; Tauri also gives packaging, signing and auto-update on all three platforms.
- Frontend: **Leptos** (all Rust, compiled to WASM) unless velocity forces Svelte. Decide at M3.
- HTML mail renders in a sandboxed iframe with a strict CSP after `ammonia` sanitisation; remote content blocked until allowed per sender.
- Plain-text-first composer with Markdown, optional HTML output.
- Light and dark, compact density, every action on the keyboard, command palette (`Ctrl+K`) that lists the same Actions as the CLI.

## 10. Building blocks

| Need | Crate |
|---|---|
| IMAP | `io-imap` (pimalaya), used only in the core's `imap` module; `async-imap` has no QRESYNC |
| TLS | `rustls` with `ring` and the OS trust store (`rustls-platform-verifier`) |
| Blobs | `sha2`, `zstd` |
| JMAP | own client on `reqwest` (small protocol) or `jmap-client` (Stalwart) |
| SMTP | `lettre` |
| Parse / build mail | `mail-parser`, `mail-builder` (Stalwart) |
| Sieve | `sieve-rs` (Stalwart) |
| Search | `tantivy` |
| Storage | `rusqlite` with bundled SQLite |
| HTML sanitising | `ammonia` |
| Credentials | `keyring-core` |
| CLI | `clap` |
| MCP | `rmcp` |
| GUI | `tauri` v2 + `leptos` |
| Async | `tokio` |

## 11. Repository layout (planned)

```
crates/
  finchpost-core     # store, sync, search, rules (from M1)
  finchpost-proto    # Action definitions and registry, JSON-RPC, IPC transport, client
  finchpost-macros   # #[derive(Action)]
  finchpostd         # daemon binary and action handlers
  finchpost-cli      # `finchpost` binary (includes `finchpost mcp`)
  finchpost-gui      # Tauri app (from M3)
docs/
```

## 12. Roadmap

See [ROADMAP.md](../ROADMAP.md).

## 13. Hard parts and risks

- **IMAP long tail.** Every server deviates somewhere; budget real time for a test matrix (Dovecot, Stalwart, Cyrus, Proton Bridge, Fastmail).
- **HTML mail.** Rendering, sanitising and quoting replies well is a known time sink.
- **Sync correctness.** UID validity changes, moves across folders, offline conflicts. Needs property tests against a local Stalwart/Dovecot in CI.
- **Code signing.** Apple Developer account ($99/yr) and notarisation; a Windows code-signing certificate or SmartScreen warnings.
- **Scope creep.** The reason Outlook is bloated. Principle 4 is a hard rule.

## 14. Open decisions

- GUI frontend: Leptos vs Svelte.
- Rules default: local vs server-side when both are available.

Decided:

- Name: Finchpost, from finch (a small, quick bird) and post (mail). The project was first called Pigeon.
- Daemon lifecycle: started on demand and exiting when idle by default, always on as an opt-in setting.
- Version mismatch: a newer client replaces an unused daemon; an older client never replaces a newer one (§5).
- Action definitions live in `finchpost-proto`, not in the core, so that clients do not link the engine (§5).
- Command names: mail verbs are one word, management commands are grouped (§5).
- Sync covers all folders with full mail. The password is typed at a prompt or piped in, never passed as an argument.
- CLI permissions: the CLI acts as the user and is not restricted; only MCP is (§8).
- Threads: grouping joins on any shared message id, and no action targets a thread (§8).
- License: AGPL-3.0-or-later, so that distributed or network-hosted forks stay open source. `sieve-rs` is AGPL-3.0-only, so builds that include it are effectively AGPLv3.

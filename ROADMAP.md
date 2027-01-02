# Finchpost roadmap

This is the only copy of the roadmap. The reasoning behind it lives in [docs/DESIGN.md](docs/DESIGN.md); section numbers (§) below refer to that document.

**Current milestone: M2.** Milestones are done in order, and each one is finished only when its "Done when" line is true. Items marked **Decide** are open questions that block the milestone they sit in.

## M0: Skeleton

Done when: `finchpost ping` round-trips through `finchpostd` on Linux, macOS and Windows.

- [x] Final name: Finchpost
- [x] Daemon lifecycle: on demand by default, always on as an opt-in setting later (§5)
- [x] Cargo workspace with the crates M0 needs (§11)
- [x] Action registry and `#[derive(Action)]` macro (§5)
- [x] JSON-RPC over Unix socket (Linux, macOS) and named pipe (Windows)
- [x] Clients start `finchpostd` when it is not running; it exits when idle with no clients connected
- [x] `ping` action, generated into the CLI from its definition
- [x] CI on all three platforms: build, test, lint, format
- [x] Build and test commands added to [CLAUDE.md](CLAUDE.md)

## M1: Read

Done when: a daily inbox is readable offline from the CLI.

- [x] **Decide:** how grouped commands are named: mail verbs are one word (`ls`, `read`, `thread`, `move`, `search`, `flag`, `tag`, `compose`, `reply`, `approve`, `sync`, `status`, `ping`), management commands are grouped (`account add`, `rule add`, `rule test`, `autostart enable`; action `account_add`) (§5)
- [x] SQLite store and content-addressed blob store; every table that needs it carries an account id from the start, although multiple accounts only arrive in M5
- [x] Credentials in the OS keychain
- [x] `finchpost account add` sets up the IMAP account: the login is checked before anything is saved, and the password comes from a hidden prompt or stdin
- [x] IMAP sync for one account, including CONDSTORE/QRESYNC and UID validity changes
- [x] IMAP IDLE for new mail
- [x] Opt-in setting to keep `finchpostd` running in the background, started at login on all three platforms
- [x] Threading
- [x] `finchpost ls`, `read`, `thread`, `sync`, `status`, all with `--json`
- [x] Sync tests in CI against a local Dovecot or Stalwart, including property tests

## M2: Act

Done when: an agent can triage the inbox safely through MCP.

- [x] **Decide:** how CLI callers get a permission tier: the CLI acts as the user and may do anything, including `approve`, `reply --send` and `account add`. Only MCP is restricted (§8)
- [x] **Decide:** which milestones get the features that DESIGN describes but no milestone listed: follow-up dates in M2, pinning in M3, the "important first" view in M4, auto-approve allowlists in M5
- [x] **Decide:** whether MCP may offer `account add` and `autostart enable`/`disable`: `account add` never (it is `human_only`), `autostart` only to a token with the `admin` tier (§8)
- [x] **Decide:** how threads guard against a hostile mail that names another thread's message id and so joins the two: grouping stays, and no action targets a thread, only explicit message ids (§8)
- [ ] Human-only approval. Since M0 the registry can keep an action out of MCP (`human_only`, `mcp_actions()`), so that an agent gets no `approve` tool to approve its own sends with. Still open: the approve action itself.
- [ ] Permission tiers and token scoping for MCP, checked per message, also on reads (§8)
- [ ] Approval queue and `finchpost approve`
- [ ] Audit log, `finchpost log`, and undo for reversible actions
- [ ] Rate limits on destructive and outbound actions; no hard delete through MCP
- [ ] Flags, move, archive, categories
- [ ] Follow-up dates on flags (`flag --due`) and a filter for them; reminders come with snooze (M5)
- [ ] Offline mutation queue and conflict handling
- [ ] Full-text search and query syntax
- [ ] Drafts, outbox, SMTP send
- [ ] MCP server (`finchpost mcp`) generated from the registry, with message bodies marked as untrusted
- [ ] Switch the rustls provider from `ring` (marked deprecated, no post-quantum key exchange) to `aws-lc-rs`, as its own change, building on Linux, macOS and Windows

## M3: GUI

Done when: Finchpost is usable as the only mail client for a week.

- [ ] **Decide:** frontend, Leptos or Svelte
- [ ] Three-pane Tauri app with light and dark themes
- [ ] Conversation view, toggleable per folder
- [ ] Pinned messages
- [ ] Sanitised, sandboxed HTML mail with remote content blocked by default
- [ ] Composer: plain text first, Markdown, optional HTML output
- [ ] Live updates when the CLI or an agent changes something
- [ ] Approval queue in the GUI
- [ ] Every action on the keyboard, plus a command palette
- [ ] Cold start under 300 ms, measured

## M4: Rules

Done when: Outlook-style rules work from all three faces.

- [ ] **Decide:** whether rules default to local or server-side when both are available. §7 currently prefers the server, while §14 lists it as open.
- [ ] Rule model (conditions, actions, exceptions) compiled to Sieve
- [ ] Local rules engine in `finchpostd`
- [ ] Server-side rules through ManageSieve
- [ ] Dry run: `finchpost rule test`
- [ ] GUI rule editor
- [ ] Rule-driven "important first" view (§3)
- [ ] Raw Sieve for power users

## M5: Polish

Done when: the first public release is out.

- [ ] **Decide:** whether JMAP should move earlier. §6 gives it the same priority as IMAP, but it is scheduled here.
- [ ] JMAP
- [ ] Multiple accounts
- [ ] Snooze, schedule send
- [ ] Quick Steps
- [ ] Search folders
- [ ] Auto-approve allowlists for sends, by exact recipient address (§8)
- [ ] Signed installers on all three platforms (Apple notarisation, Windows certificate)

## Later

- CalDAV and CardDAV
- Gmail and Microsoft 365 through a user-supplied OAuth client
- PGP and S/MIME

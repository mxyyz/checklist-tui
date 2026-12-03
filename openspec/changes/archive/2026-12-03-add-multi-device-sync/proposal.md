# Proposal

## Why

checklist keeps its tasks in a single local SQLite file, so a user working on
more than one machine has no way to keep one shared task list. Sync lets
several machines share one list without a cloud account: every device keeps a
full offline copy, a per-column CRDT engine merges concurrent edits, and a
small self-hosted relay is the only meeting point.

The feature is fully built on the fork's `sqlite-sync` branch (7 commits), but
against a 93-commit-old base. `origin/main` has since gained a versioned
migration system, a relational `tag` table, a `ConfigDir` abstraction, a test
suite and CI. This change re-imagines the feature as a lightweight,
upstream-shaped contribution on top of current `main`, keeping changes to
origin's code to the minimum the feature needs, and captures the already-built
work in spec form so it can be archived as a normal OpenSpec change.

## What Changes

- **New workspace crates** (additive, no origin code touched):
  - `crates/checklist-sync` — canonical synced-table schema, thin wrapper over
    the `sqlite-sync` (cloudsync) CRDT extension, CKS1 wire framing, relay
    client, per-device watermarks, checksum-verified extension download.
  - `crates/checklist-relay` — small axum server (`/v1/pull`, `/v1/push`,
    `/v1/health`), bearer-token auth, Containerfile. Self-hosted; not part of
    the app's CI.
- **Sync is opt-in and off by default.** A new `sync` section in
  `config.json`; nothing loads, dials or behaves differently until
  `sync.enabled = true`. Databases that never enable sync keep origin's
  schema and behavior untouched.
- **Tags sync.** The relational `tag` table is part of the synced payload, so
  tag assignments appear on every device; concurrent tag additions on
  different devices both survive. In the sync-shaped schema the tag table
  drops its foreign-key cascade (the app deletes tag rows explicitly), which
  the CRDT vendor documents as the compatible arrangement.
- **Optional settings and theme sync**: `sync.settings` and `sync.theme`
  config options (both default off) sync the display filter, sort order and
  theme between devices through the same machinery. Per-device data (database
  path, config directory, sync settings themselves, token and extension
  paths) never syncs.
- **New `checklist sync` subcommands**: `install` (download + verify the CRDT
  extension), `status` (config and state, no network), `now` (one sync round).
- **Sync-shaped schema migration lives in the sync crate**, outside origin's
  migration chain. It runs when sync is first enabled (or on open for a
  database that already carries CRDT tracking), converging any starting shape
  — origin's legacy schema, origin's current schema, or a fork-era synced
  database — to the sync-compatible shape: TEXT ids stored as text, DEFAULTs
  on NOT NULL columns, TEXT date columns, text task ids in `tag`. A backup
  (with WAL sidecars) is taken before any rewrite. Origin's own migration
  chain, backup naming, and every never-synced database are untouched.
- **TUI status indicator**: a right-edge chip (`sync HH:MM`, `...`, `offline`,
  `!`), a background sync worker thread, and an event loop that polls at
  250 ms instead of blocking on a keypress (required so status can update and
  pulled changes can repaint while idle). Config saves become
  write-only-when-changed to compensate for the faster loop.
- **`wipe --hard` is refused while CRDT tracking is enabled** on the database;
  soft wipe propagates to every synced device via tombstones.
- **Validation harness**: `scripts/validate-sync.sh` + `scripts/lossy-proxy.py`
  drive the real binary against a live relay, including a
  kill-mid-sync/dropped-response scenario. Requires a deployed relay, so it
  runs manually rather than in CI.

Out of scope, deliberately (minimal divergence from origin):

- Config and theme *files* remain per-device files; only the settings they
  produce sync (opt-in, via the synced `preferences` table).
- No relay hosting story in the repo's CI; the relay is user-deployed
  (Containerfile + docs are provided).
- No platform support beyond Linux x86_64 for the extension download (the
  upstream extension release used today ships that target).

## Capabilities

### New Capabilities

- `multi-device-sync`: keeping one shared task list across several machines —
  opt-in activation, CRDT merge semantics (tasks, tags, and optionally
  settings/theme), the sync round and its watermarks, sync-shaped schema
  migration, safety guards, TUI status reporting, relay transport,
  configuration and extension install.

### Modified Capabilities

(none — the project has no existing specs)

## Impact

- **New code**: `crates/checklist-sync/**`, `crates/checklist-relay/**`,
  `src/backend/sync.rs`, `src/display/sync_status.rs`, `scripts/validate-sync.sh`,
  `scripts/lossy-proxy.py`, `docs/sync.md`. The sync-shaped schema migration
  lives in `checklist-sync`, not in `migrations/`.
- **Modified origin code (kept to the minimum the feature needs)**:
  `src/backend/config.rs` (new `sync` config section; reuses origin's
  `expand_tilde`), `src/backend/database.rs` (dual-form id predicates and
  lenient id reads so blob and text ids both work, sync connection helper,
  `wipe --hard` guard), `src/backend/import.rs` (source opened as-is, never
  migrated), `src/main.rs` (`sync` subcommand on origin's `ConfigDir` CLI),
  `src/display/tui.rs` (poll loop, worker, exit sync), `src/display/render.rs`
  (status chip), `Cargo.toml` (workspace members, `rusqlite` `load_extension`
  feature).
- **Dependencies**: `ureq`, `sha2`, `tempfile`-free tar extraction in
  `checklist-sync`; `axum`, `tokio`, `tracing` in `checklist-relay`. The CRDT
  extension binary itself is downloaded and checksum-verified at
  `checklist sync install` time, never vendored (MIT crate / ELv2 extension
  licensing).
- **Database**: sync-enabled databases upgrade to the sync-shaped schema when
  sync is first enabled (backup first); the relational `tag` table keeps its
  rows and gains text task ids; never-synced databases are untouched.
- **CI**: origin's workflow gains the workspace in `cargo build/test` for free;
  the sync harness stays out of CI (needs a live relay).

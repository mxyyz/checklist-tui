# Tasks

Work marked `[x]` is already built on the fork's `sqlite-sync` branch
(`8351a37..08a6786`) and replays in the rebase; work marked `[ ]` is the
re-imagining work this change adds. Verify each `[x]` item after the rebase
rather than re-doing it.

## 1. Rebase onto origin/main

- [x] 1.1 Fast-forward `fork/main` to `origin/main` and create a working
  branch from it. Verify: `git log --oneline -1` matches `origin/main`.
- [x] 1.2 Replay the 7 fork commits onto `origin/main` with
  `git rebase origin/main`, resolving per the design's disposition table
  (D8): regenerate `Cargo.lock` at each stop (never hand-merge), let
  `08a6786` drop out, take `0968049`'s thrash fix and token parsing but drop
  its `expand_tilde` (main already has it). Verify: `git status` clean, no
  conflict markers, `cargo check --workspace` passes.
- [x] 1.3 Squash or reorder commits so the series reads as a reviewable
  upstream PR (crates + schema migration + client integration + harness +
  docs). Verify: `git log --oneline origin/main..HEAD` shows the planned
  series; `cargo build --workspace` still passes.

## 2. Sync-shaped migration and synced tables (in `checklist-sync`)

- [x] 2.1 Spike: confirm `cloudsync_init('tag')` accepts the composite PK
  (`task_id, tag`) on the pinned extension version. Verify: manual extension
  session — create the sync-shaped tag table, init, insert, pull chunks
  non-empty. (Fallback per design D3 if rejected: synthetic UUID PK +
  UNIQUE(task_id, tag).)
- [x] 2.2 Rework `checklist-sync/src/migrate.rs` as the shape-aware,
  out-of-chain migration: converge origin-v0, origin-v1, and fork-era-synced
  shapes to the sync shape (blob→text ids in `task` and `tag`, `tags TEXT`
  folded into relational `tag` for fork-era DBs, DEFAULTs on NOT NULL
  columns, TEXT dates, tag FK dropped in the sync shape). Move the migration
  marker off `user_version` to a `checklist_sync_state` key. Verify: unit
  tests per starting shape assert convergence, row/tag survival, text ids.
- [x] 2.3 Keep the migration opt-in: it runs when sync is first enabled or on
  open of a CRDT-tracked database, and never on a never-synced database.
  Verify: unit test — a fresh origin-shape DB with sync disabled opens with
  zero schema changes (compare `sqlite_master` + `user_version` before/after).
- [x] 2.4 Backup before rewrite stays: timestamped copy with `-wal`/`-shm`
  sidecars next to the DB, location printed. Verify: unit test on a WAL-mode
  fixture asserts all three files exist after migration.
- [x] 2.5 Dual-form id handling in the app: write predicates and tag joins
  accept both blob and text ids (`id = ?1 OR id = ID_TO_TEXT(?1)`), reads
  lenient. Verify: origin's `tests/migrate.rs`, `tests/import.rs`,
  `tests/wipe.rs` pass unchanged; new unit test writes a task pre-sync-shape
  and reads it post-migration.
- [x] 2.6 Add the synced `preferences` table (`key TEXT PRIMARY KEY, value
  TEXT NOT NULL DEFAULT ''`) to the sync-shaped schema, CRDT-initialized
  alongside `task` and `tag`. Verify: unit test — keys written on one DB,
  chunks pulled and applied on another, values converge.
- [x] 2.7 App-level tag cascade in the sync shape: `delete_task_in_db` and
  the soft-wipe path delete tag rows explicitly when the DB is sync-shaped
  (non-sync DBs keep origin's FK cascade), so tag tombstones propagate too.
  Verify: unit test — delete a tagged task on a sync-shaped DB, assert zero
  tag rows remain; soft wipe on a sync-shaped DB leaves no tag rows and other
  devices converge to empty after sync.

## 3. Client integration on main's abstractions

- [x] 3.1 Add `SyncConfig` (serde-defaulted, with `settings`/`theme` toggles)
  to main's `Config`, path resolution reusing main's `expand_tilde`, and the
  token/extension/ca path helpers. Verify: `cargo test` — pre-sync config
  fixture parses with sync disabled; `--config-dir` works for `sync status`.
- [x] 3.2 Add the `checklist sync` subcommand tree (`install` / `status` /
  `now`) on main's CLI shape. Fix the two stale
  `checklist sync install-extension` strings to `checklist sync install`.
  Verify: `checklist sync status` prints config without network; `--help`
  shows the three actions.
- [x] 3.3 Port `src/backend/sync.rs` (attach/open/status/now/install) to
  `ConfigDir`, including the sync connection helper and the trigger to run
  the sync-shaped migration on first enable. Verify: `checklist sync now`
  against a live relay pushes and pulls; `checklist sync now` with relay down
  exits 0 with the offline message.
- [x] 3.4 Re-implement the `wipe --hard` guard as a `sqlite_master` probe for
  the cloudsync config table (works with the extension missing). Verify: new
  unit test — a CRDT-tracked database without the extension file refuses
  `wipe --hard` with the alternatives message; a clean database still wipes.
- [x] 3.5 Confirm `import` opens sources as-is (never migrates them) and the
  memory bootstrap path is not sync-shaped. Verify: origin's import tests
  pass; `checklist --memory` task add + list works.
- [x] 3.6 Settings/theme sync wiring: on startup and after pulls, apply
  `preferences` keys to the in-memory config/theme when their toggles are on;
  write keys on change. Verify: unit test — settings toggle on, change display
  filter, sync, second device applies it; toggle off leaves the key unwritten.

## 4. TUI integration

- [x] 4.1 Port `src/display/sync_status.rs` (worker, states, chip labels,
  250 ms poll, request coalescing, reload on pulled rows) onto main's TUI.
  Verify: TUI stays responsive with a slow relay; chip shows offline when
  relay is down; pulled rows appear without a keypress.
- [x] 4.2 Apply the write-only-if-changed config save (serialize + compare
  against last written). Verify: unit test — idle TUI loop produces no
  config writes; changing a setting writes once.
- [x] 4.3 Port the exit-sync sequence: restore terminal first, 3 s bound,
  300 ms announce threshold with outcome lines, `on_exit: false` skips.
  Verify: quit with relay up exits silently; quit with relay down exits
  within ~3 s with the kept-locally message; terminal is sane after.

## 5. Relay and workspace

- [x] 5.1 Replay the `checklist-relay` crate (endpoints, bearer auth, health,
  Containerfile, README). Verify: relay starts against a temp DB, health
  returns ok, pull/push with a token round-trips a batch.
- [x] 5.2 Replay the `checklist-sync` crate (schema with `tag` and
  `preferences` constants, cloudsync wrapper, wire, state, relay client,
  install, shape-aware migration). Verify: its unit tests (wire
  roundtrip/reject, token parsing shapes, per-shape migration) pass.
- [x] 5.3 Add `ureq`/`sha2` to `checklist-sync` and `axum`/`tokio`/`tracing`
  to `checklist-relay` in the workspace; add `load_extension` to rusqlite's
  feature list. Verify: `cargo build --workspace` clean;
  `cargo clippy --all-targets -- -D warnings` clean.

## 6. Validation harness and docs

- [x] 6.1 Replay `scripts/validate-sync.sh` + `scripts/lossy-proxy.py`,
  reworked from the deleted `--test` flag to per-run `CHECKLIST_CONFIG_DIR`
  temp dirs, with added phases for tag sync and settings sync. Verify: full
  harness green against a deployed relay (phases 0–8 plus the new phases),
  including the dropped-response phase asserting an unchanged push
  watermark and exit 0 offline.
- [x] 6.2 Rewrite `docs/sync.md` for the merged world: main's config dir and
  backup story, the out-of-chain sync migration (and what a fork-era device
  does), tag/settings/theme sync and their toggles, the stale-command-name
  fix. Verify: doc read-through; commands in the doc match the CLI.
- [x] 6.3 Update CI path filters if needed (`crates/**`, `scripts/**` are not
  in origin's filter today) — decision: leave origin's filter untouched to
  minimize divergence, note the limitation in docs. Verify: `git diff
  origin/main -- .github/` is empty.

## 7. Final verification

- [x] 7.1 Run origin's full suite: `cargo test --workspace`,
  `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`. Verify:
  all green.
- [x] 7.2 End-to-end sanity: two config dirs, one relay; device A creates
  and pushes, device B pulls; concurrent different-column edits both
  survive; tags propagate; settings sync applies when toggled on; delete
  propagates with its tags; `wipe --hard` refused on synced DB. Verify:
  observed against a live relay (or the harness phases covering these).
- [x] 7.3 Push the rebased branch to the fork and open (or stage) the
  upstream PR with the series and a summary pointing at docs/sync.md.
  Verify: PR diff against `origin/main` contains no merge commits and no
  conflict markers.

## Workflow follow-up

- After tasks 1–7 land: `openspec archive add-multi-device-sync` to fold the
  delta spec into `openspec/specs/multi-device-sync/` and record the
  capability. Commit `openspec/` (currently untracked) together with the
  change artifacts.
- The harness (task 6.1) needs a deployed relay, a token, the extension and
  `sqlite3`/`python3`; budget a manual session for it.

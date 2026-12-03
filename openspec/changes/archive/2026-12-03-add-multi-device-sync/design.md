# Design

## Context

The feature is already built on the fork's `sqlite-sync` branch, but against a
merge-base 93 commits behind `origin/main`. This change is a re-imagining: the
same feature as a lightweight series on top of current `main`, changing
origin's code as little as the feature needs. See proposal.md for motivation
and scope.

What main gained since the merge-base, and how sync adapts to each:

```
      origin/main (v0.1.9)                     this change
  ┌────────────────────────────────┐   ┌─────────────────────────────────┐
  │ rusqlite_migration chain       │   │ sync-shaped migration INSIDE      │
  │ (user_version, snapshots)      │──▶│ checklist-sync; origin's chain    │
  │                                │   │ and never-synced DBs untouched    │
  │ relational tag table + FK      │   │ tag syncs too; FK cascade moved   │
  │ ConfigDir + --config-dir       │   │ to an explicit app-level delete   │
  │                                │   │ sync config/CLI re-based onto it   │
  │ blocking event loop, per-key   │   │ 250 ms poll + worker + write-    │
  │ config save                    │   │ only-if-changed (feature needs    │
  │                                │   │ it; supsumes old behavior)        │
  │ black-box test suite + CI      │   │ sync wiring covered by unit      │
  │                                │   │ tests; live-relay harness stays   │
  │                                │   │ manual                            │
  └────────────────────────────────┘   └─────────────────────────────────┘
```

The fork's `src/backend/sync.rs`, `src/display/sync_status.rs`, and the two
new crates replay almost verbatim; the semantic work is the sync-shaped
migration (now out-of-chain) and the integration points.

## Goals / Non-Goals

Goals:

- Same externally observable feature as the fork built, plus tags and optional
  settings/theme sync: opt-in multi-device sync, per-column CRDT merge,
  self-hosted relay, TUI chip, safety guards.
- Minimal divergence from origin: additive crates, an opt-in migration that
  lives in the sync crate (never-synced databases untouched), small surgical
  edits to origin's modules.
- Rebase mechanics: replay onto `origin/main` so the result is a clean,
  reviewable, upstream-mergeable series.

Non-Goals:

- Replacing main's migration system, backup naming, or `tag` table for
  non-sync users.
- A vendored extension binary (licensing + MIT-only crate install).
- CI coverage of the live-relay harness.
- Platform support beyond Linux x86_64 for the extension download.
- Syncing the config *files* themselves (`config.json`, `theme.toml`); only the
  settings they produce sync, through the database.

## Decisions

### D1: The sync-shaped migration lives in the sync crate, outside origin's chain

The fork minted its own `PRAGMA user_version = 1` for the sync-compatible
schema; main's migration chain owns the same pragma (v1 = tags migration,
released v0.1.9). Two "version 1"s with different meanings cannot coexist —
but the fix is not to put sync's schema into origin's chain. The CRDT shape
only matters to sync users (this fork has exactly one), so the migration is
**fork-local**: `checklist-sync` keeps its own runtime migration, triggered when
sync is first enabled on a database (and on open for databases that already
carry CRDT tracking), converging any starting shape:

- **origin-v0**: pre-tags-migration schema, `tags TEXT` in `task`, blob ids
  (apply origin's v1 transformation, then the sync shape).
- **origin-v1**: current main schema, relational `tag`, blob ids.
- **fork-era synced**: sync-shaped `task` with in-table `tags TEXT` and
  `user_version` claimed by the fork's old migration.

The migration version marker moves off `user_version` (main owns that pragma)
to a sync-owned bookkeeping key — the existing `checklist_sync_state` table
is the natural home. Consequences:

- Never-synced databases: byte-for-byte origin behavior; no migration, no
  backup folder, nothing.
- Origin's chain, `SCHEMA_RELEASE_HISTORY`, snapshot naming: untouched.
- The sync crate stays the single place that spells the sync-shaped schema
  (`schema.rs`), and its runtime migration is shape-aware rather than
  version-blind so all three starting shapes converge.

Alternatives considered: sync schema as migration v2 in origin's chain
(rejected this round — it makes every upstream user's database traverse a
sync-only transformation, which upstream does not need); keep two meanings on
`user_version` (rejected: correctness hazard); fold tags back into
`task.tags` (rejected: reverts origin's released v0.1.9 data model).

### D2: One migration, two tables, blob→text everywhere

`add_to_db` binds `task.get_id()` (a `Uuid`), which rusqlite's `uuid` feature
serializes as a 16-byte blob; origin's schema declares `id TEXT`, so ids on
disk are blobs under a TEXT declaration. The sync migration converts
`task.id` blobs to hyphenated text with the fork's SQL `ID_TO_TEXT`
expression, and — because `tag.task_id` holds the same blobs — rebuilds
`tag` in the same transaction with text task ids, keeping every row.

App-side, the id story stays **dual-form until sync migrates the database**:
write predicates accept both blob and text (`WHERE id = ?1 OR id = ID_TO_TEXT(?1)`),
reads use the fork's lenient blob-or-text handling. Non-sync databases keep
behaving exactly as origin does today (blob ids); sync-migrated databases
hold text ids. After migration, sync-shaped writes bind
`task.get_id().to_string()`.

Alternatives: bind ids as text at the app layer for everyone (rejected: an
upstream-visible behavioral change to every database for a sync-only need);
drop tag rows on migration (rejected: destroys user data).

### D3: `task` and `tag` both sync; FK cascade moves to the app

Tags are part of the shared list, so the `tag` table joins the synced set.
Two CRDT constraints shape the design:

1. **The FK cascade cannot ride along.** CRDT merges apply per column (now
   batch-merged per row upstream) and may temporarily assign DEFAULTs; the
   vendor explicitly recommends application-level cascade logic over
   database-level `CASCADE`, and a tombstoned parent would make an arriving
   tag row violate the FK and fail the merge. In the sync-shaped schema the
   tag table declares no FK; `delete_task_in_db` deletes tag rows explicitly
   (one extra statement, safe in both shapes since non-sync DBs keep the
   cascade).
2. **Composite PK is fine.** The vendor documents composite-PK support
   (per-key arguments in declaration order, mixed types on PostgreSQL);
   `tag (task_id, tag)` initialises with plain `cloudsync_init('tag')`. A
   confirmatory spike covers this in task 2.1 before the rest builds on it.

Concurrent tag additions on different devices merge as independent row
inserts — both survive; that is the per-row CRDT behavior, no extra design.

Settings and theme sync ride the same machinery: a synced `preferences`
key-value table (`key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT ''`)
carries the display filter, sort order, and (when `sync.theme` is on) the
serialized theme definition. `sync.settings` / `sync.theme` config toggles
(default off) gate which keys are written and applied. Payloads are
table-agnostic, so the relay and wire format need no changes. Per-device
settings (db path, config dir, the sync section itself) are simply never
written to the table. Conflict resolution comes free: last-writer-wins per
key via the CRDT.

Alternatives: sync config/theme *files* (rejected: paths differ per device;
the DB is the shared substrate); per-table relays or protocol extensions
(rejected: unnecessary — payload chunking is table-agnostic).

### D4: `sync` config on main's `Config`/`ConfigDir`; CLI on main's shape

`SyncConfig` (serde-defaulted, all fields defaulted) becomes a `#[serde(default)]`
field on main's `Config`, so pre-sync configs parse. It gains the two new
toggles, `sync.settings` and `sync.theme` (both default off). Path resolution
(`token_path`, `extension_path`, `ca_path`) reuses main's `expand_tilde` —
the fork independently added the same function; on rebase the fork's copy
drops. `checklist sync` hangs off main's `Commands` enum; `--memory` and
`--config-dir` apply to sync as they do to other commands.

The validation harness moves from the fork's `--test` flag (deleted on main)
to `CHECKLIST_CONFIG_DIR` per run — strictly better, no shared mutable
`test.config.json` to save/restore.

### D5: 250 ms poll loop + worker; config write-only-if-changed

The event loop must service the sync worker without blocking on a keypress;
main's `event::read()` loop cannot. The fork's design replays: dedicated worker
thread with its own `Connection`, mpsc messages to the UI, 250 ms poll,
coalesced requests while a round is running. Because a polling loop would
otherwise rewrite `config.json` four times a second, config saves become
serialize-and-compare (write only when the JSON differs). This supersedes
main's per-keypress save with a strictly better behavior and is the one
TUI-invasive change the feature needs.

### D6: `wipe --hard` guard via schema probe, not function probe

The fork's guard calls `cloudsync_is_enabled`, which requires the extension
loaded. On main, hard-wipe tests run without the extension installed — the
guard would silently pass and drop a CRDT-tracked table. The guard is
re-imagined as a `sqlite_master` probe for the extension's cloudsync config
table (present iff `cloudsync_init` ever ran, independent of the extension
being loadable now), so it fires on once-synced databases even when the
extension file is missing.

### D7: Extension install stays out-of-tree, pinned + verified

Unchanged from the fork: pinned version + SHA-256, verify-before-write,
temp-then-rename. Error strings are updated to the real subcommand name
(`checklist sync install`, not the stale `install-extension` from two fork
strings). Containerfile pins the same version pair; bumping one requires
bumping the other.

### D8: Rebase mechanics for the upstream PR

Replay the fork's commits onto `origin/main` (after first fast-forwarding
`fork/main`), consolidating where the semantic decisions live in one place:

```
git rebase origin/main sqlite-sync   (resolve per-commit; regenerate Cargo.lock)
```

Consolidation plan (per fork commit → outcome on rebase):

| Fork commit | Disposition |
|---|---|
| `97e327c` relay + sync crate | replays; workspace members added to main's `Cargo.toml` |
| `ce55835` schema migration | becomes migration v2 + id-binding edits (D1/D2); fork's migrate.rs dropped |
| `7c7cf0a` client integration | replays onto `ConfigDir`; `--test` → n/a; harness config-dir fix from D4 |
| `2d9ca7c` validation harness | replays; harness env-driven via `CHECKLIST_CONFIG_DIR` |
| `0968049` config fixes | `expand_tilde` drops (main has it); thrash fix + token parsing replay |
| `50a3c45` exit sync | replays as-is |
| `08a6786` fix Cargo.toml | **drops out entirely** — main already fixed both lines |

The upstream PR is this series with per-commit messages intact; no merge
commits. For upstream review, the series can also be squashed to fewer
commits if maintainers prefer (their history shows squash-merged PRs).

## Risks / Trade-offs

- [Relay not in CI] → the harness documents its prerequisites and is runnable
  against any deployed relay; unit tests cover wire/migrate/token logic;
  relay handler tests would be a follow-up.
- [Composite-PK `cloudsync_init('tag')` unverified on this extension version]
  → confirmatory spike as task 2.1 before anything builds on it; fallback if
  it surprises us: synthetic UUID PK on the sync-shaped tag table with a
  UNIQUE constraint on (task_id, tag).
- [Sync-shaped schema drift between devices] → same hazard the fork had:
  the canonical schema lives in `schema.rs`, and the relay rejects mismatched
  schema hashes; a second synced table raises the stakes only slightly since
  both tables are defined in the same constant set.
- [Settings/theme sync couples config.json to DB state] → the `preferences`
  table is written only when its toggles are on; keys are read on startup and
  after pulls, never pushed from the config file itself, so no loop.
- [Two id forms in flight] → dual-form predicates are the price of leaving
  never-synced databases untouched; both forms are covered by origin's test
  suite plus new dual-form unit tests.
- [Poll loop costs CPU vs blocking loop] → 250 ms `event::poll` is negligible;
  measured by the fork and in line with common TUI practice.
- [Extension download pin goes stale] → version constant + checksum in one
  place, Containerfile mirrors it; bumping is a two-line PR.

## Migration Plan

1. Apply the series onto `origin/main` (rebase, per D8).
2. Never-synced databases: nothing happens at any step.
3. On enabling sync: the sync crate's migration converges the database to
   the sync shape (backup first, including WAL sidecars) and initializes
   CRDT tracking on `task` and `tag` (plus `preferences` if a settings/theme
   toggle is on).
4. Relay database: run the new relay once against its DB to apply the same
   sync-shaped migration before any client syncs — a mismatched schema hash
   gets rejected otherwise.
5. Rollback: disable sync in `config.json`; restore the pre-sync backup; the
   database is then at its pre-sync shape (schema-hash mismatch with the
   relay until re-enabled, which is the expected state of an unsynced device).

## Open Questions

- None blocking. The fork's stale `install-extension` strings (two files) are
  folded into the series as fix-ups rather than left as a separate decision.

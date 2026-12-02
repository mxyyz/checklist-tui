# Multi-device sync

checklist keeps its tasks in SQLite. Sync makes several machines share one task
list without a cloud account, using [sqlite-sync](https://github.com/sqliteai/sqlite-sync)
as a CRDT engine and a small self-hosted relay as the meeting point.

It is **off by default**. Nothing is loaded, dialled or written differently until
you turn it on - and a database that has never synced behaves byte-for-byte
like a build without this feature, including its schema version.

## How it works

Every device keeps a full local copy and works offline. Each edit is recorded
per column, not per row, so two devices editing different fields of the same task
both keep their change. When a device reaches the relay it pushes what it wrote
and pulls what it has not seen.

The relay stores the authoritative database and merges. It is a transport, not
an authority: the CRDT decides what a merge means.

The vendor's own sync service is deliberately not used. Its endpoint is compiled
into the extension, and even its "self-hosted PostgreSQL" mode expects your
database - and its connection string - to be registered in a hosted dashboard,
which would mean a publicly reachable database. Only the documented payload
primitives are used, so nothing leaves your network.

Tasks, their tags, and (if you opt in) your display settings and theme all
travel the same way.

## Setting up a device

1. **Install the extension.** It is fetched from the pinned upstream release and
   checksum-verified before anything is written:

   ```
   checklist sync install
   ```

   The binary is not vendored into this repository: checklist is MIT, the
   extension is Elastic License 2.0 (with an open-source grant that covers this
   use), and keeping them apart means an install of the crate is MIT-only.

2. **Store the relay token**, readable only by you. `checklist` refuses a token
   file that others can read:

   ```
   install -m 600 /dev/null ~/.config/checklist/sync-token
   printf '%s' '<token>' > ~/.config/checklist/sync-token
   ```

   The file may hold the bare token, a `CHECKLIST_RELAY_TOKEN=<token>` line (as
   the relay's `.env` does), or a whole dotenv file - whichever is easiest to
   drop in place.

3. **Turn sync on** in `~/.config/checklist/config.json`:

   ```json
   "sync": {
     "enabled": true,
     "endpoint": "https://checklist-sync.homelab.internal",
     "on_start": true,
     "on_exit": true,
     "interval_secs": 0
   }
   ```

4. **Check it:**

   ```
   checklist sync status
   checklist sync now
   ```

### Settings

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Master switch. |
| `endpoint` | `""` | Relay base URL. |
| `token_path` | `<config>/sync-token` | File holding the bearer token. |
| `extension_path` | `<config>/cloudsync.so` | Where the extension lives. |
| `ca_path` | unset | PEM bundle to trust instead of the system store. |
| `on_start` | `true` | Sync when the TUI opens. |
| `on_exit` | `true` | Sync when it closes (waits up to 3s). |
| `interval_secs` | `0` | Periodic sync while open. `0` disables. |
| `timeout_secs` | `15` | Per-request timeout. |
| `settings` | `false` | Also sync the display filter and sort order. |
| `theme` | `false` | Also sync the theme (`theme.toml`). |

### Settings and theme sync

`settings` and `theme` are off unless you turn them on, and they stay
independent: a device with `settings: false` never reads *and* never writes the
settings key, so two devices that disagree about a toggle cannot fight over the
value.

With a toggle on, the synced table is the transport between devices:

- On startup and after every pull, a value that changed remotely is applied to
  the in-memory config (and persisted, like any settings change) or theme
  (written back to `theme.toml`).
- A value this device last published or adopted is "ours, unchanged" and is
  never re-applied - so a hand edit between runs (say, editing `theme.toml`
  directly) wins over the stale row and is published as this device's new truth.
- A device that never turned the toggle on sees no rows and writes none.

## The status indicator

The status bar shows a chip on the right, and only when sync is on:

| Chip | Meaning |
|---|---|
| `sync 14:32` | Last successful sync. |
| `sync ...` | In progress. |
| `sync offline` | Relay unreachable. Local edits are safe and go out later. |
| `sync !` | Something is wrong - run `checklist sync now` to see it. |

`offline` is normal, not a warning. A sleeping server or a dropped network costs
nothing because every device is fully usable on its own.

## Things worth knowing

**The schema must match everywhere.** Peers exchange a schema hash and a
mismatch makes the relay reject payloads. Changing the `task` table means
`cloudsync_begin_alter` -> migrate the relay *and every device* ->
`cloudsync_commit_alter`. The canonical schema lives in exactly one place,
`crates/checklist-sync/src/schema.rs`.

**The sync migration is out of the main chain, and opt-in.** The tables sync
needs (text ids, defaults on every `NOT NULL` column, the synced `tag` and
`preferences` tables) are set up by a separate migration that runs after the
main one, only when sync is enabled - and it never touches `PRAGMA user_version`,
which the main migration chain owns. A database that never syncs keeps the
exact schema (and version number) a build without this feature would have.

**The first sync of an existing database rewrites it, and backs it up first.**
Converting ids to text and giving columns defaults moves real rows; a
timestamped copy (`checklist.sqlite.bak-<timestamp>`, plus its `-wal`/`-shm`
sidecars) is written next to the database first. The main migration chain keeps
its own snapshots in `checklist-migration-snapshots/` before its own upgrades.
An empty database is not backed up - there is nothing to lose.

**A database written by the fork era converges.** Old fork databases (task ids
in a `tags` text column, blob ids, cloudsync triggers) are detected by shape
and converge with the same end state as everything else: their tags fold into
the synced `tag` table, the stale triggers are rebuilt, history survives.

**Deleting a task deletes it everywhere.** Tombstones propagate like any other
change, and the task's tags go with it. `checklist wipe` therefore empties every
synced device - the confirmation prompt is not being dramatic.

**`checklist wipe --hard` is refused while the database is sync-tracked.** The
guard reads the schema (`sqlite_master`), not the extension, so the refusal
holds even if the extension file has gone missing. Dropping the table would
destroy the state every other device's history is anchored to.

**Once a database has been synced, the extension must stay installed.** The CRDT
triggers call into it, so a build that cannot load it cannot write to that
database. `checklist sync install` puts it back.

**`import` never migrates its source.** Pointing it at a file only reads it,
including databases written before sync existed. A synced destination gets
sync attached before writing, so its triggers have the extension loaded.

## Adding another device

Install the extension, drop in the token, point it at the same endpoint, and run
`checklist sync now`. An empty database pulls the full history. There is no
registration step - a device identifies itself with a site id generated on first
use.

## Backup and restore

The relay's database is a single SQLite file (plus WAL sidecars) wherever you
deployed it. Stop the container before copying so the WAL is checkpointed, or
copy the file together with its `-wal` and `-shm` sidecars.

Losing the relay does not lose data: every device holds a full copy. A rebuilt
empty relay is repopulated by the first device that pushes, though each device
must reset its `push_watermark` for that:

```sql
DELETE FROM checklist_sync_state WHERE key = 'push_watermark';
```

## Rotating the token

Change `CHECKLIST_RELAY_TOKEN` in the relay's environment, restart it, then
update `sync-token` on each device. Devices with the old token report `sync !`
and keep working locally.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `sync offline` all the time | Server asleep, or off the network. Expected while it sleeps. |
| `relay rejected the sync token` | Token mismatch; compare with the relay's environment. |
| `invalid peer certificate: UnknownIssuer` | Device does not trust the relay's CA. Install the root, or set `ca_path`. |
| `relay did not return sync data` | Something HTML answered instead of the relay - usually a captive portal or a proxy. |
| `no such function: cloudsync_*` | Extension missing on a synced database. `checklist sync install`. |
| Error mentioning a path ending `.so.so` | The extension failed to load for another reason; SQLite retries with an extra suffix and reports that. Check `ldd` on the extension for missing libraries. |

## Validation

`scripts/validate-sync.sh` drives the whole system through the real binary: two
devices bootstrap and converge, concurrent edits to different columns both
survive, same-column conflicts pick one winner, deletes propagate with their
tags, settings rows land even on devices with the toggle off, an interrupted
sync (relay commits, client never hears back) leaves the push watermark
untouched and lands exactly once on retry, an unreachable relay stays
`offline` at exit 0, a third device converges on the whole history, and
`wipe --hard` is refused on a synced database.

```sh
RELAY=http://relay.internal:8464 scripts/validate-sync.sh
```

It needs the extension, the token file, and `sqlite3`/`python3` on PATH; every
device it creates lives in a throwaway temp dir.

Note that origin's CI path filter covers `src/**` but not `crates/**` or
`scripts/**`, so the sync crates and this harness are built and exercised
locally (the per-commit gates run the full workspace), not by that pipeline.

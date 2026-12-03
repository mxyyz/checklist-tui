# multi-device-sync Specification

## Purpose

Lets several machines keep one shared task list: every device holds a full
offline copy of the SQLite database, a per-column CRDT engine merges concurrent
edits, and a small self-hosted relay is the only meeting point. Everything is
opt-in; a device without sync behaves exactly as before.

## Requirements

### Requirement: Sync is opt-in and dormant by default
The system SHALL keep all sync activity off until the user sets `sync.enabled = true` in the configuration. While sync is disabled, the system SHALL NOT load the CRDT extension's network machinery, dial the relay, or change any write behavior, except that a database that has CRDT tracking enabled MUST remain writable (loading the extension locally when present).

#### Scenario: Fresh install with no sync config
- **WHEN** a user runs any checklist command on a fresh configuration with no `sync` section
- **THEN** no network connection is made, no relay is contacted, and behavior is identical to a build without sync

#### Scenario: Sync disabled on a once-synced database
- **WHEN** sync is disabled but the database has CRDT tracking from earlier use and the extension file is present
- **THEN** the database stays writable; writes succeed and no sync traffic occurs

### Requirement: Migration to the sync-compatible schema
When sync is first enabled on a database (or a database with CRDT tracking from earlier use is opened), the system SHALL bring the synced tables to the sync-compatible shape: task ids stored as canonical hyphenated UUID text, a DEFAULT on every non-primary-key NOT NULL column, date columns declared TEXT, and text task ids in the tag table. Databases that never enable sync SHALL NOT be migrated.

#### Scenario: Sync enabled on a current-schema database
- **WHEN** a user enables sync on a database at origin's current schema
- **THEN** the task and tag tables are rebuilt to the sync-compatible shape with task ids converted to hyphenated UUID text, and a timestamped backup is saved next to the database including WAL sidecars with its location reported

#### Scenario: Sync never enabled
- **WHEN** any checklist command runs on a database that has never enabled sync
- **THEN** the schema is untouched and behavior is identical to a build without sync

#### Scenario: Fresh database with sync enabled
- **WHEN** a new database is created with sync enabled
- **THEN** it is created directly in the sync-compatible shape with no backup, since nothing is rewritten

#### Scenario: Fork-era synced database
- **WHEN** a database synced by the fork-era build (sync-shaped task table with an in-table tags column) is opened by the merged build
- **THEN** it converges to the merged sync-compatible shape with tags moved to the relational tag table and no data loss

### Requirement: Sync migration backs up before rewriting
A migration that rewrites existing data SHALL take a backup of the database file (including its WAL sidecars) first and report the backup location to the user.

#### Scenario: Rewriting migration reports its backup
- **WHEN** the sync migration rebuilds tables that hold existing rows
- **THEN** a timestamped backup including WAL sidecars is saved next to the database and its location is printed

#### Scenario: Fresh database needs no backup
- **WHEN** sync is enabled on a brand-new database with no rows
- **THEN** no backup is taken, since nothing is rewritten

### Requirement: Tags sync between devices
Tag assignments SHALL be part of the synced payload: tags created or assigned on one device SHALL appear on every synced device, and tag additions made concurrently on different devices SHALL both survive synchronization. In the sync-shaped schema the tag table SHALL NOT declare a foreign-key cascade; deleting a task SHALL delete its tag rows explicitly.

#### Scenario: Tag created on one device
- **WHEN** a tag is assigned on device A and A syncs, then B syncs
- **THEN** the tag appears on the task on device B

#### Scenario: Concurrent tag additions
- **WHEN** device A and device B each add a different tag to the same task, then both sync
- **THEN** both tags are present on both devices

#### Scenario: Task deletion carries its tags
- **WHEN** a task with tags is deleted and the deletion syncs
- **THEN** the task's tag rows are deleted too, and no orphaned tag rows remain

#### Scenario: Soft wipe clears tags everywhere
- **WHEN** a user runs the soft wipe on a synced device and it syncs
- **THEN** other devices end with an empty task list and no tag rows

### Requirement: Settings and theme sync is optional
The system SHALL provide `sync.settings` and `sync.theme` configuration options, both default off. When `sync.settings` is on, the display filter and sort order SHALL sync between devices; when `sync.theme` is on, the theme definition SHALL sync. Per-device settings — the database path, the config directory, and the sync configuration itself — SHALL NOT sync.

#### Scenario: Settings sync enabled
- **WHEN** `sync.settings` is true and the user changes the display filter on device A, then both devices sync
- **THEN** device B shows the same display filter after its next sync

#### Scenario: Theme sync disabled by default
- **WHEN** a device syncs with `sync.theme` unset
- **THEN** no theme data is exchanged and each device keeps its own theme

#### Scenario: Sync config itself never syncs
- **WHEN** any sync round runs
- **THEN** the `sync` section of `config.json` (endpoint, token path, interval, toggles) is never part of the payload

### Requirement: Concurrent edits merge per column
When two devices edit different columns of the same task, the system SHALL keep both changes after synchronization. When both edit the same column, the CRDT engine SHALL converge on one winner on every device. Merged payloads SHALL be idempotent: re-applying an already-merged payload SHALL be a no-op, so a repeated or interrupted sync never duplicates data.

#### Scenario: Different columns of the same row
- **WHEN** device A sets a task's status and device B sets the same task's latest note, then both sync
- **THEN** both devices converge with both changes present on the task

#### Scenario: Same-column conflict converges
- **WHEN** two devices set different names for the same task and both sync
- **THEN** every device shows the same single name and no duplicate task exists

#### Scenario: Repeated sync round
- **WHEN** a device runs `checklist sync now` twice with no edits in between
- **THEN** the second round reports nothing pushed and nothing pulled, and row counts are unchanged

### Requirement: Deletions propagate to every device
Deleting a task SHALL record a tombstone that propagates like any other change, so the task disappears from every synced device. A soft wipe SHALL therefore empty every synced device.
#### Scenario: Delete on one device
- **WHEN** a task is deleted on device A and A syncs, then B syncs
- **THEN** the task is gone on both devices and stays gone on a fresh third device

#### Scenario: Soft wipe propagates
- **WHEN** a user runs `checklist wipe` (soft) on a synced device and the device syncs
- **THEN** every other synced device ends up with the same empty task list after its next sync

### Requirement: Hard wipe is refused while CRDT tracking is on
The system SHALL refuse `checklist wipe --hard` while the database has CRDT tracking enabled, explaining that dropping the task table would destroy the state other devices' history is anchored to. The refusal message SHALL point at the soft wipe alternative.

#### Scenario: Hard wipe on a synced database
- **WHEN** a user runs `checklist wipe --hard` on a database with CRDT tracking enabled
- **THEN** the command refuses with a message naming the alternatives (soft wipe or disabling sync) and makes no schema change

#### Scenario: Hard wipe on a never-synced database
- **WHEN** a user runs `checklist wipe --hard` on a database without CRDT tracking
- **THEN** the hard wipe proceeds as before

### Requirement: A sync round is push-then-pull with site filtering
One sync round SHALL first push only the changes this device authored since its stored push watermark, then pull changes after its stored pull watermark that did not originate at this device's own site. A device SHALL NOT receive its own changes back from the relay.

#### Scenario: Push what I authored
- **WHEN** a device has both authored edits and merged edits from elsewhere, and it syncs
- **THEN** only the authored edits are sent to the relay and the merged edits are not re-sent

#### Scenario: Empty device bootstrap
- **WHEN** a fresh device with an empty database points at the same relay and syncs
- **THEN** it receives the full history and ends with a task list matching the existing devices, with no registration step

### Requirement: Watermarks only advance after durable work
The push watermark SHALL advance only after the relay has accepted the batch; the pull watermark SHALL advance only after every pulled chunk has been durably applied. Any interruption at any point SHALL cost a repeat of the work, never a gap.

#### Scenario: Response dropped mid-sync
- **WHEN** a sync round pushes a change but the relay's response is lost (for example, a proxy drops the connection after committing)
- **THEN** the device reports offline, its push watermark is unchanged, the local task is intact, and the next round re-sends the change exactly once with no duplicate on any device

#### Scenario: Sync interrupted between chunks
- **WHEN** a pull is interrupted after applying only part of the batch
- **THEN** the pull watermark stays at its pre-round value and the next round re-applies the full batch idempotently

### Requirement: Offline is quiet, failure is loud
An unreachable or unresponsive relay (connection refused, timeout, HTTP 502-504, or a non-sync answer such as an HTML page) SHALL be reported as offline: quiet, non-failing, local edits kept, exit code 0. A relay that answers but refuses (HTTP 401/403, other unexpected status, or a malformed sync response) SHALL be reported as a failure with a message that names the cause.

#### Scenario: Relay asleep
- **WHEN** the relay machine is asleep or off the network and the user runs `checklist sync now`
- **THEN** the command reports offline, keeps all local edits, and exits with code 0

#### Scenario: Wrong token
- **WHEN** the relay answers HTTP 401 for the stored token
- **THEN** the sync is reported as failed with a message pointing at the token file

#### Scenario: Wake page instead of relay
- **WHEN** an HTML page answers where the relay was expected
- **THEN** the sync is reported as offline rather than crashing or misparsing

### Requirement: Relay is an authenticated transport
The relay SHALL expose a pull endpoint (GET) and a push endpoint (POST) that both require a bearer token, and an unauthenticated health endpoint that reports ok only when the database and CRDT extension are live. The relay SHALL keep no per-device state: each request carries the requesting site's id and watermark, and the relay holds one authoritative database and merges.

#### Scenario: Pull without token
- **WHEN** a client calls the pull endpoint without the bearer token
- **THEN** the relay answers HTTP 401 and no data is returned

#### Scenario: Health proves liveness
- **WHEN** the health endpoint is queried while the relay is up and the extension loaded
- **THEN** it answers ok with the cloudsync version, and a validation harness can use it as a readiness gate

### Requirement: Token is a protected file, never config
The bearer token SHALL be read from a file whose path is configured (defaulting next to the config), never stored in `config.json`. The token file MAY hold the bare token, a single `CHECKLIST_RELAY_TOKEN=...` line, or a whole dotenv file; a single `KEY=VALUE` line SHALL only be treated as a pair when the key looks like an environment variable name, so tokens containing `=` are left intact. The system SHALL refuse a token file readable by group or other, with the chmod command to fix it.

#### Scenario: Pasted env line
- **WHEN** the token file contains one `CHECKLIST_RELAY_TOKEN=<token>` line pasted from the relay's `.env`
- **THEN** the system reads the token value, stripping surrounding quotes

#### Scenario: Token with equals sign
- **WHEN** the token file contains a bare base64 token that itself contains `=`
- **THEN** the whole value is read as the token, not split at the `=`

#### Scenario: World-readable token file
- **WHEN** the token file has group or other read permission
- **THEN** sync refuses to use it and prints the `chmod 600` command to run

### Requirement: Extension install is pinned and verified
The system SHALL download the CRDT extension from a pinned upstream release and verify a pinned SHA-256 checksum before anything is written to disk, since the file is loaded as native code. The install SHALL write to a temporary name and rename into place, so an interrupted install cannot leave a half-written library. A once-synced database MUST have the extension present to stay writable; the system SHALL provide the install command to restore it.

#### Scenario: Checksum mismatch
- **WHEN** the downloaded artifact does not hash to the pinned value
- **THEN** nothing is written and the install aborts with a refusal message

#### Scenario: Missing extension on a synced database
- **WHEN** a build cannot load the extension on a database that has CRDT triggers and the user tries to write
- **THEN** the user is pointed at the install command in the error guidance, and running it restores writability

### Requirement: TUI shows a sync status chip
The TUI SHALL show a status chip on the right edge of the status bar only when sync is enabled, with distinct labels for: never synced, in progress, last successful sync time, offline, and failed.

#### Scenario: Chip appears only when enabled
- **WHEN** sync is disabled
- **THEN** no chip is shown and the status bar is unchanged from a build without sync

#### Scenario: Offline chip
- **WHEN** sync is enabled and the relay is unreachable
- **THEN** the status bar shows the offline chip and the TUI stays fully usable

#### Scenario: Synced time chip
- **WHEN** a sync round succeeds
- **THEN** the chip shows the round's completion time until the next round starts

### Requirement: Sync never blocks the UI
Sync work SHALL run on a background worker, and the UI event loop SHALL poll and service worker messages rather than block on a keypress or on sync I/O. A pull that brought rows SHALL trigger a task-list reload without requiring a keypress.

#### Scenario: Pull repaints without a keypress
- **WHEN** a background pull delivers rows while the user is idle
- **THEN** the task list reloads and the display updates within the poll interval, with no key pressed

#### Scenario: Slow relay does not freeze the TUI
- **WHEN** a sync round is waiting on a slow or unreachable relay
- **THEN** the TUI keeps accepting input and repainting

### Requirement: Idle TUI does not rewrite the config
Because the event loop polls continuously, the TUI SHALL write `config.json` only when its serialized content actually changed since the last write.

#### Scenario: Idle loop
- **WHEN** the TUI sits idle
- **THEN** `config.json` is not rewritten

#### Scenario: Real change still persists
- **WHEN** the user changes a setting that alters serialized config content
- **THEN** the config file is written exactly once for that change

### Requirement: Exit sync restores the terminal first
On TUI exit with on-exit sync enabled, the system SHALL restore the terminal before running the final sync round, so a hang or slow relay can never leave the terminal in a broken state.

#### Scenario: Quit sequence
- **WHEN** the user quits the TUI
- **THEN** the terminal is restored to its normal state before any final sync work begins

### Requirement: Exit sync is bounded and announced
The final exit sync round SHALL wait at most 3 seconds and poll rather than hang on a sleeping relay. If the round exceeds a short grace period, the system SHALL announce on stderr what is happening and end with a definite outcome line; a fast round SHALL be silent. A round abandoned at the deadline SHALL lose nothing locally.

#### Scenario: Fast exit
- **WHEN** the user quits and the final round completes within the grace period
- **THEN** nothing is printed and the exit is immediate

#### Scenario: Sleeping relay at exit
- **WHEN** the user quits while the relay is unreachable
- **THEN** the system waits at most 3 seconds, reports that changes are kept locally, and exits without hanging

#### Scenario: Abandoned round loses nothing locally
- **WHEN** the final round does not finish within the 3-second bound
- **THEN** the outcome line says the changes are left for the next run, and all local edits remain in the local database

### Requirement: Configuration is hygienic
Sync settings SHALL live in a `sync` section of `config.json` with defaults for every field, so configurations written before sync existed still parse. Paths typed by hand SHALL have a leading `~` expanded to the home directory. The poll interval SHALL be configurable per run (`0` disables), and the on-start and on-exit syncs SHALL be individually switchable.

#### Scenario: Pre-sync config parses
- **WHEN** a config file written before sync existed is loaded by a sync-aware build
- **THEN** it parses, and sync comes up disabled with default settings

#### Scenario: Tilde paths
- **WHEN** `token_path`, `extension_path` or `ca_path` is written as `~/secrets/sync-token`
- **THEN** the path resolves against the user's home directory and the file is found

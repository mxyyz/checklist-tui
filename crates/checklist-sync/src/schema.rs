//! The canonical sync-shaped schema.
//!
//! This is the single source of truth for both the client and the relay. A
//! CRDT cannot recover from schema drift between peers, so nothing else in
//! the workspace is allowed to spell out a `CREATE TABLE task` or
//! `CREATE TABLE tag` for a database this crate migrates.
//!
//! Differences from origin's schema, all required by `cloudsync_init` or by
//! syncing the tags:
//!
//! * `id` / `task_id` hold canonical hyphenated UUID **text**. Pre-sync app
//!   builds bound `uuid::Uuid`, which rusqlite maps to a 16-byte BLOB, so the
//!   columns were declared TEXT but held binary.
//! * Every non-primary-key `NOT NULL` column has a `DEFAULT`. CRDT merges
//!   apply column by column, so a partial merge would otherwise trip the
//!   constraint.
//! * `date_added` / `completed_on` are declared TEXT rather than DATE. The
//!   values were always RFC3339 text; the DATE declaration gave the column
//!   NUMERIC affinity and left the CRDT type mapping ambiguous.
//! * `task` carries no `tags` column. Tags live in the relational `tag`
//!   table - origin's own v1 data model - which is synced as a second table.
//! * `tag` declares no foreign key. A CRDT merge may land a tag row whose
//!   parent task was tombstoned elsewhere, and an `ON DELETE CASCADE` FK
//!   would reject it; tag cleanup therefore happens in the application.
//! * `preferences` is a third synced table (key/value) carrying the
//!   optional settings and theme sync.

/// Name of the primary synchronised table.
pub const TASK_TABLE: &str = "task";

/// Name of the second synchronised table (task ↔ tag pairs).
pub const TAG_TABLE: &str = "tag";

/// Name of the third synchronised table (settings and theme key/values).
pub const PREFERENCES_TABLE: &str = "preferences";

/// Sync schema version.
///
/// Tracked as a key in [`SYNC_STATE_SCHEMA`] - **not** in `PRAGMA
/// user_version`, which origin's migration chain owns. A never-synced
/// database keeps origin's version number untouched.
///
/// * 1 — `task` + `tag` in the sync shape (no `preferences` yet).
/// * 2 — `preferences` added for settings/theme sync.
pub const SYNC_SCHEMA_VERSION: i32 = 2;

/// Sentinel default for `date_added`.
///
/// This can only ever materialise if a merge delivers a row whose `date_added`
/// was never set, which the application does not produce. A real default such as
/// `CURRENT_TIMESTAMP` would serialise differently on each peer, which the
/// upstream guidance explicitly warns against.
pub const DATE_ADDED_DEFAULT: &str = "1970-01-01T00:00:00+00:00";

/// The canonical `task` definition.
pub const TASK_SCHEMA: &str = "CREATE TABLE task (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL DEFAULT '',
    description  TEXT,
    latest       TEXT,
    urgency      TEXT,
    status       TEXT NOT NULL DEFAULT 'Open',
    date_added   TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00',
    completed_on TEXT
)";

/// Same shape as [`TASK_SCHEMA`], under a scratch name, for the migration
/// rebuild. SQLite cannot `ALTER` a column's default or declared type, so the
/// migration is a create-copy-drop-rename.
pub const TASK_SCHEMA_MIGRATION_SCRATCH: &str = "CREATE TABLE task_migrating (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL DEFAULT '',
    description  TEXT,
    latest       TEXT,
    urgency      TEXT,
    status       TEXT NOT NULL DEFAULT 'Open',
    date_added   TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00',
    completed_on TEXT
)";

/// The canonical `tag` definition. Composite primary key, no foreign key -
/// see the module docs. `cloudsync_init('tag')` accepts the composite PK
/// (spiked against cloudsync 1.1.2).
pub const TAG_SCHEMA: &str = "CREATE TABLE tag (
    task_id TEXT NOT NULL,
    tag     TEXT NOT NULL,
    PRIMARY KEY (task_id, tag)
)";

/// Same shape as [`TAG_SCHEMA`], under a scratch name, for the migration
/// rebuild.
pub const TAG_SCHEMA_MIGRATION_SCRATCH: &str = "CREATE TABLE tag_migrating (
    task_id TEXT NOT NULL,
    tag     TEXT NOT NULL,
    PRIMARY KEY (task_id, tag)
)";

/// The canonical `preferences` definition: a synced key/value table. The
/// application writes one row per synced setting (e.g. the display filter,
/// the sort order, or a serialised theme); a CRDT merge converges each key
/// by last writer. `value` gets its `DEFAULT` for the same reason as the
/// other tables: a column-wise merge must be able to land a partial row.
pub const PREFERENCES_SCHEMA: &str = "CREATE TABLE preferences (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
)";

/// Local bookkeeping for the sync client (pull/push watermarks, last-sync
/// stamp, the sync schema version marker). Deliberately **not** a synced
/// table — each peer's watermark is its own business.
pub const SYNC_STATE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS checklist_sync_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
)";

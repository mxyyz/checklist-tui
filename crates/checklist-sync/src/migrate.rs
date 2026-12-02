//! Shape-aware, opt-in migration to the sync-compatible schema.
//!
//! This module is the only place that rewrites a database into the sync
//! shape, and it only ever runs on a database that opted in: the caller
//! (the app's `sync::attach`, the relay's `open_database`) invokes it when
//! sync is enabled or when the database is already CRDT-tracked. A
//! never-synced database keeps origin's schema byte-for-byte.
//!
//! The migration is shape-aware rather than version-blind. It converges any
//! starting shape onto the canonical sync schema (see [`crate::schema`]):
//!
//! * **origin-v0** — `task` with the legacy ;-joined `tags` column, `DATE`
//!   date columns and no defaults (main's pre-tags-migration schema).
//! * **origin-v1** — main's current schema: relational `tag` with a foreign
//!   key, `task` without the `tags` column.
//! * **fork-era synced** — the old fork's sync shape: `task` with the
//!   `tags` column still in place and cloudsync already enabled on it.
//!
//! All of them end up as: sync-shaped `task` (hyphenated-text ids, DEFAULTs
//! on `NOT NULL` columns, TEXT dates, no `tags` column), sync-shaped `tag`
//! (composite PK, no foreign key, text task ids, with the legacy `tags`
//! values folded into it), and the synced `preferences` table.
//!
//! The convergence marker is a key in `checklist_sync_state`
//! ([`crate::state::sync_schema_version`]), deliberately **not** `PRAGMA
//! user_version`, which origin's migration chain owns.
//!
//! CRDT re-baseline. When the database is already tracked (the fork-era
//! shape), the `tags` column cannot simply be dropped: cloudsync's triggers
//! reference it, and its per-column state (`task_cloudsync`,
//! `cloudsync_payload_fragments`) holds version entries for it. The proven
//! sequence (spiked against cloudsync 1.1.2) is:
//!
//! 1. fold `tags` into `tag` rows,
//! 2. drop cloudsync's triggers on `task`,
//! 3. `ALTER TABLE task DROP COLUMN tags`,
//! 4. delete the stale per-column state for `tags`,
//! 5. re-run `cloudsync_init('task')` and `cloudsync_init('tag')` — the row
//!    state for the surviving columns is kept, so no sync history is lost.
//!
//! Step 5 only engages when the extension is actually loaded; unit tests
//! run the SQL path against in-memory databases without it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use crate::cloudsync;
use crate::schema::{
    PREFERENCES_SCHEMA, PREFERENCES_TABLE, SYNC_SCHEMA_VERSION, TAG_SCHEMA,
    TAG_SCHEMA_MIGRATION_SCRATCH, TAG_TABLE, TASK_SCHEMA, TASK_SCHEMA_MIGRATION_SCRATCH,
    TASK_TABLE,
};
use crate::state;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Outcome {
    /// Database was already at the current sync schema.
    AlreadyCurrent,
    /// Empty database; the tables were created fresh.
    CreatedFresh,
    /// An existing shape was rebuilt into the sync shape.
    Migrated { rows: usize },
}

/// One column of `PRAGMA table_info`.
#[derive(Debug)]
struct Column {
    name: String,
    data_type: String,
    notnull: bool,
    default: Option<String>,
    pk: i64,
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<Column>> {
    // `table` is always one of the fixed literals in `crate::schema`.
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("failed to inspect the '{table}' table"))?;
    let out = stmt
        .query_map([], |row| {
            Ok(Column {
                name: row.get(1)?,
                data_type: row.get(2)?,
                notnull: row.get(3)?,
                default: row.get(4)?,
                pk: row.get(5)?,
            })
        })
        .context("failed to read the table's columns")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to decode the table's columns")?;
    Ok(out)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |r| r.get(0),
        )
        .context("failed to inspect sqlite_master")?;
    Ok(n > 0)
}

/// SQL expression converting the legacy 16-byte BLOB id to canonical
/// hyphenated text, passing through anything that is already text.
fn id_to_text(column: &str) -> String {
    format!(
        "CASE WHEN typeof({column}) = 'blob' AND length({column}) = 16 THEN
            lower(
                substr(hex({column}), 1, 8)  || '-' ||
                substr(hex({column}), 9, 4)  || '-' ||
                substr(hex({column}), 13, 4) || '-' ||
                substr(hex({column}), 17, 4) || '-' ||
                substr(hex({column}), 21, 12)
            )
        ELSE CAST({column} AS TEXT) END"
    )
}

/// Whether the `task` table on `conn` is in the sync shape.
///
/// The app uses this to pick the id storage form for new writes:
/// sync-shaped databases hold canonical hyphenated text (so the CRDT can
/// merge ids), origin-shaped databases keep holding the 16-byte blobs
/// origin has always written.
pub fn task_is_sync_shaped(conn: &Connection) -> Result<bool> {
    Ok(task_core_is_sync_shaped(&columns(conn, TASK_TABLE)?))
}

/// Whether the `task` columns (ignoring a legacy `tags` column) already match
/// the sync shape: exact names and order, TEXT types, the required
/// `NOT NULL`/`DEFAULT` pairs, and the single-column PK on `id`.
fn task_core_is_sync_shaped(cols: &[Column]) -> bool {
    let date_default = format!("'{}'", crate::schema::DATE_ADDED_DEFAULT);
    let expected: &[(&str, bool, Option<&str>, i64)] = &[
        // (name, notnull, exact default literal, pk rank)
        ("id", false, None, 1),
        ("name", true, Some("''"), 0),
        ("description", false, None, 0),
        ("latest", false, None, 0),
        ("urgency", false, None, 0),
        ("status", true, Some("'Open'"), 0),
        ("date_added", true, Some(date_default.as_str()), 0),
        ("completed_on", false, None, 0),
    ];
    let core: Vec<&Column> = cols.iter().filter(|c| c.name != "tags").collect();
    core.len() == expected.len()
        && core
            .iter()
            .zip(expected)
            .all(|(c, (name, notnull, default, pk))| {
                c.name == *name
                    && c.data_type.eq_ignore_ascii_case("text")
                    && c.notnull == *notnull
                    && c.default.as_deref() == *default
                    && c.pk == *pk
            })
}

/// Whether the `tag` table matches the sync shape: the composite
/// `(task_id, tag)` PK and **no foreign key** — a CRDT merge must be able to
/// land a tag row whose parent task was tombstoned elsewhere.
fn tag_is_sync_shaped(conn: &Connection) -> Result<bool> {
    let cols = columns(conn, TAG_TABLE)?;
    let shape = cols.len() == 2
        && cols[0].name == "task_id"
        && cols[0].data_type.eq_ignore_ascii_case("text")
        && cols[0].notnull
        && cols[0].pk == 1
        && cols[1].name == "tag"
        && cols[1].data_type.eq_ignore_ascii_case("text")
        && cols[1].notnull
        && cols[1].pk == 2;
    if !shape {
        return Ok(false);
    }
    let mut stmt = conn
        .prepare("PRAGMA foreign_key_list(tag)")
        .context("failed to inspect the tag table's foreign keys")?;
    let fks = stmt
        .query_map([], |row| row.get::<_, i64>(0))
        .context("failed to read the tag table's foreign keys")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to decode the tag table's foreign keys")?;
    Ok(fks.is_empty())
}

/// Drop every trigger on `table`. cloudsync installs one per event and they
/// reference the `tags` column, so they would refuse the `DROP COLUMN`.
fn drop_triggers_on(conn: &Connection, table: &str) -> Result<()> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = '{table}'"
        ))
        .with_context(|| format!("failed to list triggers on '{table}'"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .context("failed to read trigger names")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to decode trigger names")?;
    for name in names {
        conn.execute(
            &format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")),
            [],
        )
        .with_context(|| format!("failed to drop trigger {name}"))?;
    }
    Ok(())
}

/// Remove the CRDT bookkeeping for the `tags` column after it is dropped.
/// Without this, assembling a chunk fails ("SQL logic error") because the
/// per-column state and the value fragments reference a column that no
/// longer exists (verified against cloudsync 1.1.2).
fn purge_stale_tags_column_state(conn: &Connection) -> Result<()> {
    if table_exists(conn, "task_cloudsync")? {
        conn.execute("DELETE FROM task_cloudsync WHERE col_name = 'tags'", [])
            .context("failed to purge stale task_cloudsync rows")?;
    }
    if table_exists(conn, "cloudsync_payload_fragments")? {
        conn.execute(
            "DELETE FROM cloudsync_payload_fragments
              WHERE tbl = 'task' AND col_name = 'tags'",
            [],
        )
        .context("failed to purge stale payload fragments")?;
    }
    Ok(())
}

fn mark_converged(conn: &Connection) -> Result<()> {
    state::ensure_table(conn)?;
    state::set_sync_schema_version(conn, SYNC_SCHEMA_VERSION)
}

/// Whether [`migrate`] would rewrite existing user data - i.e. whether the
/// caller should snapshot the database file first.
///
/// Creating the tables in an empty database is not "rewriting" - this is only
/// true when `task` or `tag` actually holds rows that are about to move.
pub fn rewrites_existing_data(conn: &Connection) -> Result<bool> {
    if state::sync_schema_version(conn)? >= SYNC_SCHEMA_VERSION {
        return Ok(false);
    }
    if !table_exists(conn, TASK_TABLE)? {
        return Ok(false);
    }
    let task_rows: i64 = conn
        .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
        .context("failed to count the task rows")?;
    if task_rows > 0 {
        return Ok(true);
    }
    if !table_exists(conn, TAG_TABLE)? {
        return Ok(false);
    }
    let tag_rows: i64 = conn
        .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
        .context("failed to count the tag rows")?;
    Ok(tag_rows > 0)
}

/// Snapshot the database file - and its `-wal`/`-shm` sidecars, when present
/// - next to itself, before [`migrate`] rewrites it.
///
/// The sidecars matter: in WAL mode the frames not yet checkpointed into the
/// main file live in `-wal`, so a main-file-only copy would restore a
/// database older than what the user last saw. Call this with the database
/// still open (that is when the sidecars exist) and while no write is in
/// flight.
///
/// The copy is timestamped so a retry after a failed migration never
/// overwrites an earlier snapshot.
pub fn backup_db_file(db_path: &Path) -> Result<PathBuf> {
    let file_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("could not determine the database file name")?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup = db_path.with_file_name(format!("{file_name}.bak-{stamp}"));

    std::fs::copy(db_path, &backup).with_context(|| {
        format!(
            "failed to back up the database {} to {}",
            db_path.display(),
            backup.display()
        )
    })?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = db_path.with_file_name(format!("{file_name}{suffix}"));
        if sidecar.exists() {
            let dest = backup.with_file_name(format!("{}.bak-{stamp}{suffix}", file_name));
            std::fs::copy(&sidecar, &dest).with_context(|| {
                format!(
                    "failed to back up the {} sidecar {} to {}",
                    suffix,
                    sidecar.display(),
                    dest.display()
                )
            })?;
        }
    }

    println!("Backed up database to {}", backup.display());
    Ok(backup)
}

/// Converge `conn` to [`SYNC_SCHEMA_VERSION`].
///
/// The rewrite is one transaction; if any step fails, nothing has changed.
/// `PRAGMA user_version` is never written. The CRDT re-baseline (module
/// docs) engages only when the extension is loaded and `task` is tracked.
pub fn migrate(conn: &Connection) -> Result<Outcome> {
    if state::sync_schema_version(conn)? >= SYNC_SCHEMA_VERSION {
        return Ok(Outcome::AlreadyCurrent);
    }

    if !table_exists(conn, TASK_TABLE)? {
        conn.execute(TASK_SCHEMA, [])
            .context("failed to create the task table")?;
        conn.execute(TAG_SCHEMA, [])
            .context("failed to create the tag table")?;
        conn.execute(PREFERENCES_SCHEMA, [])
            .context("failed to create the preferences table")?;
        mark_converged(conn)?;
        return Ok(Outcome::CreatedFresh);
    }

    let task_cols = columns(conn, TASK_TABLE)?;
    let has_tags_column = task_cols.iter().any(|c| c.name == "tags");
    let core_sync = task_core_is_sync_shaped(&task_cols);
    let tag_present = table_exists(conn, TAG_TABLE)?;
    let tag_sync = tag_present && tag_is_sync_shaped(conn)?;
    let prefs_present = table_exists(conn, PREFERENCES_TABLE)?;

    if core_sync && tag_sync && prefs_present {
        // Converged shape with a missing marker (e.g. the state table was
        // lost). Nothing to rewrite.
        mark_converged(conn)?;
        return Ok(Outcome::AlreadyCurrent);
    }

    let crdt_enabled = cloudsync::is_enabled(conn).unwrap_or(false);
    if crdt_enabled && !core_sync {
        // Rebuilding means dropping the table. If CRDT tracking were already
        // on a table that is not yet in the sync shape, that would destroy
        // the sync state and silently diverge this peer from every other
        // one, so refuse rather than guess.
        bail!(
            "refusing to migrate a CRDT-tracked task table that is not in the sync shape;\n\
             this database is newer than this build expects"
        );
    }

    let rows: usize = conn.query_row("SELECT count(*) FROM task", [], |r| {
        r.get::<_, i64>(0).map(|n| n as usize)
    })?;

    // cloudsync's triggers reference the `tags` column and would refuse the
    // DROP COLUMN, so they go first (and come back via cloudsync_init).
    if crdt_enabled {
        drop_triggers_on(conn, TASK_TABLE)?;
    }

    // The legacy FK on `tag` would complain about mid-migration row forms
    // and block the task rebuild; it is per-connection, so it cannot change
    // inside the transaction. Restore it before returning, even on error.
    conn.pragma_update(None, "foreign_keys", "OFF")
        .context("failed to disable foreign keys for the migration")?;

    let mut sql = String::from("BEGIN IMMEDIATE;\n");

    if has_tags_column {
        if !tag_present {
            sql.push_str(&format!("{TAG_SCHEMA};\n"));
        }
        // Fold the ;-joined column into `tag` rows, converting the task id to
        // text at the same time (the task table may still hold blobs).
        // Same split semantics as origin's v1 migration: verbatim segments,
        // empty segments dropped.
        sql.push_str(&format!(
            "INSERT OR IGNORE INTO tag (task_id, tag)\n
             WITH RECURSIVE split(task_id, value, rest) AS (\n
                 SELECT {id_to_text}, '', tags || ';'
                   FROM task WHERE tags IS NOT NULL\n
                 UNION ALL\n
                 SELECT task_id,\n
                        substr(rest, 1, instr(rest, ';') - 1),\n
                        substr(rest, instr(rest, ';') + 1)\n
                   FROM split WHERE rest != ''\n
             )\n
             SELECT task_id, value FROM split WHERE value != '';\n",
            id_to_text = id_to_text("id"),
        ));
    }

    if tag_present && !tag_sync {
        // Rebuild `tag` in the sync shape (drops the FK, text task ids).
        // Copied before the task rebuild so the old blob ids can still be
        // resolved per row.
        sql.push_str(&format!(
            "{TAG_SCHEMA_MIGRATION_SCRATCH};\n
             INSERT INTO tag_migrating (task_id, tag)\n
             SELECT {id_to_text}, tag FROM tag;\n
             DROP TABLE tag;\n
             ALTER TABLE tag_migrating RENAME TO tag;\n",
            id_to_text = id_to_text("task_id"),
        ));
    }

    if !core_sync {
        // SQLite cannot ALTER a column's default or declared type, so this is
        // a create-copy-drop-rename.
        sql.push_str(&format!(
            "{TASK_SCHEMA_MIGRATION_SCRATCH};\n
             INSERT INTO task_migrating\n
                 (id, name, description, latest, urgency, status, date_added, completed_on)\n
             SELECT {id_to_text},
                    COALESCE(name, ''),
                    description,
                    latest,
                    urgency,
                    COALESCE(status, 'Open'),
                    CAST(date_added AS TEXT),
                    CAST(completed_on AS TEXT)
                FROM task;\n
             DROP TABLE task;\n
             ALTER TABLE task_migrating RENAME TO task;\n",
            id_to_text = id_to_text("id"),
        ));
    }

    // The fold above moved the column's data; the column itself survives the
    // task rebuild only when the rebuild did not happen (fork-era shape).
    if has_tags_column && core_sync {
        sql.push_str("ALTER TABLE task DROP COLUMN tags;\n");
    }

    if !tag_present && !has_tags_column {
        // No tags to fold and no tag table at all: create the sync one so
        // both synced tables exist on every peer.
        sql.push_str(&format!("{TAG_SCHEMA};\n"));
    }

    if !prefs_present {
        // Sync databases from before settings/theme sync lack the table;
        // add it. It holds no data of the other tables, so this is safe
        // even when nothing else in the batch ran.
        sql.push_str(&format!("{PREFERENCES_SCHEMA};\n"));
    }

    sql.push_str("COMMIT;");

    let migrated = conn
        .execute_batch(&sql)
        .context("sync schema migration failed and was rolled back");
    conn.pragma_update(None, "foreign_keys", "ON")
        .context("failed to re-enable foreign keys after the migration")?;
    migrated?;

    if crdt_enabled {
        if has_tags_column {
            purge_stale_tags_column_state(conn)?;
        }
        // Re-baseline the tracked tables: the `task` triggers were dropped,
        // and the schema hash changed under the extension. Row state for the
        // surviving columns is kept (spiked against cloudsync 1.1.2).
        cloudsync::init_table(conn, TASK_TABLE)?;
        cloudsync::init_table(conn, TAG_TABLE)?;
        cloudsync::init_table(conn, PREFERENCES_TABLE)?;
    }

    mark_converged(conn)?;
    Ok(Outcome::Migrated { rows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    /// Origin's baseline schema, exactly as `database::init_schema` ships it.
    const ORIGIN_V0_TASK: &str = "CREATE TABLE task (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            description TEXT,
            latest TEXT,
            urgency TEXT,
            status TEXT NOT NULL,
            tags TEXT,
            date_added DATE NOT NULL,
            completed_on DATE
        )";

    /// Origin's v1 tag table, exactly as `migrations/1-tags-table/up.sql`
    /// ships it.
    const ORIGIN_V1_TAG: &str = "CREATE TABLE tag (
            task_id TEXT NOT NULL,
            tag     TEXT NOT NULL,
            PRIMARY KEY (task_id, tag),
            FOREIGN KEY (task_id) REFERENCES task(id) ON DELETE CASCADE
        )";

    /// The old fork's sync shape: sync columns plus the legacy `tags`
    /// column, with `user_version` claimed by the fork's old migration.
    const FORK_ERA_TASK: &str = "CREATE TABLE task (
            id           TEXT PRIMARY KEY,
            name         TEXT NOT NULL DEFAULT '',
            description  TEXT,
            latest       TEXT,
            urgency      TEXT,
            status       TEXT NOT NULL DEFAULT 'Open',
            tags         TEXT,
            date_added   TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00',
            completed_on TEXT
        )";

    fn origin_v0_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(ORIGIN_V0_TASK, []).unwrap();
        // Exactly how rusqlite's uuid feature bound ids before the migration.
        conn.execute(
            "INSERT INTO task (id, name, status, tags, date_added)
             VALUES (?1, 'blob task', 'Open', 'a;b', '2026-08-01T10:00:00+02:00')",
            params![uuid::Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task (id, name, status, tags, date_added)
             VALUES ('22222222-2222-4333-8444-555555555555', 'text task', 'Working', NULL, '2026-08-01T10:00:00+02:00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task (id, name, status, tags, date_added)
             VALUES ('33333333-2222-4333-8444-555555555555', 'empty tags', 'Open', '', '2026-08-01T10:00:00+02:00')",
            [],
        )
        .unwrap();
        conn
    }

    fn origin_v1_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE task (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                latest TEXT,
                urgency TEXT,
                status TEXT NOT NULL,
                date_added DATE NOT NULL,
                completed_on DATE
            )",
            [],
        )
        .unwrap();
        conn.execute(ORIGIN_V1_TAG, []).unwrap();
        // The origin chain has run, so the version stamp is origin's.
        conn.pragma_update(None, "user_version", 1).unwrap();
        let id: uuid::Uuid = "11111111-2222-4333-8444-555555555555".parse().unwrap();
        conn.execute(
            "INSERT INTO task (id, name, status, date_added)
             VALUES (?1, 'v1 task', 'Open', '2026-08-01T10:00:00+02:00')",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tag (task_id, tag) VALUES (?1, 'x')",
            params![id],
        )
        .unwrap();
        conn
    }

    fn fork_era_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(FORK_ERA_TASK, []).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO task (id, name, tags) VALUES ('11111111-2222-4333-8444-555555555555', 'n', 'a;b')",
            [],
        )
        .unwrap();
        conn
    }

    fn user_version(conn: &Connection) -> i32 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn fresh_database_is_created_at_current_version() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(migrate(&conn).unwrap(), Outcome::CreatedFresh);
        assert!(task_core_is_sync_shaped(
            &columns(&conn, TASK_TABLE).unwrap()
        ));
        assert!(tag_is_sync_shaped(&conn).unwrap());
        assert!(table_exists(&conn, PREFERENCES_TABLE).unwrap());
        assert_eq!(
            state::sync_schema_version(&conn).unwrap(),
            SYNC_SCHEMA_VERSION
        );
        // The migration is not origin's chain: it never stamps user_version.
        assert_eq!(user_version(&conn), 0);
        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
    }

    #[test]
    fn origin_v0_converges_with_tags_folded() {
        let conn = origin_v0_db();
        let before = user_version(&conn);

        assert_eq!(migrate(&conn).unwrap(), Outcome::Migrated { rows: 3 });

        // Task: sync shape, no tags column, text ids.
        assert!(task_core_is_sync_shaped(
            &columns(&conn, TASK_TABLE).unwrap()
        ));
        let mut stmt = conn.prepare("SELECT id FROM task ORDER BY id").unwrap();
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(ids.len(), 3);
        assert!(
            ids.iter().all(|id| id.contains('-') && id.len() == 36),
            "blob ids must become hyphenated text, got {ids:?}"
        );

        // Tags: folded into the sync-shaped tag table, no FK.
        assert!(tag_is_sync_shaped(&conn).unwrap());
        let mut stmt = conn
            .prepare("SELECT task_id, tag FROM tag ORDER BY task_id, tag")
            .unwrap();
        let tags: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            tags,
            vec![
                (
                    "11111111-2222-4333-8444-555555555555".to_string(),
                    "a".to_string()
                ),
                (
                    "11111111-2222-4333-8444-555555555555".to_string(),
                    "b".to_string()
                ),
            ],
            "NULL and '' tags produce no rows; both id forms fold to text"
        );

        assert_eq!(
            user_version(&conn),
            before,
            "user_version belongs to origin's chain"
        );
        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
    }

    #[test]
    fn origin_v1_converges_tag_table_too() {
        let conn = origin_v1_db();

        assert_eq!(migrate(&conn).unwrap(), Outcome::Migrated { rows: 1 });

        assert!(task_core_is_sync_shaped(
            &columns(&conn, TASK_TABLE).unwrap()
        ));
        // The FK is gone (sync shape), the row survived with a text id.
        assert!(tag_is_sync_shaped(&conn).unwrap());
        let (id, tag): (String, String) = conn
            .query_row("SELECT task_id, tag FROM tag", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(id, "11111111-2222-4333-8444-555555555555");
        assert_eq!(tag, "x");
        let task_id: String = conn
            .query_row("SELECT id FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(task_id, "11111111-2222-4333-8444-555555555555");

        assert_eq!(user_version(&conn), 1, "origin's stamp stays untouched");
        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
    }

    #[test]
    fn fork_era_converges_by_dropping_the_tags_column() {
        let conn = fork_era_db();

        assert_eq!(migrate(&conn).unwrap(), Outcome::Migrated { rows: 1 });

        assert!(task_core_is_sync_shaped(
            &columns(&conn, TASK_TABLE).unwrap()
        ));
        assert!(tag_is_sync_shaped(&conn).unwrap());
        let (task_id, tag): (String, String) = conn
            .query_row("SELECT task_id, tag FROM tag", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(task_id, "11111111-2222-4333-8444-555555555555");
        assert_eq!(tag, "a");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "both folded tags survive");

        // The fork's old migration claimed user_version = 1; the sync
        // migration leaves it alone.
        assert_eq!(user_version(&conn), 1);
        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
    }

    #[test]
    fn converged_shape_without_marker_is_a_noop() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(TASK_SCHEMA, []).unwrap();
        conn.execute(TAG_SCHEMA, []).unwrap();
        conn.execute(PREFERENCES_SCHEMA, []).unwrap();
        conn.execute(
            "INSERT INTO task (id, name) VALUES ('11111111-2222-4333-8444-555555555555', 'n')",
            [],
        )
        .unwrap();

        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
        assert_eq!(
            state::sync_schema_version(&conn).unwrap(),
            SYNC_SCHEMA_VERSION,
            "the marker is (re)written so the next open is cheap"
        );
        let n: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_marker_v1_database_gains_the_preferences_table() {
        // A database converged by a build that predated settings/theme sync:
        // task and tag in the sync shape, no preferences table, and the
        // marker still at the old value.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(TASK_SCHEMA, []).unwrap();
        conn.execute(TAG_SCHEMA, []).unwrap();
        conn.execute(
            "INSERT INTO task (id, name) VALUES ('11111111-2222-4333-8444-555555555555', 'n')",
            [],
        )
        .unwrap();
        state::ensure_table(&conn).unwrap();
        state::set_sync_schema_version(&conn, 1).unwrap();

        assert_eq!(migrate(&conn).unwrap(), Outcome::Migrated { rows: 1 });
        assert!(table_exists(&conn, PREFERENCES_TABLE).unwrap());
        assert!(task_core_is_sync_shaped(
            &columns(&conn, TASK_TABLE).unwrap()
        ));
        assert_eq!(
            state::sync_schema_version(&conn).unwrap(),
            SYNC_SCHEMA_VERSION
        );
        // No data moves: the existing row survives untouched.
        let n: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(migrate(&conn).unwrap(), Outcome::AlreadyCurrent);
    }

    #[test]
    fn messy_tags_split_like_origins_v1_migration() {
        let conn = origin_v0_db();
        conn.execute(
            "INSERT INTO task (id, name, status, tags, date_added)
             VALUES ('44444444-2222-4333-8444-555555555555', 'messy', 'Open', 'a;;b;c;', '2026-08-01T10:00:00+02:00')",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT tag FROM tag WHERE task_id = '44444444-2222-4333-8444-555555555555' ORDER BY tag",
            )
            .unwrap();
        let tags: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            tags,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn migrated_table_has_the_defaults_cloudsync_requires() {
        let conn = origin_v1_db();
        migrate(&conn).unwrap();
        // A row inserted with only an id must satisfy every NOT NULL column.
        conn.execute("INSERT INTO task (id) VALUES ('x')", [])
            .unwrap();
        let (name, status, date_added): (String, String, String) = conn
            .query_row(
                "SELECT name, status, date_added FROM task WHERE id = 'x'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "");
        assert_eq!(status, "Open");
        assert_eq!(date_added, crate::schema::DATE_ADDED_DEFAULT);
    }

    #[test]
    fn rewrites_existing_data_only_when_there_is_data_to_rewrite() {
        let empty = Connection::open_in_memory().unwrap();
        assert!(
            !rewrites_existing_data(&empty).unwrap(),
            "an empty db needs no backup"
        );

        // A table that exists but holds no rows also needs no backup.
        let empty_tables = Connection::open_in_memory().unwrap();
        empty_tables.execute(TASK_SCHEMA, []).unwrap();
        empty_tables.execute(TAG_SCHEMA, []).unwrap();
        assert!(!rewrites_existing_data(&empty_tables).unwrap());

        let v0 = origin_v0_db();
        assert!(
            rewrites_existing_data(&v0).unwrap(),
            "a legacy table with rows needs a backup"
        );
        migrate(&v0).unwrap();
        assert!(!rewrites_existing_data(&v0).unwrap(), "already migrated");
    }

    #[test]
    fn backup_copies_the_wal_sidecars_too() {
        // A WAL-mode database keeps uncheckpointed frames in `-wal` and its
        // page index in `-shm` while the connection is open; the backup must
        // carry all three files next to the database.
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("checklist.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE task (id TEXT PRIMARY KEY);
             INSERT INTO task VALUES ('11111111-1111-1111-1111-111111111111');",
        )
        .unwrap();

        let wal = db.with_file_name("checklist.sqlite-wal");
        let shm = db.with_file_name("checklist.sqlite-shm");
        assert!(
            wal.exists(),
            "precondition: -wal sidecar present while open"
        );
        assert!(
            shm.exists(),
            "precondition: -shm sidecar present while open"
        );

        let backup = backup_db_file(&db).unwrap();
        assert!(backup.exists(), "main file must be copied");
        // The sidecars ride along under the same timestamped name.
        let stem = backup
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap()
            .to_string();
        assert!(
            backup.with_file_name(format!("{stem}-wal")).exists(),
            "the -wal sidecar must be copied"
        );
        assert!(
            backup.with_file_name(format!("{stem}-shm")).exists(),
            "the -shm sidecar must be copied"
        );

        // The original is left in place and untouched.
        assert!(db.exists() && wal.exists() && shm.exists());
        drop(conn);
    }

    #[test]
    fn user_version_is_never_touched() {
        let conn = origin_v1_db();
        // Simulate a database further along in origin's own chain.
        conn.pragma_update(None, "user_version", 7).unwrap();
        migrate(&conn).unwrap();
        assert_eq!(user_version(&conn), 7);
    }
}

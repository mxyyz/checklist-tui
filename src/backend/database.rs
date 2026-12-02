use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, params};
use uuid::Uuid;

use crate::backend::config::{Config, ConfigDir, read_config};
use crate::backend::task::{Status, Task, TaskList, Urgency};

/// Returns a `Result<Connection>` to an in-memory SQLite db
pub fn make_memory_connection() -> Result<Connection> {
    println!("Setting up an in-memory sqlite_db");
    let mut conn =
        Connection::open_in_memory().with_context(|| "Failed to create database in memory")?;
    enable_foreign_keys(&mut conn)?;
    init_schema(&conn)?;
    Ok(conn)
}

/// Creates the `task` table on an open connection. Shared between the
/// in-memory connection, the default-path bootstrap, and bootstrap at an
/// arbitrary path so the schema string lives in one place.
fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE task (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            description TEXT,
            latest TEXT,
            urgency TEXT,
            status TEXT NOT NULL,
            tags TEXT,
            date_added DATE NOT NULL,
            completed_on DATE
        )",
        (),
    )?;
    Ok(())
}

/// Enable foreign key enforcement on a connection. SQLite ships with it OFF
/// per-connection; without this, the tag table's ON DELETE CASCADE would not
/// fire. (Note: rusqlite_migration flips this off/on around migrations; see
/// `migrate::run_migrations`.)
fn enable_foreign_keys(conn: &mut Connection) -> Result<()> {
    if let Err(e) = conn.pragma_update(None, "foreign_keys", "ON") {
        anyhow::bail!("checklist: could not enable foreign key enforcement: {e}");
    }
    Ok(())
}

/// Returns a `Result<Connection>` given a `&Pathbuf` to a SQLite database.
///
/// This is a plain open: it does not migrate. Use [`open_app_db`] for a
/// database this program owns.
pub fn make_connection(path: &PathBuf) -> Result<Connection> {
    let mut conn = Connection::open(path)
        .with_context(|| format!("Failed connect to the database at {path:?}"))?;
    enable_foreign_keys(&mut conn)?;

    Ok(conn)
}

/// Bootstrap a new SQLite database (with the `task` table) at `db_path`.
/// Opens a connection, creates the schema, and drops the connection. Does not
/// touch `config.json` — the caller is responsible for pointing the config at
/// `db_path` (e.g. via `set_new_path`).
pub fn create_sqlite_db_at(db_path: PathBuf) -> Result<()> {
    println!("Setting up a database at {db_path:?}");
    let conn = make_connection(&db_path)?;
    init_schema(&conn)?;
    // `conn` is dropped here, closing the database.
    Ok(())
}

/// Open a database this program owns, running origin's migration chain.
///
/// The sync-shaped migration is deliberately NOT run here: it lives in
/// `checklist-sync`, runs only when sync is enabled (see `sync::attach`),
/// and never touches a database that has not opted in.
pub fn open_app_db(path: &PathBuf) -> Result<Connection> {
    let mut conn = make_connection(path)?;
    crate::backend::migrate::run_migrations(&mut conn, Some(path))?;
    Ok(conn)
}

/// Creates a SQLite database in `dir` (at the default `checklist.sqlite`
/// path) and records that path in a new `config.json` there.
///
/// Used by `checklist init` (without `--set`) to bootstrap at the default
/// location. For bootstrap at an arbitrary path, use `create_sqlite_db_at`
/// and then write the config separately.
pub fn create_sqlite_db(dir: &ConfigDir) -> Result<()> {
    let sqlite_path = dir.db_path();
    create_sqlite_db_at(sqlite_path.clone())?;
    let config = Config::new(sqlite_path);
    config.save(dir)?;
    Ok(())
}

/// Returns a `Result<Connection>` based on `memory` and the config directory.
///
/// When `memory` is true, an in-memory SQLite database is used and `dir` is
/// otherwise ignored. In both cases, any pending schema migrations are applied
/// before the connection is returned (a no-op on an already-current database).
pub fn get_db(memory: bool, dir: &ConfigDir) -> Result<Connection> {
    if memory {
        println!("Using an in-memory sqlite database");
        let mut conn = make_memory_connection()?;
        crate::backend::migrate::run_migrations(&mut conn, None)?;
        Ok(conn)
    } else {
        let config = if dir.config_path().exists() {
            read_config(dir).context(format!(
                "Failed to read in config in location: {:?}",
                dir.config_path()
            ))?
        } else {
            let new_config = Config::new(dir.db_path());
            new_config.save(dir).context(format!(
                "Failed to save config in location: {:?}",
                dir.config_path()
            ))?;
            new_config
        };
        let mut conn = make_connection(&config.db_path).with_context(|| {
            format!(
                "Failed to make a connection to the database: {:?}",
                config.db_path,
            )
        })?;
        // A brand-new database file has no tables yet; create the baseline
        // schema so migrations have something to bring forward. A freshly
        // created file holds no user data, so no pre-migration backup is
        // needed for it.
        let freshly_created = ensure_baseline_schema(&conn)?;
        if freshly_created {
            crate::backend::migrate::run_migrations(&mut conn, None)?;
        } else {
            crate::backend::migrate::run_migrations(&mut conn, Some(&config.db_path))?;
        }
        // Attach sync machinery when the user has opted in. This loads the
        // CRDT extension when present, snapshots the file when the sync
        // migration will rewrite rows, and runs the opt-in sync-shaped
        // migration; a database with sync disabled is untouched.
        crate::backend::sync::attach(&conn, &config.db_path, &config.sync, dir)?;
        Ok(conn)
    }
}

/// If the `task` table doesn't exist at all (a brand-new database file),
/// create the baseline schema. Migrations then bring the database current,
/// so every checklist-managed database follows the same version-0-to-latest
/// path regardless of how it came into existence.
///
/// Returns whether the baseline was just created (i.e. the file held no data
/// worth backing up).
fn ensure_baseline_schema(conn: &Connection) -> Result<bool> {
    // PRAGMA table_info returns one row per column; zero rows means the
    // table is absent.
    let mut stmt = conn
        .prepare("PRAGMA table_info(task)")
        .context("Failed to inspect the 'task' table schema")?;
    let columns = stmt
        .query_map(params![], |row| row.get::<_, String>(1))
        .context("Failed to read the 'task' table schema")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to read the 'task' table schema")?;
    let missing = columns.is_empty();
    if missing {
        init_schema(conn)?;
    }
    Ok(missing)
}

/// Writes a task's tags into the `tag` table, replacing any existing rows for
/// that task. An empty/`None` set clears the task's tags.
///
/// Task ids exist in two storage forms: older builds stored a 16-byte blob
/// (rusqlite's `uuid` feature), newer writes store canonical hyphenated text
/// so the CRDT can merge them. Tag rows must use the same form as their task
/// row or the foreign key rejects the insert, so the form is read from the
/// task row itself and both forms are cleared on replace.
fn write_task_tags(
    conn: &Connection,
    task_id: &uuid::Uuid,
    tags: &Option<HashSet<String>>,
) -> Result<()> {
    let id_text = task_id.to_string();
    conn.execute(
        "DELETE FROM tag WHERE task_id = ?1 OR task_id = ?2",
        params![task_id, id_text],
    )
    .context("Failed to clear existing tags for the task")?;
    if let Some(tags) = tags {
        // Match the storage form of the task row so the FK holds.
        let form: String = conn
            .query_row(
                "SELECT typeof(id) FROM task WHERE id = ?1 OR id = ?2",
                params![task_id, id_text],
                |row| row.get(0),
            )
            .context("Failed to look up the task while writing tags")?;
        for tag in tags {
            let result = match form.as_str() {
                "blob" => conn.execute(
                    "INSERT INTO tag (task_id, tag) VALUES (?1, ?2)",
                    params![task_id, tag],
                ),
                _ => conn.execute(
                    "INSERT INTO tag (task_id, tag) VALUES (?1, ?2)",
                    params![id_text, tag],
                ),
            };
            result.context("Failed to insert a tag for the task")?;
        }
    }
    Ok(())
}

/// Reads a task's tags from the `tag` table. Returns `None` when the task has
/// no tags. Accepts both task-id storage forms (see [`write_task_tags`]).
fn get_task_tags(conn: &Connection, task_id: &uuid::Uuid) -> Result<Option<HashSet<String>>> {
    let mut stmt = conn
        .prepare("SELECT tag FROM tag WHERE task_id = ?1 OR task_id = ?2")
        .context("Failed to prepare the tag query for a task")?;
    let tags = stmt
        .query_map(params![task_id, task_id.to_string()], |row| {
            row.get::<_, String>(0)
        })
        .context("Failed to read tags for the task")?
        .collect::<std::result::Result<HashSet<_>, _>>()
        .context("Failed to collect tags for the task")?;
    Ok(if tags.is_empty() { None } else { Some(tags) })
}

/// Adds a `&Task` to a SQLite database based on the `&Connection` given.
///
/// The id is bound in the form the database's shape holds: sync-shaped
/// databases store canonical hyphenated text (so the CRDT can merge ids),
/// origin-shaped databases keep the 16-byte blobs origin has always written,
/// byte-for-byte. [`read_task_id`] accepts both on the way back.
pub fn add_to_db(conn: &Connection, task: &Task) -> Result<()> {
    let id: Box<dyn rusqlite::ToSql> = if checklist_sync::migrate::task_is_sync_shaped(conn)? {
        Box::new(task.get_id().to_string())
    } else {
        Box::new(task.get_id())
    };
    conn.execute(
        "INSERT INTO task (id, name, description, latest, urgency, status, date_added, completed_on) 
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &*id,
            &task.name,
            &task.description,
            &task.latest,
            &task.urgency,
            &task.status,
            &task.get_date_added(),
            &task.completed_on,
        ],
    )
    .context("Failed to insert values into database")?;

    write_task_tags(conn, &task.get_id(), &task.tags)?;

    Ok(())
}

/// Updates a `&Task` in a SQLite database based on the `&Connecton` given.
///
/// The predicate matches both task-id storage forms (see
/// [`delete_task_in_db`]): rows written by an older build hold a 16-byte
/// blob and must still be updatable.
pub fn update_task_in_db(conn: &Connection, task: &Task) -> Result<()> {
    let id_text = task.get_id().to_string();
    conn.execute(
        "UPDATE task SET name = ?1, description = ?2, latest = ?3, urgency = ?4, status = ?5, date_added = ?6, completed_on = ?7 WHERE id = ?8 OR id = ?9"
        ,params![
            &task.name,
            &task.description,
            &task.latest,
            &task.urgency,
            &task.status,
            &task.get_date_added(),
            &task.completed_on,
            &task.get_id(),
            id_text
        ]
            ).context("Failed to update values for the task")?;

    // Tags are stored relationally: replace the old set wholesale.
    write_task_tags(conn, &task.get_id(), &task.tags)?;

    Ok(())
}

/// Deletes a `&Task` in a SQLite database based on the `&Connecton` given.
pub fn delete_task_in_db(conn: &Connection, task: &Task) -> Result<()> {
    // The predicates match both task-id storage forms: older builds wrote a
    // 16-byte blob, newer writes canonical hyphenated text (see
    // [`write_task_tags`]).
    let id_text = task.get_id().to_string();

    if checklist_sync::migrate::task_is_sync_shaped(conn)? {
        // The sync-shaped tag table has no FK, so its rows do not cascade:
        // they must go explicitly, or their tombstones would never reach the
        // other devices and the tags would resurface on the next merge.
        conn.execute(
            "DELETE FROM tag WHERE task_id = ?1 OR task_id = ?2",
            params![task.get_id(), id_text],
        )
        .context("Failed to delete the task's tags from the database")?;
    }
    // Origin's tag table declares ON DELETE CASCADE and connections enable
    // PRAGMA foreign_keys, so on an origin-shaped database its rows go with
    // the task automatically.

    conn.execute(
        "DELETE FROM task WHERE id = ?1 OR id = ?2",
        params![&task.get_id(), id_text],
    )
    .context("Failed to delete task from the database")?;
    Ok(())
}

/// Detect whether the `task` table carries the legacy ;-joined `tags` column
/// (pre-V1 format) or not (V1+ format). Used because databases we *read* may
/// be older than us — notably import sources — while ones we *write* are
/// always migrated current first.
fn has_legacy_tags_column(conn: &Connection) -> Result<bool> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(task)")
        .context("Failed to inspect the 'task' table schema")?;
    let names = stmt
        .query_map(params![], |row| row.get::<_, String>(1))
        .context("Failed to read the 'task' table schema")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to read the 'task' table schema")?;
    Ok(names.iter().any(|n| n == "tags"))
}

/// Read a task id, accepting both storage forms.
///
/// Post-migration databases store canonical hyphenated text. Databases written
/// by an older build stored a 16-byte BLOB, because rusqlite's `uuid` feature
/// maps `Uuid` to `Value::Blob` regardless of the column being declared TEXT.
/// `import` can be pointed at such a file, so both are accepted on read.
fn read_task_id(row: &Row, idx: usize) -> rusqlite::Result<Uuid> {
    let conversion_failed = |e: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, e)
    };

    match row.get_ref(idx)? {
        ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes).map_err(|e| conversion_failed(Box::new(e)))?;
            Uuid::parse_str(text).map_err(|e| conversion_failed(Box::new(e)))
        }
        ValueRef::Blob(bytes) => {
            Uuid::from_slice(bytes).map_err(|e| conversion_failed(Box::new(e)))
        }
        other => Err(rusqlite::Error::InvalidColumnType(
            idx,
            "id".to_string(),
            other.data_type(),
        )),
    }
}

/// Returns a `Result<TaskList>` of all tasks in a SQLite database on the `&Connection` given.
///
/// Reads both the current relational format and the legacy ;-joined `tags`
/// column, so older databases (e.g. an import source) load losslessly.
///
/// Rows that fail to deserialize (e.g. a NULL in a NOT NULL column, or a
/// structurally malformed row) are skipped with a warning printed to stderr
/// rather than aborting the entire load. A bad `urgency`/`status` string is
/// handled separately: `FromSql` falls back to the default variant, so those
/// rows still load (see `task::Urgency` / `task::Status`).
pub fn get_all_db_contents(conn: &Connection) -> Result<TaskList> {
    let legacy_tags = has_legacy_tags_column(conn)?;

    // Explicit column list rather than SELECT * so positional reads can't
    // silently shift if the schema changes again.
    let sql = if legacy_tags {
        "SELECT id, name, description, latest, urgency, status, tags, date_added, completed_on
         FROM task"
    } else {
        "SELECT id, name, description, latest, urgency, status, date_added, completed_on
         FROM task"
    };
    let mut stmt = conn
        .prepare(sql)
        .context("Failed to prepare the 'task' query")?;

    let task_iter = stmt
        .query_map(params![], move |row| {
            let tags_entry = if legacy_tags {
                // Legacy format: split the ;-joined string, dropping empty
                // segments exactly as the pre-migration reader did.
                let tags_option: Option<String> = row.get(6)?;
                tags_option.map(|tags| {
                    HashSet::from_iter(
                        tags.split(';')
                            .filter(|p| !p.is_empty())
                            .map(str::to_string),
                    )
                })
            } else {
                None // relational tags filled in per-task below
            };

            let (date_added_idx, completed_idx) = if legacy_tags { (7, 8) } else { (6, 7) };

            Ok(Task::from_sql(
                read_task_id(row, 0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                // urgency and status are read leniently. A CRDT merge can
                // deliver a row where a column was never set by the peer that
                // wrote it; before sync the app was the only writer and always
                // filled both, so a NULL here used to be unreachable. Now it
                // must not take down the TUI on startup.
                row.get::<_, Option<Urgency>>(4)?.unwrap_or_default(),
                row.get::<_, Option<Status>>(5)?.unwrap_or_default(),
                tags_entry,
                row.get(date_added_idx)?,
                row.get(completed_idx)?,
            ))
        })
        .context("Failed to map over the 'task' rows")?;

    let mut task_list = TaskList::new();
    let mut skipped = 0usize;
    for task in task_iter {
        match task {
            Ok(mut t) => {
                if !legacy_tags {
                    t.tags = get_task_tags(conn, &t.get_id())?;
                }
                task_list.tasks.push(t);
            }
            Err(e) => {
                skipped += 1;
                eprintln!("checklist: skipping a malformed task row: {e}");
            }
        }
    }
    if skipped > 0 {
        eprintln!("checklist: {skipped} task(s) skipped due to load errors");
    }

    Ok(task_list)
}

/// Deletes all tasks in a SQLite database on the `&Connection` given.
/// If `hard` is true, this will also DROP the task table.
pub fn remove_all_db_contents(conn: &Connection, hard: bool) -> Result<()> {
    if hard {
        // Dropping a CRDT-tracked table destroys the sync state that every
        // other device's history is anchored to, and the divergence would only
        // show up later as rejected merges. A soft wipe is the supported way to
        // clear a synced database - its tombstones propagate normally.
        //
        // The probe reads sqlite_master rather than asking the extension: a
        // database that once enabled sync must be refused even when the
        // extension file is missing (a `cloudsync_is_enabled` call would fail
        // and the `unwrap_or(false)` would let the wipe through).
        if checklist_sync::cloudsync::is_tracked_probe(conn)? {
            bail!(
                "refusing to drop the task table while sync is enabled.\n\
                 Use `checklist wipe` without --hard, or disable sync first."
            );
        }
        // Drop every user table so the next launch rebuilds from baseline and
        // migrates forward. Sweeping sqlite_master (rather than naming
        // tables) keeps this correct automatically as the schema grows.
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        let tables: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                )
                .context("Failed to list database tables")?;
            stmt.query_map([], |row| row.get::<_, String>(0))
                .context("Failed to list database tables")?
                .collect::<std::result::Result<_, _>>()
                .context("Failed to list database tables")?
        };
        for name in &tables {
            let quoted = format!("\"{}\"", name.replace('"', "\"\""));
            conn.execute(&format!("DROP TABLE IF EXISTS {quoted}"), [])
                .with_context(|| format!("Failed to drop table {name}"))?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        println!("{} table(s) dropped successfully", tables.len());
    } else {
        if checklist_sync::migrate::task_is_sync_shaped(conn)? {
            // No FK cascade in the sync shape: wipe the tag rows explicitly
            // too, so their tombstones propagate like the tasks'.
            conn.execute("DELETE FROM tag", ())
                .context("Failed to wipe all tags from the tag table")?;
        }
        conn.execute("DELETE FROM task", ())
            .context("Failed to wipe all tasks from the task table")?;
        println!("Tasks from 'task' table deleted successfully");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::backend::config::{ConfigDir, read_config};
    use crate::backend::task::{Status, Urgency};
    use std::collections::HashSet;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn get_db_self_heals_a_brand_new_install() {
        // The true first-run state: no config.json, no database file, nothing.
        // get_db should create both and hand back a migrated connection that
        // can immediately store tasks — without any prior `checklist init`.
        let tmp = tempdir().unwrap();
        let dir = ConfigDir::new(tmp.path().to_path_buf());
        assert!(!dir.config_path().exists());
        assert!(!dir.db_path().exists());

        let conn = get_db(false, &dir).unwrap();

        assert!(
            dir.config_path().exists(),
            "config should have been created"
        );
        let config = read_config(&dir).unwrap();
        assert!(
            config.db_path.exists(),
            "database file should have been created"
        );

        // And it should actually be usable end-to-end.
        use crate::backend::task::{Status, Task, Urgency};
        let task = Task::new(
            "First task".to_string(),
            None,
            None,
            Some(Urgency::Low),
            Some(Status::Open),
            Some(HashSet::from_iter(["setup".to_string()])),
        );
        add_to_db(&conn, &task).unwrap();
        let loaded = get_all_db_contents(&conn).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.tasks[0].name, "First task");
        assert_eq!(
            loaded.tasks[0].tags,
            Some(HashSet::from_iter(["setup".to_string()]))
        );
    }

    #[test]
    fn sync_disabled_database_is_untouched_by_the_sync_layer() {
        // A fresh database with sync disabled (the default) must go through
        // origin's migration chain only: the objects origin creates,
        // origin's user_version, and none of the sync crate's artifacts.
        // Re-opening must change nothing.
        let tmp = tempdir().unwrap();
        let dir = ConfigDir::new(tmp.path().to_path_buf());
        let conn = get_db(false, &dir).unwrap();

        let snapshot = |conn: &Connection| -> Vec<String> {
            let mut stmt = conn
                .prepare("SELECT name, COALESCE(sql, type) FROM sqlite_master ORDER BY name")
                .unwrap();
            stmt.query_map([], |r| {
                Ok(format!(
                    "{}:{}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
        };

        let before = snapshot(&conn);
        drop(conn);

        let conn = get_db(false, &dir).unwrap();
        let after = snapshot(&conn);
        assert_eq!(before, after, "re-opening must not change the schema");

        // No sync artifacts: no state table, and no sync-shaped DEFAULTs
        // leaking into tables that origin creates.
        assert!(
            !after.iter().any(|e| e.starts_with("checklist_sync_state")),
            "checklist_sync_state must not appear without opt-in"
        );
        assert!(
            !after.iter().any(|e| e.contains("DEFAULT")),
            "sync-shaped DEFAULTs must not leak into a never-synced DB"
        );

        // user_version belongs to origin's chain, not the sync crate.
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            version as usize,
            crate::backend::migrate::latest_schema_version(),
            "origin's chain must own user_version"
        );
    }

    #[test]
    fn a_task_written_before_the_sync_shape_survives_migration() {
        use crate::backend::task::Task;

        let tmp = tempdir().unwrap();
        let dir = ConfigDir::new(tmp.path().to_path_buf());
        let db_path = dir.db_path();

        // Phase 1 — an older build's data: origin's baseline schema (the
        // ;-joined `tags` column), ids as 16-byte blobs.
        let old = make_connection(&db_path).unwrap();
        init_schema(&old).unwrap();
        let old_id = uuid::Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
        old.execute(
            "INSERT INTO task (id, name, status, tags, date_added)
             VALUES (?1, 'old', 'Open', 'a;b', '2026-08-01T10:00:00+02:00')",
            params![old_id],
        )
        .unwrap();
        let kind: String = old
            .query_row("SELECT typeof(id) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kind, "blob", "precondition: the old build wrote blobs");
        drop(old);

        // Phase 2 — the new build opens the same file. Origin's chain brings
        // it to v1; the sync migration converges it to the sync shape (this
        // is what `attach` does when the extension is present — the CRDT
        // branch is a no-op without it, and the extension path itself is
        // covered by the spike scripts).
        let conn = get_db(false, &dir).unwrap();
        checklist_sync::migrate::migrate(&conn).unwrap();

        // Reads are lenient: the blob id is text now, the tags column is
        // folded into the `tag` table.
        let loaded = get_all_db_contents(&conn).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.tasks[0].get_id(), old_id);
        assert_eq!(
            loaded.tasks[0].tags,
            Some(HashSet::from_iter(["a".to_string(), "b".to_string()]))
        );
        let stored: String = conn
            .query_row("SELECT id FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, old_id.to_string());

        // The update predicate finds the migrated row in either id form...
        let mut updated = loaded.tasks[0].clone();
        updated.name = "old-renamed".to_string();
        updated.tags = Some(HashSet::from_iter([
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
        ]));
        update_task_in_db(&conn, &updated).unwrap();

        // ...and its tag rows stay anchored to the text id.
        let reloaded = get_all_db_contents(&conn).unwrap();
        assert_eq!(reloaded.tasks[0].name, "old-renamed");
        assert_eq!(
            reloaded.tasks[0].tags,
            Some(HashSet::from_iter([
                "a".to_string(),
                "b".to_string(),
                "c".to_string()
            ]))
        );

        // Writes match the sync shape: text ids, and text task_ids in the
        // tag table to match them.
        let fresh = Task::new(
            "fresh".to_string(),
            None,
            None,
            Some(Urgency::Low),
            Some(Status::Open),
            Some(HashSet::from_iter(["x".to_string()])),
        );
        add_to_db(&conn, &fresh).unwrap();
        let id_form: String = conn
            .query_row(
                "SELECT typeof(id) FROM task WHERE id = ?1",
                [fresh.get_id().to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(id_form, "text");
        let tag_form: String = conn
            .query_row(
                "SELECT typeof(task_id) FROM tag WHERE task_id = ?1",
                [fresh.get_id().to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_form, "text");
    }

    /// A migrated, sync-shaped in-memory database: origin's baseline chain
    /// followed by the sync migration (what `sync::attach` does on a
    /// first-enable; the CRDT branch is a no-op without the extension).
    fn sync_shaped_memory_db() -> Connection {
        let mut conn = make_memory_connection().unwrap();
        crate::backend::migrate::run_migrations(&mut conn, None).unwrap();
        checklist_sync::migrate::migrate(&conn).unwrap();
        assert!(checklist_sync::migrate::task_is_sync_shaped(&conn).unwrap());
        conn
    }

    #[test]
    fn deleting_a_tagged_task_in_the_sync_shape_removes_its_tags() {
        use crate::backend::task::Task;

        let conn = sync_shaped_memory_db();
        let task = Task::new(
            "tagged".to_string(),
            None,
            None,
            Some(Urgency::Low),
            Some(Status::Open),
            Some(HashSet::from_iter(["a".to_string(), "b".to_string()])),
        );
        add_to_db(&conn, &task).unwrap();
        let tags: i64 = conn
            .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tags, 2);

        delete_task_in_db(&conn, &task).unwrap();

        let tasks: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        let tags: i64 = conn
            .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, 0);
        assert_eq!(
            tags, 0,
            "tag rows must not outlive their task in the sync shape"
        );
    }

    #[test]
    fn a_soft_wipe_in_the_sync_shape_removes_all_tags() {
        use crate::backend::task::Task;

        let conn = sync_shaped_memory_db();
        for name in ["one", "two"] {
            let task = Task::new(
                name.to_string(),
                None,
                None,
                Some(Urgency::Low),
                Some(Status::Open),
                Some(HashSet::from_iter([format!("tag-{name}")])),
            );
            add_to_db(&conn, &task).unwrap();
        }
        let tags: i64 = conn
            .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tags, 2);

        remove_all_db_contents(&conn, false).unwrap();

        let tasks: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        let tags: i64 = conn
            .query_row("SELECT count(*) FROM tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, 0);
        assert_eq!(
            tags, 0,
            "a soft wipe must leave no orphaned tag rows in the sync shape"
        );
    }

    #[test]
    fn a_tracked_database_refuses_hard_wipe_even_without_the_extension() {
        // A database that once enabled sync keeps cloudsync's bookkeeping
        // tables even if the extension file is gone. `wipe --hard` must
        // refuse it - the probe reads sqlite_master, not the extension - or
        // it would destroy the sync state every other device anchors to.
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("tracked.sqlite");

        // Stand up the bookkeeping exactly as cloudsync 1.1.2 leaves it after
        // cloudsync_init('task'): the config tables it always creates.
        let mut conn = make_connection(&db_path).unwrap();
        init_schema(&conn).unwrap();
        crate::backend::migrate::run_migrations(&mut conn, Some(&db_path)).unwrap();
        conn.execute(
            "CREATE TABLE cloudsync_table_settings (
                tbl_name TEXT NOT NULL,
                col_name TEXT NOT NULL,
                key      TEXT,
                value    TEXT,
                PRIMARY KEY (tbl_name, col_name, key)
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cloudsync_table_settings VALUES ('task', '*', 'algo', 'cls')",
            [],
        )
        .unwrap();
        drop(conn);

        // No extension is loaded (none exists here at all). The wipe must
        // refuse with the alternatives message, not fall through to wiping.
        let conn = make_connection(&db_path).unwrap();
        let err = remove_all_db_contents(&conn, true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("refusing to drop the task table while sync is enabled"),
            "expected the refusal message, got: {msg}"
        );
        assert!(
            msg.contains("checklist wipe"),
            "the message must point at the alternatives"
        );
        // And the data is untouched.
        let tasks: i64 = conn
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, 0, "the table itself must survive the refusal");

        // A clean database still hard-wipes fine.
        let clean_path = tmp.path().join("clean.sqlite");
        let mut clean = make_connection(&clean_path).unwrap();
        init_schema(&clean).unwrap();
        crate::backend::migrate::run_migrations(&mut clean, Some(&clean_path)).unwrap();
        remove_all_db_contents(&clean, true).unwrap();
        let n: i64 = clean
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'task'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "a clean database must still hard-wipe");
    }

    #[test]
    fn create_db() {
        let tmp = tempdir().unwrap();
        let dir = ConfigDir::new(tmp.path().to_path_buf());
        let db_path = dir.db_path();
        assert!(!db_path.exists());

        create_sqlite_db(&dir).unwrap();

        let config = read_config(&dir).unwrap();
        assert!(config.db_path.exists());
        let _ = make_connection(&config.db_path).unwrap();
        // tempdir is removed automatically on drop; no manual wipe needed.
    }

    #[test]
    fn add_delete_to_database() {
        let tmp = tempdir().unwrap();
        let dir = ConfigDir::new(tmp.path().to_path_buf());
        let conn = get_db(true, &dir).unwrap();

        let new_task = Task::new(
            "My new task".to_string(),
            Some("New description".to_string()),
            Some("New latest".to_string()),
            Some(Urgency::Critical),
            Some(Status::Open),
            Some(HashSet::from_iter(vec![
                String::from("Tag1"),
                String::from("Tag2"),
            ])),
        );
        add_to_db(&conn, &new_task).unwrap();

        // Check if data we get back from database matches
        let task_list = get_all_db_contents(&conn).unwrap();
        assert_eq!(task_list.len(), 1);
        let task = task_list.tasks.first().unwrap();
        assert_eq!(task.name, "My new task".to_string());
        assert_eq!(task.description, Some("New description".to_string()));
        assert_eq!(task.latest, Some("New latest".to_string()));
        assert_eq!(task.urgency, Urgency::Critical);
        assert_eq!(task.status, Status::Open);
        assert_eq!(
            task.tags,
            Some(HashSet::from_iter(vec![
                String::from("Tag1"),
                String::from("Tag2"),
            ]))
        );
        assert!(task.completed_on.is_none());

        // Let's see if delete works as well!
        delete_task_in_db(&conn, &new_task).unwrap();
        let task_list = get_all_db_contents(&conn).unwrap();
        assert_eq!(task_list.len(), 0);
    }
}

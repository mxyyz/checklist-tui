//! Thin wrapper over the `sqlite-sync` (cloudsync) loadable extension.
//!
//! Only the payload primitives are used. The extension's own network layer
//! (`cloudsync_network_*`) talks to a vendor-hosted service at a compiled-in
//! address and is deliberately never touched — transport is entirely ours.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, LoadExtensionGuard, params};

use crate::schema::{PREFERENCES_TABLE, TAG_TABLE, TASK_TABLE};

/// One transport-sized payload produced by `cloudsync_payload_chunks`.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub payload: Vec<u8>,
    pub chunk_index: i64,
    pub watermark_db_version: i64,
}

/// Load the extension into `conn`.
///
/// # Safety
///
/// Loading a SQLite extension executes arbitrary native code from `path`. The
/// caller is responsible for the provenance of that file; `checklist sync
/// install` verifies a pinned checksum before writing it.
pub fn load(conn: &Connection, path: &Path) -> Result<()> {
    if !path.exists() {
        bail!(
            "cloudsync extension not found at {}\nrun `checklist sync install` first",
            path.display()
        );
    }
    // SAFETY: see the doc comment. The guard re-disables extension loading on
    // drop so the connection does not stay loadable for the rest of its life.
    unsafe {
        let _guard =
            LoadExtensionGuard::new(conn).context("failed to enable SQLite extension loading")?;
        conn.load_extension(path, None::<&str>).with_context(|| {
            // SQLite retries the path with an extra platform suffix when dlopen
            // fails, so the error it surfaces names a file ending in ".so.so"
            // that was never supposed to exist. The real cause is almost always
            // an unresolved shared-library dependency of the extension itself.
            format!(
                "failed to load cloudsync from {}\n\
                 if the error mentions a path ending in '.so.so', dlopen failed for \
                 another reason - check `ldd {}` for missing libraries",
                path.display(),
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Extension version string, e.g. `1.1.2`. Also a cheap "is it loaded" probe.
pub fn version(conn: &Connection) -> Result<String> {
    conn.query_row("SELECT cloudsync_version()", [], |r| r.get(0))
        .context("cloudsync_version() failed - is the extension loaded?")
}

/// Enable CRDT tracking on `table`. Idempotent; the configuration is stored
/// in the database and reloaded automatically with the extension.
pub fn init_table(conn: &Connection, table: &str) -> Result<()> {
    conn.query_row("SELECT cloudsync_init(?1)", params![table], |_| Ok(()))
        .with_context(|| format!("cloudsync_init('{table}') failed"))?;
    Ok(())
}

/// Enable CRDT tracking on the `task` table.
pub fn init_task_table(conn: &Connection) -> Result<()> {
    init_table(conn, TASK_TABLE)
}

/// Enable CRDT tracking on the `tag` table.
pub fn init_tag_table(conn: &Connection) -> Result<()> {
    init_table(conn, TAG_TABLE)
}

/// Enable CRDT tracking on the `preferences` table.
pub fn init_preferences_table(conn: &Connection) -> Result<()> {
    init_table(conn, PREFERENCES_TABLE)
}

/// Whether CRDT tracking is already enabled on `table`. Tolerates the
/// extension not being loaded (returns `false`), so it doubles as a cheap
/// "is this database CRDT-tracked" probe **when the extension is loaded**.
/// For a probe that must not depend on the extension at all, see
/// [`is_tracked_probe`].
pub fn is_enabled_on(conn: &Connection, table: &str) -> Result<bool> {
    let enabled: i64 = conn
        .query_row("SELECT cloudsync_is_enabled(?1)", params![table], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    Ok(enabled != 0)
}

/// Whether CRDT tracking is already enabled on the `task` table.
pub fn is_enabled(conn: &Connection) -> Result<bool> {
    is_enabled_on(conn, TASK_TABLE)
}

/// Whether this database carries cloudsync's CRDT bookkeeping tables,
/// judged purely from `sqlite_master`.
///
/// Unlike [`is_enabled_on`], this works with the extension **not loaded** -
/// even with the extension file missing entirely - because it only reads
/// the schema. A database that once enabled sync keeps these tables until
/// it is explicitly hard-wiped, so this is the right guard for destructive
/// operations: the extension being absent must not make a tracked database
/// look pristine.
pub fn is_tracked_probe(conn: &Connection) -> Result<bool> {
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master
              WHERE type = 'table' AND name = 'cloudsync_table_settings'",
            [],
            |r| r.get(0),
        )
        .context("failed to probe sqlite_master for cloudsync tables")?;
    Ok(n > 0)
}

/// This peer's site id, canonical hyphenated form.
pub fn site_id(conn: &Connection) -> Result<String> {
    conn.query_row("SELECT cloudsync_uuid_text(cloudsync_siteid())", [], |r| {
        r.get(0)
    })
    .context("failed to read cloudsync site id")
}

/// Current local database version.
pub fn db_version(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT cloudsync_db_version()", [], |r| r.get(0))
        .context("failed to read cloudsync db version")
}

/// Outbound deltas for a peer: everything after `since_db_version` that did
/// **not** originate at `exclude_site_id`.
///
/// Excluding the requesting peer's own site is what stops a device receiving
/// its own changes back.
pub fn chunks_for_peer(
    conn: &Connection,
    exclude_site_id: &str,
    since_db_version: i64,
) -> Result<Vec<Chunk>> {
    chunks(conn, exclude_site_id, since_db_version, true)
}

/// Outbound deltas that originated **at** `site_id`, after `since_db_version`.
///
/// This is the push direction: a client sends only what it authored. Anything
/// it merged from elsewhere came through the relay already, so re-sending it
/// would be pure duplication.
pub fn chunks_from_site(
    conn: &Connection,
    site_id: &str,
    since_db_version: i64,
) -> Result<Vec<Chunk>> {
    chunks(conn, site_id, since_db_version, false)
}

fn chunks(
    conn: &Connection,
    site_id: &str,
    since_db_version: i64,
    exclude: bool,
) -> Result<Vec<Chunk>> {
    let mut stmt = conn
        .prepare(
            "SELECT payload, chunk_index, watermark_db_version
               FROM cloudsync_payload_chunks
              WHERE site_id = cloudsync_uuid_blob(?1)
                AND exclude_filter_site_id = ?3
                AND since_db_version = ?2
              ORDER BY chunk_index",
        )
        .context("failed to prepare cloudsync_payload_chunks query")?;

    let rows = stmt
        .query_map(params![site_id, since_db_version, exclude as i64], |row| {
            Ok(Chunk {
                payload: row.get(0)?,
                chunk_index: row.get(1)?,
                watermark_db_version: row.get(2)?,
            })
        })
        .context("failed to read payload chunks")?;

    let mut out = Vec::new();
    for chunk in rows {
        out.push(chunk.context("failed to decode a payload chunk")?);
    }
    Ok(out)
}

/// Merge one inbound chunk. Idempotent by construction - re-applying a chunk
/// that was already merged is a no-op, which is what makes an interrupted sync
/// safe to simply retry.
pub fn apply_payload(conn: &Connection, payload: &[u8]) -> Result<()> {
    conn.query_row(
        "SELECT cloudsync_payload_apply(?1)",
        params![payload],
        |_| Ok(()),
    )
    .context("cloudsync_payload_apply failed")?;
    Ok(())
}

/// Release the extension's resources.
///
/// Not optional: the extension holds a prepared statement open, so a connection
/// closed without this returns `SQLITE_BUSY` ("unable to close due to
/// unfinalized statements").
pub fn terminate(conn: &Connection) -> Result<()> {
    conn.query_row("SELECT cloudsync_terminate()", [], |_| Ok(()))
        .context("cloudsync_terminate() failed")?;
    Ok(())
}

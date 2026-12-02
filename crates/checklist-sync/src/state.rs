//! Local, unsynced bookkeeping: the pull watermark and the last-sync stamp.
//!
//! Kept in `checklist_sync_state` rather than a file so it can never drift out
//! of step with the database it describes - copy the `.sqlite` file to a new
//! machine and the watermark travels with it.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::schema::SYNC_STATE_SCHEMA;

const PULL_WATERMARK: &str = "pull_watermark";
const PUSH_WATERMARK: &str = "push_watermark";
const LAST_SYNC: &str = "last_sync";
const SYNC_SCHEMA_VERSION: &str = "sync_schema_version";
const THEME_FINGERPRINT: &str = "theme_fingerprint";
const SETTINGS_FINGERPRINT: &str = "settings_fingerprint";

pub fn ensure_table(conn: &Connection) -> Result<()> {
    conn.execute(SYNC_STATE_SCHEMA, [])
        .context("failed to create checklist_sync_state")?;
    Ok(())
}

fn get(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM checklist_sync_state WHERE key = ?1",
        params![key],
        |r| r.get(0),
    )
    .optional()
    .with_context(|| format!("failed to read sync state '{key}'"))
}

fn set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO checklist_sync_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .with_context(|| format!("failed to write sync state '{key}'"))?;
    Ok(())
}

/// Highest relay watermark this device has fully applied. `0` means "pull
/// everything", which is also the correct value for a fresh device.
pub fn pull_watermark(conn: &Connection) -> Result<i64> {
    Ok(get(conn, PULL_WATERMARK)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// Only ever called after every chunk in a batch has been applied. Advancing it
/// early would silently skip changes.
pub fn set_pull_watermark(conn: &Connection, watermark: i64) -> Result<()> {
    set(conn, PULL_WATERMARK, &watermark.to_string())
}

/// Highest local db version this device has successfully handed to the relay.
///
/// Without this the client would re-send its entire history on every sync -
/// correct, because merges are idempotent, but O(history) per round.
pub fn push_watermark(conn: &Connection) -> Result<i64> {
    Ok(get(conn, PUSH_WATERMARK)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// Only ever called once the relay has accepted the batch.
pub fn set_push_watermark(conn: &Connection, watermark: i64) -> Result<()> {
    set(conn, PUSH_WATERMARK, &watermark.to_string())
}

pub fn last_sync(conn: &Connection) -> Result<Option<String>> {
    get(conn, LAST_SYNC)
}

pub fn set_last_sync(conn: &Connection, stamp: &str) -> Result<()> {
    set(conn, LAST_SYNC, stamp)
}

/// The sync schema version the database has been converged to, or `0` when
/// the sync migration has not run.
///
/// This is the migration marker. It deliberately lives here rather than in
/// `PRAGMA user_version`, which origin's migration chain owns: a
/// never-synced database keeps origin's version number untouched.
pub fn sync_schema_version(conn: &Connection) -> Result<i32> {
    match get(conn, SYNC_SCHEMA_VERSION) {
        Ok(v) => Ok(v.and_then(|v| v.parse().ok()).unwrap_or(0)),
        // No state table yet (a database the sync migration never ran on)
        // is, by definition, not migrated.
        Err(_) => Ok(0),
    }
}

pub fn set_sync_schema_version(conn: &Connection, version: i32) -> Result<()> {
    set(conn, SYNC_SCHEMA_VERSION, &version.to_string())
}

/// The hash of the theme as this device last published (or applied) it -
/// the local edit detector for theme sync (see `preferences::KEY_THEME`).
///
/// `None` means "this device has not adopted a synced theme yet".
pub fn theme_fingerprint(conn: &Connection) -> Result<Option<String>> {
    get(conn, THEME_FINGERPRINT)
}

pub fn set_theme_fingerprint(conn: &Connection, fingerprint: &str) -> Result<()> {
    set(conn, THEME_FINGERPRINT, fingerprint)
}

/// The hash of the settings (display filter, sort order) as this device last
/// published (or applied) them - the local edit detector for settings sync.
///
/// `None` means "not adopted yet".
pub fn settings_fingerprint(conn: &Connection) -> Result<Option<String>> {
    get(conn, SETTINGS_FINGERPRINT)
}

pub fn set_settings_fingerprint(conn: &Connection, fingerprint: &str) -> Result<()> {
    set(conn, SETTINGS_FINGERPRINT, fingerprint)
}

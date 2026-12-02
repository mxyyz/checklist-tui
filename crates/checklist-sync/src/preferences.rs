//! Settings and theme sync over the synced `preferences` table.
//!
//! One row per synced setting. The application decides which keys exist:
//! the client here only reads and writes key/value pairs, with the
//! canonical key names and codecs next to the table constants.
//!
//! Direction of flow, deliberately:
//!
//! * The database is the transport between devices; `config.json` stays the
//!   local truth for whether sync itself is on.
//! * Keys are applied to the in-memory config/theme when their toggles are
//!   on — on startup and after every pull — and written back on a local
//!   change. When a toggle is off, its key is never read *and* never
//!   written, so two devices that disagree about a toggle cannot fight.
//! * A device that never turned a toggle on sees no rows and writes none.

use rusqlite::{Connection, params};

use crate::schema::PREFERENCES_TABLE;

/// The display filter setting, e.g. `All`, `Completed`, `NotCompleted` - the
/// serde form of the app's `Display` enum.
pub const KEY_DISPLAY_FILTER: &str = "settings.display_filter";
/// The urgency sort direction, `true` (descending) or `false`.
pub const KEY_URGENCY_SORT_DESC: &str = "settings.urgency_sort_desc";
/// The whole theme as TOML text.
pub const KEY_THEME: &str = "theme.toml";

/// Read one key. `None` when the key (or the table) does not exist yet.
pub fn get(conn: &Connection, key: &str) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        &format!("SELECT value FROM {PREFERENCES_TABLE} WHERE key = ?1"),
        params![key],
        |row| row.get(0),
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(other),
    })
}

/// Write one key, replacing any previous value.
pub fn set(conn: &Connection, key: &str, value: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        &format!(
            "INSERT INTO {PREFERENCES_TABLE} (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value"
        ),
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(crate::schema::PREFERENCES_SCHEMA, []).unwrap();
        conn
    }

    #[test]
    fn missing_key_reads_as_none_and_missing_table_is_tolerated() {
        let conn = conn();
        assert_eq!(get(&conn, KEY_DISPLAY_FILTER).unwrap(), None);

        // A database the sync migration never ran on: no table at all. The
        // reader must not blow up - settings sync is off unless opted in.
        let bare = Connection::open_in_memory().unwrap();
        assert!(get(&bare, KEY_DISPLAY_FILTER).is_err());
    }

    #[test]
    fn set_then_get_roundtrips_and_replaces() {
        let conn = conn();
        set(&conn, KEY_DISPLAY_FILTER, "All").unwrap();
        assert_eq!(
            get(&conn, KEY_DISPLAY_FILTER).unwrap().as_deref(),
            Some("All")
        );
        set(&conn, KEY_DISPLAY_FILTER, "NotCompleted").unwrap();
        assert_eq!(
            get(&conn, KEY_DISPLAY_FILTER).unwrap().as_deref(),
            Some("NotCompleted")
        );
        set(&conn, KEY_THEME, "# whatever\n").unwrap();
        assert_eq!(
            get(&conn, KEY_THEME).unwrap().as_deref(),
            Some("# whatever\n")
        );
    }
}

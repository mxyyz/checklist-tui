//! Settings and theme sync: the `preferences` table meets the in-memory
//! config and theme.
//!
//! Direction of flow (per the design): the synced table is the transport
//! between devices. Keys are applied to the in-memory config/theme on
//! startup and after every pull **when their toggles are on**, and written
//! back when the user changes something locally. When a toggle is off the
//! key is neither read nor written, so devices that disagree about a toggle
//! cannot fight over the value.
//!
//! Local-edit detection is fingerprint-based. After this device publishes
//! (or adopts) a value it records a hash of what it wrote; on the next
//! reconcile, a value whose hash still matches the fingerprint is "ours,
//! unchanged" and is skipped, while a changed hash means a remote edit that
//! must be applied. This keeps the loop silent when nothing moved and
//! prevents a locally-changed setting from being immediately clobbered by
//! the stale row that is still in the table.

use anyhow::{Context, Result};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use checklist_sync::preferences as prefs;
use checklist_sync::state;

use crate::backend::config::Config;
use crate::display::theme::Theme;

/// SHA-256 of the value, hex-encoded; `None` for an absent value.
fn fingerprint(value: Option<&str>) -> Option<String> {
    value.map(|v| {
        let mut hasher = Sha256::new();
        hasher.update(v.as_bytes());
        let digest = hasher.finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// Serialize the config's syncable settings the canonical way: the display
/// filter and the sort direction in their serde forms, one per line. One
/// string, one hash, one row.
fn settings_value(config: &Config) -> Result<String> {
    let filter = serde_json::to_string(&config.display_filter)
        .context("failed to serialize the display filter")?;
    let sort = serde_json::to_string(&config.urgency_sort_desc)
        .context("failed to serialize the sort direction")?;
    Ok(format!("{filter}\n{sort}"))
}

fn apply_settings_value(config: &mut Config, value: &str) -> Result<()> {
    // Serde's parse keeps this honest: whatever lands in the table must be a
    // value the current build understands, or the key is ignored rather than
    // corrupting the config. `Display`'s serde form is its bare name, e.g.
    // `NotCompleted`.
    let (filter, sort) = value
        .split_once('\n')
        .with_context(|| "settings value is malformed")?;
    config.display_filter = serde_json::from_str(filter)
        .with_context(|| format!("unknown display filter: {filter:?}"))?;
    config.urgency_sort_desc =
        serde_json::from_str(sort).with_context(|| format!("unknown sort direction: {sort:?}"))?;
    Ok(())
}

/// The theme's canonical wire form: TOML, exactly what `theme.toml` holds.
fn theme_value(theme: &Theme) -> Result<String> {
    toml::to_string(theme).context("failed to serialize the theme")
}

/// Publish the settings row when settings sync is on.
///
/// Called on a local settings change (the `s`/`f` keys), so this device's
/// preference becomes the merged truth on the next push.
pub fn publish_settings(conn: &Connection, config: &Config) -> Result<()> {
    if !config.sync.settings {
        return Ok(());
    }
    let value = settings_value(config)?;
    prefs::set(conn, prefs::KEY_DISPLAY_FILTER, &value)
        .context("failed to write the settings row")?;
    state::set_settings_fingerprint(conn, &fingerprint(Some(&value)).expect("value present"))
        .context("failed to record the settings fingerprint")?;
    Ok(())
}

/// Publish the theme row when theme sync is on.
///
/// Called at startup, when the in-memory theme is exactly what the user's
/// `theme.toml` holds: a hand-edit between runs publishes as a local change.
pub fn publish_theme(conn: &Connection, theme: &Theme, theme_on: bool) -> Result<()> {
    if !theme_on {
        return Ok(());
    }
    let value = theme_value(theme)?;
    prefs::set(conn, prefs::KEY_THEME, &value).context("failed to write the theme row")?;
    state::set_theme_fingerprint(conn, &fingerprint(Some(&value)).expect("value present"))
        .context("failed to record the theme fingerprint")?;
    Ok(())
}

/// One reconcile pass: make the in-memory config and theme reflect the synced
/// keys when their toggles are on, recording what was adopted.
///
/// The recorded fingerprint — what this device last published or adopted, in
/// `checklist_sync_state` — decides whether the row is a **remote change**:
/// only a row whose fingerprint differs from the recorded one is applied. A
/// row we published ourselves is "ours, unchanged", and is left alone even
/// when the local value has since moved on (a hand edit between runs must
/// win, not be reverted). This is what keeps two devices from fighting and
/// a local edit from being clobbered by the stale row that is still in the
/// table.
///
/// Returns [`Reconciled`] so the caller persists exactly what changed: the
/// settings land in `config.json` (which it owns anyway) and an adopted
/// theme is written to `theme.toml`, so the adoption survives the next run
/// instead of being re-read away.
///
/// Errors are returned rather than swallowed: a sync-shaped database with a
/// broken `preferences` row is a real fault, not an offline relay.
pub fn reconcile(conn: &Connection, config: &mut Config, theme: &mut Theme) -> Result<Reconciled> {
    let mut out = Reconciled::default();

    if config.sync.settings {
        let row = prefs::get(conn, prefs::KEY_DISPLAY_FILTER)
            .context("failed to read the settings row")?;
        let recorded = state::settings_fingerprint(conn)?;
        match (row.as_deref(), recorded.as_deref()) {
            // No row yet (a fresh database, or nobody published): nothing to
            // adopt, nothing to record.
            (None, _) => {}
            // A row whose fingerprint still matches what we last wrote: ours,
            // unchanged - even if the local value differs.
            (Some(_), Some(fp)) if fingerprint(row.as_deref()).as_deref() == Some(fp) => {}
            // A genuinely new remote value: adopt it and move the recorded
            // fingerprint with it.
            (Some(value), _) => {
                apply_settings_value(config, value)?;
                let fp = fingerprint(Some(value)).context("value present")?;
                state::set_settings_fingerprint(conn, &fp)
                    .context("failed to record the settings fingerprint")?;
                out.settings = true;
            }
        }
    }

    if config.sync.theme {
        let row = prefs::get(conn, prefs::KEY_THEME).context("failed to read the theme row")?;
        let recorded = state::theme_fingerprint(conn)?;
        match (row.as_deref(), recorded.as_deref()) {
            (None, _) => {}
            (Some(_), Some(fp)) if fingerprint(row.as_deref()).as_deref() == Some(fp) => {}
            (Some(value), _) => {
                *theme = toml::from_str(value)
                    .with_context(|| "the synced theme row failed to parse")?;
                let fp = fingerprint(Some(value)).context("value present")?;
                state::set_theme_fingerprint(conn, &fp)
                    .context("failed to record the theme fingerprint")?;
                out.theme = true;
            }
        }
    }

    Ok(out)
}

/// What one reconcile pass adopted, so the caller persists exactly that.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// The display filter / sort order were adopted from the table.
    pub settings: bool,
    /// The theme was adopted; write it to `theme.toml` to survive the run.
    pub theme: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::config::{Config, SyncConfig};
    use crate::backend::task::Display;
    use crate::display::theme::Theme;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(checklist_sync::schema::PREFERENCES_SCHEMA, [])
            .unwrap();
        checklist_sync::state::ensure_table(&conn).unwrap();
        conn
    }

    fn config(settings: bool, theme: bool) -> Config {
        Config {
            db_path: "unused".into(),
            display_filter: Display::All,
            urgency_sort_desc: true,
            sync: SyncConfig {
                settings,
                theme,
                ..SyncConfig::default()
            },
        }
    }

    #[test]
    fn toggles_off_mean_no_reads_and_no_writes() {
        let conn = conn();
        let mut cfg = config(false, false);
        let mut theme = Theme::default();

        // A remote device wrote both rows; this device must ignore them.
        prefs::set(&conn, prefs::KEY_DISPLAY_FILTER, "\"Completed\"\nfalse").unwrap();
        prefs::set(&conn, prefs::KEY_THEME, "nothing = \"should change\"").unwrap();

        let adopted = reconcile(&conn, &mut cfg, &mut theme).unwrap();
        assert_eq!(adopted, Reconciled::default());
        assert!(matches!(cfg.display_filter, Display::All));
        assert!(cfg.urgency_sort_desc);

        // And publishing with the toggles off must not touch the rows.
        let remote_settings = prefs::get(&conn, prefs::KEY_DISPLAY_FILTER).unwrap();
        let remote_theme = prefs::get(&conn, prefs::KEY_THEME).unwrap();
        publish_settings(&conn, &cfg).unwrap();
        publish_theme(&conn, &theme, cfg.sync.theme).unwrap();
        assert_eq!(
            prefs::get(&conn, prefs::KEY_DISPLAY_FILTER).unwrap(),
            remote_settings,
            "a device with settings sync off must not overwrite the row"
        );
        assert_eq!(
            prefs::get(&conn, prefs::KEY_THEME).unwrap(),
            remote_theme,
            "a device with theme sync off must not overwrite the row"
        );
    }

    #[test]
    fn a_remote_change_applies_and_a_matching_value_is_silent() {
        let conn = conn();
        let mut cfg = config(true, false);

        // Device B wrote a filter change; A adopts it.
        prefs::set(&conn, prefs::KEY_DISPLAY_FILTER, "\"NotCompleted\"\nfalse").unwrap();
        let adopted = reconcile(&conn, &mut cfg, &mut Theme::default()).unwrap();
        assert!(adopted.settings);
        assert!(matches!(cfg.display_filter, Display::NotCompleted));
        assert!(!cfg.urgency_sort_desc);

        // Reconciling again with the same row: nothing to do. The recorded
        // fingerprint says the row is ours.
        let adopted = reconcile(&conn, &mut cfg, &mut Theme::default()).unwrap();
        assert_eq!(adopted, Reconciled::default());
    }

    #[test]
    fn a_hand_edit_between_runs_is_not_clobbered() {
        let conn = conn();
        let mut cfg = config(true, false);

        // This device published All/true, then the user changed the filter
        // by hand (config.json edited between runs, say): the row is still
        // our old one and must NOT be re-applied.
        prefs::set(&conn, prefs::KEY_DISPLAY_FILTER, "\"All\"\ntrue").unwrap();
        state::set_settings_fingerprint(
            &conn,
            &fingerprint(Some("\"All\"\ntrue")).expect("value present"),
        )
        .unwrap();
        cfg.display_filter = Display::Completed;
        let adopted = reconcile(&conn, &mut cfg, &mut Theme::default()).unwrap();
        assert_eq!(
            adopted,
            Reconciled::default(),
            "a recorded fingerprint matching the row means ours, unchanged"
        );
        assert!(
            matches!(cfg.display_filter, Display::Completed),
            "the hand edit must survive"
        );
    }

    #[test]
    fn a_local_change_publishes_and_is_not_clobbered() {
        let conn = conn();
        let mut cfg = config(true, false);

        // This device previously published All/true.
        prefs::set(&conn, prefs::KEY_DISPLAY_FILTER, "\"All\"\ntrue").unwrap();
        state::set_settings_fingerprint(
            &conn,
            &fingerprint(Some("\"All\"\ntrue")).expect("value present"),
        )
        .unwrap();
        assert_eq!(
            reconcile(&conn, &mut cfg, &mut Theme::default()).unwrap(),
            Reconciled::default()
        );

        // The user flips the sort: the change publishes, the fingerprint
        // moves with it, and the stale remote row is overwritten.
        cfg.urgency_sort_desc = false;
        publish_settings(&conn, &cfg).unwrap();
        assert_eq!(
            prefs::get(&conn, prefs::KEY_DISPLAY_FILTER)
                .unwrap()
                .as_deref(),
            Some("\"All\"\nfalse")
        );
        assert_eq!(
            reconcile(&conn, &mut cfg, &mut Theme::default()).unwrap(),
            Reconciled::default()
        );
    }

    #[test]
    fn theme_rows_adopt_and_publish() {
        let conn = conn();
        let mut cfg = config(false, true);
        let mut theme = Theme::default();

        // A remote theme lands: it is adopted verbatim. It must differ from
        // the local theme, or there is nothing to adopt.
        let mut remote: Theme =
            toml::from_str(&toml::to_string(&Theme::default()).unwrap()).unwrap();
        remote.theme_colors.selected_style = ratatui::style::Color::Green;
        prefs::set(&conn, prefs::KEY_THEME, &toml::to_string(&remote).unwrap()).unwrap();
        let adopted = reconcile(&conn, &mut cfg, &mut theme).unwrap();
        assert!(adopted.theme);
        assert_eq!(
            theme.theme_colors.selected_style,
            ratatui::style::Color::Green
        );

        // Silence on the second pass.
        assert_eq!(
            reconcile(&conn, &mut cfg, &mut theme).unwrap(),
            Reconciled::default()
        );

        // A local theme edit (fresh from theme.toml) publishes. Build the
        // edited theme by round-tripping the default through TOML, so the
        // test needs no Clone on the app's theme type.
        let mut edited: Theme =
            toml::from_str(&toml::to_string(&Theme::default()).unwrap()).unwrap();
        edited.theme_colors.selected_style = ratatui::style::Color::Cyan;
        publish_theme(&conn, &edited, cfg.sync.theme).unwrap();
        assert_eq!(
            prefs::get(&conn, prefs::KEY_THEME).unwrap().as_deref(),
            Some(toml::to_string(&edited).unwrap().as_str())
        );
    }
}

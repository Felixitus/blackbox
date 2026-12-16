//! SQLite persistence: current system state, change journal and sessions.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

use crate::error::Result;
use crate::load::ProcessLoad;
use crate::model::{Category, ChangeEvent, ChangeKind, CounterTest, Fact, Session, SessionMetrics, Timestamp};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS state (
    category TEXT NOT NULL,
    key      TEXT NOT NULL,
    label    TEXT NOT NULL,
    value    TEXT NOT NULL,
    PRIMARY KEY (category, key)
);
CREATE TABLE IF NOT EXISTS baseline (
    category TEXT PRIMARY KEY,
    taken_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS changes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    detected_at INTEGER NOT NULL,
    category    TEXT NOT NULL,
    key         TEXT NOT NULL,
    label       TEXT NOT NULL,
    kind        TEXT NOT NULL,
    old_value   TEXT,
    new_value   TEXT
);
CREATE INDEX IF NOT EXISTS idx_changes_time ON changes(detected_at);
CREATE TABLE IF NOT EXISTS sessions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    game_id       TEXT NOT NULL,
    game_name     TEXT NOT NULL,
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER,
    frames        INTEGER,
    avg_fps       REAL,
    p1_low_fps    REAL,
    p01_low_fps   REAL,
    median_ft_ms  REAL,
    stutters_min  REAL,
    active_secs   REAL,
    capture_note  TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_game ON sessions(game_id, started_at);
CREATE TABLE IF NOT EXISTS countertests (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id INTEGER NOT NULL,
    category   TEXT NOT NULL,
    key        TEXT NOT NULL,
    label      TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS session_processes (
    session_id INTEGER NOT NULL,
    name       TEXT NOT NULL,
    avg_cpu    REAL NOT NULL,
    peak_cpu   REAL NOT NULL,
    PRIMARY KEY (session_id, name)
);
"#;

/// One difference found by a scan, before it gets an id.
struct Diff {
    key: String,
    label: String,
    kind: ChangeKind,
    old_value: Option<String>,
    new_value: Option<String>,
}

/// Version of the database layout, stored in SQLite's `user_version`.
/// Version 3 changes no tables: it marks that the migrations below ran, so
/// they no longer write to the database on every start. Version 4 identifies
/// displays by their monitor instead of the Windows display number.
pub const SCHEMA_VERSION: i64 = 4;

/// Journal value of a removed Windows update that a newer installed update
/// replaced. Such removals are no suspects.
pub const SUPERSEDED: &str = "superseded";

/// `KB5066835` -> 5066835
fn kb_number(key: &str) -> Option<u64> {
    key.strip_prefix("KB")?.parse().ok()
}

/// How long a connection waits for another one's write lock.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Read the layout version and refuse databases of newer releases.
fn check_version(conn: &Connection) -> Result<i64> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(crate::error::Error::Other(crate::tr!(
            "Die Datenbank stammt von einer neueren Blackbox-Version ({version}). Bitte Blackbox aktualisieren.",
            "The database was written by a newer Blackbox version ({version}). Please update Blackbox."
        )));
    }
    Ok(version)
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        // The background service and the window's commands use the database
        // at the same time; a writer waits for the other instead of failing
        // with "database is locked".
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Store> {
        // An up-to-date database is only read here: opening it takes no write
        // lock, so it never waits for (or blocks) the other connections.
        if check_version(&conn)? == SCHEMA_VERSION {
            return Ok(Store { conn });
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another connection may have migrated while this one waited.
        let version = check_version(&tx)?;
        if version < SCHEMA_VERSION {
            tx.execute_batch(SCHEMA)?;
            // Every step is idempotent, so a database of any earlier version
            // (including the unversioned first releases) is brought up to date.
            add_column_if_missing(&tx, "sessions", "excluded", "INTEGER NOT NULL DEFAULT 0")?;
            add_column_if_missing(&tx, "sessions", "load_samples", "INTEGER")?;
            add_column_if_missing(&tx, "sessions", "active_secs", "REAL")?;
            add_column_if_missing(&tx, "sessions", "rebaseline", "INTEGER NOT NULL DEFAULT 0")?;
            migrate_value_codes(&tx)?;
            if version < 2 {
                // Version 2 measures only foreground gameplay. Older figures
                // averaged menus and background time and are not comparable.
                tx.execute("UPDATE sessions SET excluded = 1 WHERE frames IS NOT NULL AND active_secs IS NULL", [])?;
            }
            if version < 4 {
                // Display entries were keyed by the Windows display number
                // (DISPLAYn), which changes after reboots. Dropping them with
                // their baseline lets the next scan record the new keys silently.
                tx.execute_batch(
                    "DELETE FROM state WHERE category = 'display'; DELETE FROM baseline WHERE category = 'display';",
                )?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
        Ok(Store { conn })
    }

    // ---- state & change journal -------------------------------------------------

    /// Replace the stored state of `category` with `facts` and journal every
    /// difference. The very first scan of a category only establishes the
    /// baseline and produces no change events.
    pub fn apply_scan(&mut self, category: Category, facts: &[Fact], now: Timestamp) -> Result<Vec<ChangeEvent>> {
        // Take the write lock up front: a transaction that reads first and writes
        // later fails at once (SQLITE_BUSY) if the window wrote in between,
        // without waiting for the busy timeout.
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cat = category.as_str();

        let has_baseline: bool =
            tx.query_row("SELECT 1 FROM baseline WHERE category = ?1", [cat], |_| Ok(())).optional()?.is_some();

        let mut old: HashMap<String, (String, String)> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT key, label, value FROM state WHERE category = ?1")?;
            let rows = stmt
                .query_map([cat], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
            for row in rows {
                let (k, l, v) = row?;
                old.insert(k, (l, v));
            }
        }

        let mut diffs: Vec<Diff> = Vec::new();
        for f in facts {
            debug_assert_eq!(f.category, category);
            match old.remove(&f.key) {
                None => diffs.push(Diff {
                    key: f.key.clone(),
                    label: f.label.clone(),
                    kind: ChangeKind::Added,
                    old_value: None,
                    new_value: Some(f.value.clone()),
                }),
                Some((_, old_value)) if old_value != f.value => diffs.push(Diff {
                    key: f.key.clone(),
                    label: f.label.clone(),
                    kind: ChangeKind::Modified,
                    old_value: Some(old_value),
                    new_value: Some(f.value.clone()),
                }),
                Some(_) => {}
            }
        }
        let mut kept: Vec<(String, String, String)> = Vec::new();
        let newest_kb = facts.iter().filter_map(|f| kb_number(&f.key)).max();
        for (key, (label, value)) in old {
            if category.keeps_missing() {
                kept.push((key, label, value));
                continue;
            }
            // Windows deletes updates that a newer one replaced when it
            // cleans up its component store; that changes nothing.
            let superseded = category == Category::WindowsUpdate
                && matches!((kb_number(&key), newest_kb), (Some(kb), Some(newest)) if kb < newest);
            let new_value = superseded.then(|| SUPERSEDED.to_string());
            diffs.push(Diff { key, label, kind: ChangeKind::Removed, old_value: Some(value), new_value });
        }
        diffs.sort_by(|a, b| a.key.cmp(&b.key));

        tx.execute("DELETE FROM state WHERE category = ?1", [cat])?;
        {
            let mut ins =
                tx.prepare("INSERT OR REPLACE INTO state (category, key, label, value) VALUES (?1, ?2, ?3, ?4)")?;
            for f in facts {
                ins.execute(params![cat, f.key, f.label, f.value])?;
            }
            for (key, label, value) in &kept {
                ins.execute(params![cat, key, label, value])?;
            }
        }

        let mut events = Vec::new();
        if has_baseline {
            let mut ins = tx.prepare(
                "INSERT INTO changes (detected_at, category, key, label, kind, old_value, new_value)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for Diff { key, label, kind, old_value, new_value } in diffs {
                ins.execute(params![now, cat, key, label, kind.as_str(), old_value, new_value])?;
                events.push(ChangeEvent {
                    id: tx.last_insert_rowid(),
                    detected_at: now,
                    category,
                    key,
                    label,
                    kind,
                    old_value,
                    new_value,
                });
            }
        } else {
            tx.execute("INSERT INTO baseline (category, taken_at) VALUES (?1, ?2)", params![cat, now])?;
        }
        tx.commit()?;
        Ok(events)
    }

    /// Journal a change that was not found by comparing scans (e.g. a config
    /// file change detected by the Loadout Vault).
    #[allow(clippy::too_many_arguments)]
    pub fn record_change(
        &self,
        category: Category,
        key: &str,
        label: &str,
        kind: ChangeKind,
        old_value: Option<&str>,
        new_value: Option<&str>,
        now: Timestamp,
    ) -> Result<ChangeEvent> {
        self.conn.execute(
            "INSERT INTO changes (detected_at, category, key, label, kind, old_value, new_value)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![now, category.as_str(), key, label, kind.as_str(), old_value, new_value],
        )?;
        Ok(ChangeEvent {
            id: self.conn.last_insert_rowid(),
            detected_at: now,
            category,
            key: key.to_string(),
            label: label.to_string(),
            kind,
            old_value: old_value.map(str::to_string),
            new_value: new_value.map(str::to_string),
        })
    }

    pub fn current_state(&self) -> Result<Vec<Fact>> {
        let mut stmt = self.conn.prepare("SELECT category, key, label, value FROM state ORDER BY category, label")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (c, key, label, value) = row?;
            if let Some(category) = Category::parse(&c) {
                out.push(Fact { category, key, label, value });
            }
        }
        Ok(out)
    }

    /// Changes detected in the half-open interval `(after, until]`, oldest first.
    pub fn changes_between(&self, after: Timestamp, until: Timestamp) -> Result<Vec<ChangeEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, detected_at, category, key, label, kind, old_value, new_value
             FROM changes WHERE detected_at > ?1 AND detected_at <= ?2
             ORDER BY detected_at, id",
        )?;
        let rows = stmt.query_map(params![after, until], change_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().flatten().collect())
    }

    // ---- sessions ---------------------------------------------------------------

    pub fn start_session(&self, game_id: &str, game_name: &str, started_at: Timestamp) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sessions (game_id, game_name, started_at) VALUES (?1, ?2, ?3)",
            params![game_id, game_name, started_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_session(
        &self,
        id: i64,
        ended_at: Timestamp,
        metrics: Option<&SessionMetrics>,
        capture_note: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET ended_at = ?2, frames = ?3, avg_fps = ?4, p1_low_fps = ?5,
                 p01_low_fps = ?6, median_ft_ms = ?7, stutters_min = ?8, capture_note = ?9,
                 active_secs = ?10
             WHERE id = ?1",
            params![
                id,
                ended_at,
                metrics.map(|m| m.frames as i64),
                metrics.map(|m| m.avg_fps),
                metrics.map(|m| m.p1_low_fps),
                metrics.map(|m| m.p01_low_fps),
                metrics.map(|m| m.median_frametime_ms),
                metrics.map(|m| m.stutters_per_min),
                capture_note,
                metrics.map(|m| m.active_secs),
            ],
        )?;
        Ok(())
    }

    /// `(id, started_at)` of sessions that were never finished.
    pub fn dangling_sessions(&self) -> Result<Vec<(i64, Timestamp)>> {
        let mut stmt = self.conn.prepare("SELECT id, started_at FROM sessions WHERE ended_at IS NULL ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Sessions that were never finished (e.g. the watcher was killed).
    /// They are closed with `ended_at = started_at` so they never count as data.
    pub fn close_dangling_sessions(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE sessions SET ended_at = started_at,
                 capture_note = 'note:interrupted'
             WHERE ended_at IS NULL",
            [],
        )?)
    }

    /// All sessions, optionally limited to one game, oldest first.
    pub fn sessions(&self, game_id: Option<&str>) -> Result<Vec<Session>> {
        let sql = "SELECT id, game_id, game_name, started_at, ended_at, frames, avg_fps,
                          p1_low_fps, p01_low_fps, median_ft_ms, stutters_min, capture_note,
                          excluded, load_samples, active_secs, rebaseline
                   FROM sessions WHERE (?1 IS NULL OR game_id = ?1)
                   ORDER BY started_at, id";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![game_id], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One session by id.
    pub fn session(&self, id: i64) -> Result<Option<Session>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, game_id, game_name, started_at, ended_at, frames, avg_fps,
                        p1_low_fps, p01_low_fps, median_ft_ms, stutters_min, capture_note,
                        excluded, load_samples, active_secs, rebaseline
                 FROM sessions WHERE id = ?1",
                [id],
                session_from_row,
            )
            .optional()?)
    }

    /// Mark a session as (not) representative. Returns `false` if it does not exist.
    pub fn set_excluded(&self, id: i64, excluded: bool) -> Result<bool> {
        Ok(self.conn.execute("UPDATE sessions SET excluded = ?2 WHERE id = ?1", params![id, excluded])? > 0)
    }

    /// Accept a session as the new normal (or undo that). Returns `false` if it does not exist.
    pub fn set_rebaseline(&self, id: i64, rebaseline: bool) -> Result<bool> {
        Ok(self.conn.execute("UPDATE sessions SET rebaseline = ?2 WHERE id = ?1", params![id, rebaseline])? > 0)
    }

    /// Remember that the user undid a suspected change after a slow session.
    pub fn add_countertest(
        &self,
        session_id: i64,
        category: Category,
        key: &str,
        label: &str,
        now: Timestamp,
    ) -> Result<i64> {
        self.conn.execute(
            "DELETE FROM countertests WHERE session_id = ?1 AND category = ?2 AND key = ?3",
            params![session_id, category.as_str(), key],
        )?;
        self.conn.execute(
            "INSERT INTO countertests (session_id, category, key, label, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, category.as_str(), key, label, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn remove_countertest(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM countertests WHERE id = ?1", [id])? > 0)
    }

    /// Counter-tests of one session, oldest first.
    pub fn countertests(&self, session_id: i64) -> Result<Vec<CounterTest>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, category, key, label, created_at FROM countertests WHERE session_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, session_id, category, key, label, created_at) = row?;
            if let Some(category) = Category::parse(&category) {
                out.push(CounterTest { id, session_id, category, key, label, created_at });
            }
        }
        Ok(out)
    }

    /// Store the background load measured during a session.
    pub fn save_session_load(&self, id: i64, samples: u32, processes: &[ProcessLoad]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE sessions SET load_samples = ?2 WHERE id = ?1", params![id, samples])?;
        tx.execute("DELETE FROM session_processes WHERE session_id = ?1", [id])?;
        {
            let mut ins = tx.prepare(
                "INSERT OR REPLACE INTO session_processes (session_id, name, avg_cpu, peak_cpu) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for p in processes {
                ins.execute(params![id, p.name, p.avg_cpu, p.peak_cpu])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Background load of a session, highest first.
    pub fn session_load(&self, id: i64) -> Result<Vec<ProcessLoad>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, avg_cpu, peak_cpu FROM session_processes WHERE session_id = ?1 ORDER BY avg_cpu DESC, name",
        )?;
        let rows =
            stmt.query_map([id], |r| Ok(ProcessLoad { name: r.get(0)?, avg_cpu: r.get(1)?, peak_cpu: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Distinct `(game_id, game_name)` pairs that have at least one session.
    pub fn games_with_sessions(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT game_id, MAX(game_name) FROM sessions GROUP BY game_id ORDER BY 2")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn change_from_row(r: &Row<'_>) -> rusqlite::Result<Option<ChangeEvent>> {
    let category = Category::parse(&r.get::<_, String>(2)?);
    let kind = ChangeKind::parse(&r.get::<_, String>(5)?);
    // Rows written by a newer version with unknown categories are skipped.
    let (Some(category), Some(kind)) = (category, kind) else {
        return Ok(None);
    };
    Ok(Some(ChangeEvent {
        id: r.get(0)?,
        detected_at: r.get(1)?,
        category,
        key: r.get(3)?,
        label: r.get(4)?,
        kind,
        old_value: r.get(6)?,
        new_value: r.get(7)?,
    }))
}

fn session_from_row(r: &Row<'_>) -> rusqlite::Result<Session> {
    let frames: Option<i64> = r.get(5)?;
    let metrics = match frames {
        Some(frames) => Some(SessionMetrics {
            frames: frames as u64,
            avg_fps: r.get(6)?,
            p1_low_fps: r.get(7)?,
            p01_low_fps: r.get(8)?,
            median_frametime_ms: r.get(9)?,
            stutters_per_min: r.get(10)?,
            active_secs: r.get::<_, Option<f64>>(14)?.unwrap_or(0.0),
        }),
        None => None,
    };
    Ok(Session {
        id: r.get(0)?,
        game_id: r.get(1)?,
        game_name: r.get(2)?,
        started_at: r.get(3)?,
        ended_at: r.get(4)?,
        metrics,
        capture_note: r.get(11)?,
        excluded: r.get(12)?,
        load_samples: r.get::<_, Option<i64>>(13)?.map(|n| n.max(0) as u32),
        rebaseline: r.get(15)?,
    })
}

/// Earlier versions stored German words as values; they are language-neutral
/// codes now. Rewriting the stored state keeps the next scan from reporting
/// "an → on" as a change. Old journal entries are rendered as they are.
fn migrate_value_codes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "UPDATE state SET value = 'on' WHERE category = 'system_setting' AND value = 'an';
         UPDATE state SET value = 'off' WHERE category = 'system_setting' AND value = 'aus';
         UPDATE state SET value = 'default' WHERE category = 'system_setting' AND value = 'Standard';
         UPDATE state SET value = 'unknown:' || substr(value, 12, length(value) - 12)
             WHERE category = 'system_setting' AND value LIKE 'unbekannt (%)';
         UPDATE state SET value = 'installed' WHERE category = 'windows_update' AND value = 'installiert';
         UPDATE state SET value = 'files ' || substr(value, 12)
             WHERE category = 'game_build' AND value LIKE 'Dateistand %';",
    )?;
    Ok(())
}

fn add_column_if_missing(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|c| c == column);
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(key: &str, value: &str) -> Fact {
        Fact::new(Category::GpuDriver, key, format!("GPU {key}"), value)
    }

    #[test]
    fn first_scan_is_baseline_without_events() {
        let mut s = Store::open_in_memory().unwrap();
        let ev = s.apply_scan(Category::GpuDriver, &[fact("a", "1")], 100).unwrap();
        assert!(ev.is_empty());
        assert_eq!(s.current_state().unwrap().len(), 1);
    }

    #[test]
    fn detects_added_removed_modified() {
        let mut s = Store::open_in_memory().unwrap();
        s.apply_scan(Category::GpuDriver, &[fact("a", "1"), fact("b", "1")], 100).unwrap();
        let ev = s.apply_scan(Category::GpuDriver, &[fact("a", "2"), fact("c", "1")], 200).unwrap();
        let kinds: Vec<_> = ev.iter().map(|e| (e.key.as_str(), e.kind)).collect();
        assert_eq!(kinds, vec![("a", ChangeKind::Modified), ("b", ChangeKind::Removed), ("c", ChangeKind::Added)]);
        assert_eq!(ev[0].old_value.as_deref(), Some("1"));
        assert_eq!(ev[0].new_value.as_deref(), Some("2"));
        assert_eq!(s.changes_between(100, 200).unwrap().len(), 3);
        assert!(s.changes_between(200, 300).unwrap().is_empty());
    }

    #[test]
    fn unchanged_scan_emits_nothing() {
        let mut s = Store::open_in_memory().unwrap();
        s.apply_scan(Category::GpuDriver, &[fact("a", "1")], 100).unwrap();
        assert!(s.apply_scan(Category::GpuDriver, &[fact("a", "1")], 200).unwrap().is_empty());
    }

    #[test]
    fn empty_baseline_still_reports_later_additions() {
        let mut s = Store::open_in_memory().unwrap();
        s.apply_scan(Category::Autostart, &[], 100).unwrap();
        let f = Fact::new(Category::Autostart, "x", "x", "x.exe");
        assert_eq!(s.apply_scan(Category::Autostart, &[f], 200).unwrap().len(), 1);
    }

    #[test]
    fn categories_are_isolated() {
        let mut s = Store::open_in_memory().unwrap();
        s.apply_scan(Category::GpuDriver, &[fact("a", "1")], 100).unwrap();
        s.apply_scan(Category::Autostart, &[], 100).unwrap();
        // Scanning another category must not remove GPU facts.
        s.apply_scan(Category::Autostart, &[], 200).unwrap();
        assert_eq!(s.current_state().unwrap().len(), 1);
    }

    #[test]
    fn session_roundtrip() {
        let s = Store::open_in_memory().unwrap();
        let id = s.start_session("steam:1", "Game", 1000).unwrap();
        let m = SessionMetrics {
            frames: 5000,
            avg_fps: 120.0,
            p1_low_fps: 80.0,
            p01_low_fps: 60.0,
            median_frametime_ms: 8.2,
            stutters_per_min: 1.5,
            active_secs: 480.0,
        };
        s.finish_session(id, 2000, Some(&m), None).unwrap();
        let all = s.sessions(Some("steam:1")).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].metrics, Some(m));
        assert_eq!(all[0].duration_secs(), Some(1000));
        assert!(s.sessions(Some("steam:2")).unwrap().is_empty());
    }

    #[test]
    fn exclusion_and_background_load() {
        let s = Store::open_in_memory().unwrap();
        let id = s.start_session("steam:1", "Game", 1000).unwrap();
        s.finish_session(id, 2000, None, None).unwrap();
        let got = s.session(id).unwrap().unwrap();
        assert!(!got.excluded);
        assert_eq!(got.load_samples, None);

        assert!(s.set_excluded(id, true).unwrap());
        assert!(s.session(id).unwrap().unwrap().excluded);
        assert!(!s.set_excluded(999, true).unwrap());
        assert!(s.session(999).unwrap().is_none());

        let load = vec![
            ProcessLoad { name: "a.exe".into(), avg_cpu: 2.0, peak_cpu: 4.0 },
            ProcessLoad { name: "b.exe".into(), avg_cpu: 7.5, peak_cpu: 9.0 },
        ];
        s.save_session_load(id, 40, &load).unwrap();
        assert_eq!(s.session(id).unwrap().unwrap().load_samples, Some(40));
        let back = s.session_load(id).unwrap();
        assert_eq!(back[0].name, "b.exe");
        // Saving again replaces the previous list.
        s.save_session_load(id, 41, &load[..1]).unwrap();
        assert_eq!(s.session_load(id).unwrap().len(), 1);
    }

    #[test]
    fn schema_version_and_old_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v1.db");
        {
            // A database of the first releases: unversioned, metrics without play time.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(
                "INSERT INTO sessions (game_id, game_name, started_at, ended_at, frames, avg_fps, p1_low_fps,
                     p01_low_fps, median_ft_ms, stutters_min) VALUES ('steam:1', 'Old', 5, 9, 9000, 23.0, 9.0, 5.0, 40.0, 500.0);
                 INSERT INTO sessions (game_id, game_name, started_at, ended_at) VALUES ('steam:1', 'Old', 10, 19);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let all = s.sessions(None).unwrap();
        assert!(all[0].excluded, "figures of the old method must not be compared");
        assert!(!all[1].excluded);
        // Re-including is the user's choice and survives the next start.
        s.set_excluded(all[0].id, false).unwrap();
        drop(s);
        let s = Store::open(&path).unwrap();
        assert!(!s.sessions(None).unwrap()[0].excluded);
        let v: i64 = s.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);

        // A database of a newer version is refused instead of damaged.
        s.conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
        drop(s);
        assert!(Store::open(&path).is_err());
    }

    #[test]
    fn rebaseline_and_countertests() {
        let s = Store::open_in_memory().unwrap();
        let id = s.start_session("steam:1", "Game", 1000).unwrap();
        assert!(!s.session(id).unwrap().unwrap().rebaseline);
        assert!(s.set_rebaseline(id, true).unwrap());
        assert!(s.session(id).unwrap().unwrap().rebaseline);
        assert!(!s.set_rebaseline(99, true).unwrap());

        let a = s.add_countertest(id, Category::GpuDriver, "gpu", "RX", 2000).unwrap();
        // Marking the same change again replaces the earlier entry.
        let b = s.add_countertest(id, Category::GpuDriver, "gpu", "RX", 2500).unwrap();
        s.add_countertest(id, Category::Autostart, "HKCU:Tool", "Tool", 2600).unwrap();
        let list = s.countertests(id).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].created_at, 2500);
        assert!(!s.remove_countertest(a).unwrap());
        assert!(s.remove_countertest(b).unwrap());
        assert_eq!(s.countertests(id).unwrap().len(), 1);
    }

    #[test]
    fn german_value_words_become_codes() {
        let mut s = Store::open_in_memory().unwrap();
        let facts = [
            Fact::new(Category::SystemSetting, "game_mode", "Spielmodus", "an"),
            Fact::new(Category::SystemSetting, "hags", "HAGS", "unbekannt (3)"),
            Fact::new(Category::SystemSetting, "vbs", "VBS", "Standard"),
        ];
        s.apply_scan(Category::SystemSetting, &facts, 1).unwrap();
        s.apply_scan(
            Category::GameBuild,
            &[Fact::new(Category::GameBuild, "riot:x", "X", "Dateistand 2026-01-02 03:04")],
            1,
        )
        .unwrap();
        migrate_value_codes(&s.conn).unwrap();
        migrate_value_codes(&s.conn).unwrap(); // idempotent
        let mut values: Vec<_> = s.current_state().unwrap().into_iter().map(|f| f.value).collect();
        values.sort();
        assert_eq!(values, vec!["default", "files 2026-01-02 03:04", "on", "unknown:3"]);
        // The next scan with the new codes reports nothing.
        let now = [
            Fact::new(Category::SystemSetting, "game_mode", "Spielmodus", "on"),
            Fact::new(Category::SystemSetting, "hags", "HAGS", "unknown:3"),
            Fact::new(Category::SystemSetting, "vbs", "VBS", "default"),
        ];
        assert!(s.apply_scan(Category::SystemSetting, &now, 2).unwrap().is_empty());
    }

    #[test]
    fn old_databases_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            // Schema of the first release, without the new columns.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, game_id TEXT NOT NULL,
                    game_name TEXT NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER, frames INTEGER,
                    avg_fps REAL, p1_low_fps REAL, p01_low_fps REAL, median_ft_ms REAL, stutters_min REAL,
                    capture_note TEXT);
                 INSERT INTO sessions (game_id, game_name, started_at, ended_at) VALUES ('steam:1', 'Old', 5, 9);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let all = s.sessions(None).unwrap();
        assert_eq!(all.len(), 1);
        assert!(!all[0].excluded);
        // Opening twice must not try to add the columns again.
        drop(s);
        assert!(Store::open(&path).is_ok());
    }

    #[test]
    fn concurrent_writers_wait_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy.db");
        drop(Store::open(&path).unwrap());

        // Another connection (the background service) holds the write lock.
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE; INSERT INTO baseline (category, taken_at) VALUES ('x', 1);").unwrap();
        // An up-to-date database opens without a write lock ...
        let started = std::time::Instant::now();
        let s = Store::open(&path).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "opening must not wait for writers");
        // ... and a write waits for the other one to finish.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            other.execute_batch("COMMIT").unwrap();
        });
        let id = s.start_session("steam:1", "Game", 1).unwrap();
        releaser.join().unwrap();
        assert!(s.session(id).unwrap().is_some());

        // A scan reads before it writes; it must wait as well, even when the
        // other connection commits after the scan started.
        let mut s = s;
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE; INSERT INTO baseline (category, taken_at) VALUES ('y', 1);").unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            other.execute_batch("COMMIT").unwrap();
        });
        s.apply_scan(Category::GpuDriver, &[fact("gpu", "1")], 2).unwrap();
        releaser.join().unwrap();
    }

    #[test]
    fn version_two_databases_get_the_value_codes_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(
                "INSERT INTO state (category, key, label, value) VALUES ('system_setting', 'gm', 'Spielmodus', 'an');
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.current_state().unwrap()[0].value, "on");
        let v: i64 = s.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn replaced_windows_updates_are_marked() {
        let mut s = Store::open_in_memory().unwrap();
        let kbs = |list: &[&str]| -> Vec<Fact> {
            list.iter().map(|kb| Fact::new(Category::WindowsUpdate, *kb, *kb, "installed")).collect()
        };
        s.apply_scan(Category::WindowsUpdate, &kbs(&["KB5060000", "KB5066835", "KB5070000"]), 1).unwrap();
        // Component cleanup removes an old update: replaced, not a suspect.
        let ev = s.apply_scan(Category::WindowsUpdate, &kbs(&["KB5066835", "KB5070000"]), 2).unwrap();
        assert_eq!(ev[0].kind, ChangeKind::Removed);
        assert_eq!(ev[0].new_value.as_deref(), Some(SUPERSEDED));
        // The newest update uninstalled: a real removal.
        let ev = s.apply_scan(Category::WindowsUpdate, &kbs(&["KB5066835"]), 3).unwrap();
        assert_eq!(ev[0].new_value, None);
    }

    #[test]
    fn switched_off_monitors_are_not_removed() {
        let mut s = Store::open_in_memory().unwrap();
        let both = [
            Fact::new(Category::Display, "monitor:a#1", "A (DISPLAY1)", "2560x1440 @ 480 Hz"),
            Fact::new(Category::Display, "monitor:b#2", "B (DISPLAY2)", "1920x1080 @ 60 Hz"),
        ];
        s.apply_scan(Category::Display, &both, 1).unwrap();
        assert!(s.apply_scan(Category::Display, &both[..1], 2).unwrap().is_empty());
        assert_eq!(s.current_state().unwrap().len(), 2, "the switched-off monitor is remembered");
        // Back on with another mode: reported as a change.
        let back = [both[0].clone(), Fact::new(Category::Display, "monitor:b#2", "B (DISPLAY2)", "1920x1080 @ 50 Hz")];
        let ev = s.apply_scan(Category::Display, &back, 3).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, ChangeKind::Modified);
    }

    #[test]
    fn display_keys_of_version_three_are_dropped_silently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        {
            let mut s = Store::open(&path).unwrap();
            s.apply_scan(Category::Display, &[Fact::new(Category::Display, r"\.\DISPLAY1", "DISPLAY1", "x")], 1)
                .unwrap();
            s.conn.pragma_update(None, "user_version", 3).unwrap();
        }
        let mut s = Store::open(&path).unwrap();
        assert!(s.current_state().unwrap().is_empty());
        let new = [Fact::new(Category::Display, "monitor:a#1", "A (DISPLAY1)", "x")];
        assert!(s.apply_scan(Category::Display, &new, 2).unwrap().is_empty(), "new keys form a new baseline");
    }

    #[test]
    fn dangling_sessions_are_closed() {
        let s = Store::open_in_memory().unwrap();
        s.start_session("steam:1", "Game", 1000).unwrap();
        assert_eq!(s.close_dangling_sessions().unwrap(), 1);
        let all = s.sessions(None).unwrap();
        assert_eq!(all[0].duration_secs(), Some(0));
        assert!(all[0].metrics.is_none());
    }
}

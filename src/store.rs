//! Speicherung der Arbeitszeiten in einer lokalen SQLite-Datenbank plus tägliche Backups,
//! dazu Export (und Import) als Markdown.
//!
//! Tabellen (Datum immer als `JJJJ-MM-TT`, Uhrzeiten als Sekunden seit Mitternacht):
//! - `periods`   – automatisch erfasste Zeiten (Mac entsperrt),
//! - `breaks`    – manuell eingetragene Pausen (`to_s` NULL = offene Mittagspause früherer
//!   Versionen; wird beim Laden ignoriert),
//! - `day_marks` – manuell festgelegter Arbeitsbeginn und Feierabend,
//! - `work_blocks` – Arbeit ohne Mac (Telefonat, Meeting …) mit Notiz,
//! - `absences`  – Abwesenheiten (Urlaub, krank …),
//! - `auto_counting` – freie Tage: Was gilt für die automatische Erfassung (siehe `Day::free_day`;
//!   `counts`: 0 nicht gezählt, 1 gezählt, 2 nicht erfasst)?
//! - `settings`  – Einstellungen (Schlüssel → ganze Zahl, Zeiten in Sekunden),
//! - `work_rules` – Arbeitszeitregeln mit Gültigkeitsdatum (`valid_from` leer: seit jeher;
//!   `free_days_count`: Arbeit an freien Tagen zählt als Mehrarbeit).
//!   Die Regeln, die heute gelten, stehen zusätzlich wie früher in `settings` – für ältere
//!   Versionen, die `work_rules` nicht kennen.
//!
//! Die Markdown-Datei früherer Versionen (`tagwerk.md`) wird beim ersten Öffnen der
//! Datenbank einmalig übernommen und danach in `tagwerk.md.importiert` umbenannt.

use crate::day::{
    self, fmt_clock, fmt_clock_s, parse_clock, Absence, AbsenceKind, Activity, Break, Day, FreeDay, Span, DAY_END,
};
use crate::crypt;
use crate::rules::{self, Settings};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};
use rusqlite::{params, Connection, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Wie viele tägliche Backups aufbewahrt werden.
pub const MAX_BACKUPS: usize = 15;
/// Standard-Zeitraum des Exports: die letzten vier Wochen (28 Tage inklusive heute).
pub const EXPORT_DAYS: i64 = 28;

const DB_FILE: &str = "tagwerk.db";
const LEGACY_FILE: &str = "tagwerk.md";
const LEGACY_IMPORTED: &str = "tagwerk.md.importiert";
const SCHEMA_VERSION: i32 = 3;
const SCHEMA: &str = "
    CREATE TABLE periods (
        date TEXT NOT NULL,
        idx INTEGER NOT NULL,
        from_s INTEGER NOT NULL,
        to_s INTEGER NOT NULL,
        PRIMARY KEY (date, idx)
    ) WITHOUT ROWID;
    CREATE TABLE breaks (
        date TEXT NOT NULL,
        idx INTEGER NOT NULL,
        from_s INTEGER NOT NULL,
        to_s INTEGER,
        PRIMARY KEY (date, idx)
    ) WITHOUT ROWID;
    CREATE TABLE day_marks (
        date TEXT PRIMARY KEY,
        start_s INTEGER,
        end_s INTEGER
    ) WITHOUT ROWID;
";
/// Ab Schema 2.
const SCHEMA_SETTINGS: &str = "
    CREATE TABLE IF NOT EXISTS settings (
        key TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    ) WITHOUT ROWID;
";
/// Ab Schema 3.
const SCHEMA_WORK: &str = "
    CREATE TABLE IF NOT EXISTS work_blocks (
        date TEXT NOT NULL,
        idx INTEGER NOT NULL,
        from_s INTEGER NOT NULL,
        to_s INTEGER NOT NULL,
        note TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (date, idx)
    ) WITHOUT ROWID;
";
/// Abwesenheiten je Tag. Die Tabelle kommt ohne neue Schema-Version dazu: Ältere Versionen
/// öffnen die Datenbank weiter und lassen die Tabelle unberührt – sie kennen die
/// Abwesenheiten nur nicht und rechnen das Soll ohne sie.
const SCHEMA_ABSENCES: &str = "
    CREATE TABLE IF NOT EXISTS absences (
        date TEXT PRIMARY KEY,
        kind INTEGER NOT NULL,
        half INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
";
/// Freie Tage, an denen die automatische Erfassung (nicht) zählt – wie `absences` ohne neue
/// Schema-Version: Ältere Versionen lassen die Tabelle unberührt und zählen alles.
const SCHEMA_FREE_DAYS: &str = "
    CREATE TABLE IF NOT EXISTS auto_counting (
        date TEXT PRIMARY KEY,
        counts INTEGER NOT NULL
    ) WITHOUT ROWID;
";
/// Arbeitszeitregeln je Stand – wie `absences` ohne neue Schema-Version: Ältere Versionen
/// lesen weiter die Werte in `settings` (die Regeln, die beim Speichern galten) und rechnen
/// damit alle Tage.
const SCHEMA_WORK_RULES: &str = "
    CREATE TABLE IF NOT EXISTS work_rules (
        valid_from TEXT PRIMARY KEY,
        min_pause_s INTEGER NOT NULL,
        weekly_target_s INTEGER NOT NULL,
        frame_from_s INTEGER NOT NULL,
        frame_to_s INTEGER NOT NULL,
        workdays INTEGER NOT NULL,
        free_days_count INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
";
/// Spalte, die nach der ersten Fassung von `work_rules` dazukam: Zählt Arbeit an freien Tagen
/// als Mehrarbeit? Ältere Versionen lassen sie beim Speichern weg – dann gilt der Standard.
const WORK_RULES_FREE_DAYS: &str = "free_days_count";
const KEY_MIN_PAUSE: &str = "min_pause_s";
const KEY_MIN_WORK: &str = "min_work_s";
const KEY_WEEKLY: &str = "weekly_target_s";
const KEY_FRAME_FROM: &str = "frame_from_s";
const KEY_FRAME_TO: &str = "frame_to_s";
const KEY_ICON_SET: &str = "icon_set";
const KEY_SHOW_TIME: &str = "menubar_time";
const KEY_HOTKEYS: &str = "global_hotkeys";
const KEY_WORKDAYS: &str = "workdays";
const KEY_IDLE: &str = "idle_s";
const KEY_AUTO_WORKDAYS_ONLY: &str = "auto_workdays_only";
const KEY_ASK_AFTER_LOCK: &str = "ask_after_lock";
const KEY_NOTIFY_LIMIT: &str = "notify_limit";
const KEY_NOTIFY_BREAK: &str = "notify_break";
/// Beginn des Zeitkontos als Tage seit dem 01.01.0001 (0 = alle erfassten Tage).
const KEY_ACCOUNT_FROM: &str = "account_from_day";
const KEY_ACCOUNT_CARRY: &str = "account_carry_s";

const HEAD_CORRECTIONS: &str = "## Korrekturen";
const HEAD_PERIODS: &str = "## Erfasste Perioden";
const HEAD_WARNINGS: &str = "## Hinweise";
const KIND_START: &str = "Arbeitsbeginn";
const KIND_BREAK: &str = "Pause";
const KIND_END: &str = "Feierabend";
const KIND_WORK: &str = "Arbeit ohne Mac";
const KIND_ABSENCE: &str = "Abwesenheit";
const KIND_COUNTING: &str = "Erfassung";

/// `$HOME/Library/Application Support/Tagwerk` (zum Testen per `TAGWERK_DIR` änderbar).
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TAGWERK_DIR") {
        return PathBuf::from(dir);
    }
    default_data_dir()
}

/// `$HOME/Library/Application Support/Tagwerk` (ohne `TAGWERK_DIR`).
pub fn default_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Library")
        .join("Application Support")
        .join("Tagwerk")
}

pub fn db_file() -> PathBuf {
    data_dir().join(DB_FILE)
}

/// Ist die Datenbank verschlüsselt (siehe [`crypt`])?
pub fn db_encrypted() -> bool {
    crypt::is_encrypted(&db_file()).unwrap_or(false)
}

/// Kleine Statusdatei mit dem Zustand der Erfassung: Damit setzt die Menüleisten-App nach
/// einem Neustart eine offene Pause fort, und eigenständig gestartete Fenster
/// (`--records`, Screenshots) wissen, ob gerade erfasst wird.
pub fn status_file() -> PathBuf {
    data_dir().join(".status")
}

fn date_key(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// Verbindung zur Datenbank. Menüleisten-App und die Fenster „Aufzeichnungen“ und
/// „Einstellungen“ haben je eine eigene; Änderungen über andere Verbindungen (auch aus
/// anderen Prozessen wie `--import`) erkennt man mit [`Db::changed_externally`].
pub struct Db {
    conn: Connection,
    dir: PathBuf,
    data_version: i64,
    pub migration_notice: Option<String>,
}

impl Db {
    /// Öffnet (oder erstellt) `tagwerk.db` im Datenordner und übernimmt beim ersten Mal
    /// ein vorhandenes `tagwerk.md`.
    pub fn open() -> Result<Db> {
        Self::open_in(&data_dir())
    }

    /// Wie [`Db::open`] im Ordner `dir`; ist die Datenbank verschlüsselt, kommt der Schlüssel
    /// aus dem Schlüsselbund (Fehler: [`crypt::KeyError`]).
    pub(crate) fn open_in(dir: &Path) -> Result<Db> {
        let key = if crypt::is_encrypted(&dir.join(DB_FILE))? { Some(crypt::stored_key(dir)?) } else { None };
        Self::open_with(dir, key.as_ref())
    }

    /// Öffnet die Datenbank im Ordner `dir` mit dem Schlüssel `key` (`None`: unverschlüsselt).
    fn open_with(dir: &Path, key: Option<&crypt::Key>) -> Result<Db> {
        fs::create_dir_all(dir)?;
        let mut conn = Connection::open(dir.join(DB_FILE))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        crypt::unlock(&conn, key)?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let migration_notice = init_schema(&mut conn, dir)?;
        let mut db = Db { conn, dir: dir.to_path_buf(), data_version: 0, migration_notice };
        if let Some(message) = &db.migration_notice {
            eprintln!("Tagwerk: {message}");
        }
        db.data_version = db.read_data_version()?;
        Ok(db)
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.dir.join("backups")
    }

    fn read_data_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// `true`, wenn ein anderer Prozess seit der letzten Abfrage etwas gespeichert hat.
    pub fn changed_externally(&mut self) -> bool {
        match self.read_data_version() {
            Ok(v) if v != self.data_version => {
                self.data_version = v;
                true
            }
            _ => false,
        }
    }

    /// Die nächste Abfrage von [`Db::changed_externally`] meldet wieder eine Änderung – wenn
    /// das Einlesen danach gescheitert ist und wiederholt werden soll.
    pub fn recheck_external_change(&mut self) {
        self.data_version = -1;
    }

    /// Alle Tage, nach Datum sortiert – ohne Frei-Markierungen, die nach den Regeln nicht
    /// mehr gelten (siehe [`drop_stale_free_days`]).
    pub fn load(&self) -> Result<Vec<Day>> {
        let mut days = load_between(&self.conn, "", "~")?;
        drop_stale_free_days(&mut days, &self.load_settings()?);
        Ok(days)
    }

    /// Alle Tage von `from` bis einschließlich `to` (wie [`Db::load`]).
    #[cfg(test)]
    pub fn load_range(&self, from: NaiveDate, to: NaiveDate) -> Result<Vec<Day>> {
        let mut days = load_between(&self.conn, &date_key(from), &date_key(to))?;
        drop_stale_free_days(&mut days, &self.load_settings()?);
        Ok(days)
    }

    /// Übernimmt die Tage eines Imports (sie ersetzen die vorhandenen Einträge dieser Tage) –
    /// vorher sichert Tagwerk die Datenbank eigens dafür, damit sich der Import zurücknehmen
    /// lässt. Gibt den Pfad der Sicherung zurück (`None`: Es gab noch nichts zu sichern).
    pub fn import_days(&mut self, days: &[Day], now: NaiveDateTime) -> Result<Option<PathBuf>> {
        // Auch mehrere Importe in derselben Sekunde brauchen eigene Sicherungen.
        // Der Zähler läuft bei der Rotation der ältesten Sicherungen weiter.
        let prefix = format!("tagwerk-{}-vor-import-{}", date_key(now.date()), now.format("%H%M%S"));
        let dir = self.backup_dir();
        fs::create_dir_all(&dir)?;
        let mut next = 0;
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name();
            let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(&prefix)).and_then(|s| s.strip_suffix(".db")) else {
                continue;
            };
            let index = suffix.strip_prefix('_').and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            next = next.max(index.checked_add(1).ok_or("Zu viele Importsicherungen")?);
        }
        let name = if next == 0 { format!("{prefix}.db") } else { format!("{prefix}_{next:06}.db") };
        let backup = self.backup_to(&dir.join(name))?;
        self.save_days(days, &[], now)?;
        Ok(backup)
    }

    /// Schreibt die übergebenen Tage (leere Tage werden gelöscht) und löscht `removed`.
    /// Andere Tage bleiben unberührt.
    pub fn save_days(&mut self, days: &[Day], removed: &[NaiveDate], now: NaiveDateTime) -> Result<()> {
        if days.is_empty() && removed.is_empty() {
            return Ok(());
        }
        self.daily_backup(now.date());
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for d in days {
            write_day(&tx, d)?;
        }
        for &date in removed {
            delete_day(&tx, date)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Einstellungen (fehlende Werte: Standard). Ohne Einträge in `work_rules` (Datenbank einer
    /// älteren Version) gelten die Regeln aus `settings` seit jeher.
    pub fn load_settings(&self) -> Result<Settings> {
        let mut s = Settings::default();
        let mut legacy = rules::WorkRules::DEFAULT;
        let mut stmt = self.conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (key, value) = row?;
            match key.as_str() {
                KEY_MIN_PAUSE => legacy.min_pause = value,
                KEY_MIN_WORK => s.min_work = value,
                KEY_WEEKLY => legacy.weekly_target = value,
                KEY_FRAME_FROM => legacy.frame_from = value,
                KEY_FRAME_TO => legacy.frame_to = value,
                KEY_ICON_SET => s.icon_set = rules::IconSet::from_id(value),
                KEY_SHOW_TIME => s.show_time = value != 0,
                KEY_HOTKEYS => s.hotkeys = value != 0,
                KEY_WORKDAYS => legacy.workdays = value.clamp(0, 255) as u8,
                KEY_IDLE => s.idle_secs = value,
                KEY_AUTO_WORKDAYS_ONLY => s.auto_workdays_only = value != 0,
                KEY_ASK_AFTER_LOCK => s.ask_after_lock = value != 0,
                KEY_NOTIFY_LIMIT => s.notify_limit = value != 0,
                KEY_NOTIFY_BREAK => s.notify_break = value != 0,
                KEY_ACCOUNT_FROM => {
                    s.account_from = i32::try_from(value).ok().filter(|v| *v > 0).and_then(NaiveDate::from_num_days_from_ce_opt)
                }
                KEY_ACCOUNT_CARRY => s.account_carry = value,
                _ => {}
            }
        }
        let mut stmt = self.conn.prepare(
            "SELECT valid_from, min_pause_s, weekly_target_s, frame_from_s, frame_to_s, workdays, free_days_count
             FROM work_rules ORDER BY valid_from",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                rules::WorkRules {
                    min_pause: r.get(1)?,
                    weekly_target: r.get(2)?,
                    frame_from: r.get(3)?,
                    frame_to: r.get(4)?,
                    workdays: r.get::<_, i64>(5)?.clamp(0, 255) as u8,
                    free_days_count: r.get::<_, i64>(6)? != 0,
                },
            ))
        })?;
        let mut work = Vec::new();
        for row in rows {
            let (from, rules) = row?;
            // Leer: seit jeher; ein unlesbares Datum wird übergangen.
            let from = match from.as_str() {
                "" => None,
                text => match parse_date(text) {
                    Some(d) => Some(d),
                    None => continue,
                },
            };
            work.push(rules::RulesPeriod { from, rules });
        }
        s.work = if work.is_empty() { vec![rules::RulesPeriod { from: None, rules: legacy }] } else { work };
        Ok(s.sanitized())
    }

    /// Speichert die Einstellungen; `today` bestimmt, welche Arbeitszeitregeln für ältere
    /// Versionen in `settings` stehen.
    pub fn save_settings(&mut self, s: &Settings, today: NaiveDate) -> Result<()> {
        let s = s.clone().sanitized();
        let now = *s.rules(today);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM work_rules", [])?;
        for p in &s.work {
            let r = p.rules;
            tx.execute(
                "INSERT INTO work_rules
                     (valid_from, min_pause_s, weekly_target_s, frame_from_s, frame_to_s, workdays, free_days_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    p.from.map(date_key).unwrap_or_default(),
                    r.min_pause,
                    r.weekly_target,
                    r.frame_from,
                    r.frame_to,
                    r.workdays as i64,
                    r.free_days_count as i64
                ],
            )?;
        }
        for (key, value) in [
            (KEY_MIN_PAUSE, now.min_pause),
            (KEY_MIN_WORK, s.min_work),
            (KEY_WEEKLY, now.weekly_target),
            (KEY_FRAME_FROM, now.frame_from),
            (KEY_FRAME_TO, now.frame_to),
            (KEY_ICON_SET, s.icon_set.id()),
            (KEY_SHOW_TIME, s.show_time as i64),
            (KEY_HOTKEYS, s.hotkeys as i64),
            (KEY_WORKDAYS, now.workdays as i64),
            (KEY_IDLE, s.idle_secs),
            (KEY_AUTO_WORKDAYS_ONLY, s.auto_workdays_only as i64),
            (KEY_ASK_AFTER_LOCK, s.ask_after_lock as i64),
            (KEY_NOTIFY_LIMIT, s.notify_limit as i64),
            (KEY_NOTIFY_BREAK, s.notify_break as i64),
            (KEY_ACCOUNT_FROM, s.account_from.map_or(0, |d| d.num_days_from_ce() as i64)),
            (KEY_ACCOUNT_CARRY, s.account_carry),
        ] {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Liest einen Tag, ändert ihn und schreibt ihn in derselben Transaktion zurück
    /// (für das Fenster „Aufzeichnungen“).
    pub fn edit_day(&mut self, date: NaiveDate, now: NaiveDateTime, f: impl FnOnce(&mut Day)) -> Result<()> {
        self.daily_backup(now.date());
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = date_key(date);
        let mut days = load_between(&tx, &key, &key)?;
        let d = day::day_mut(&mut days, date);
        f(d);
        write_day(&tx, d)?;
        tx.commit()?;
        Ok(())
    }

    /// Sichert die Datenbank einmal am Tag (vor der ersten Änderung) als
    /// `backups/tagwerk-JJJJ-MM-TT.db`; es bleiben die letzten [`MAX_BACKUPS`].
    /// Ein Fehler beim Sichern verhindert das Speichern nicht.
    fn daily_backup(&self, today: NaiveDate) {
        let target = self.backup_dir().join(format!("tagwerk-{}.db", date_key(today)));
        if target.exists() {
            return;
        }
        if let Err(e) = self.backup_to(&target) {
            // Ein anderer Prozess kann das Backup gerade angelegt haben.
            if !target.exists() {
                eprintln!("Tagwerk: Backup fehlgeschlagen: {e}");
            }
        }
    }

    /// Sichert die Datenbank nach `target` im Ordner der Backups (ältere werden aufgeräumt).
    /// `None`: Die Datenbank ist noch leer – nichts zu sichern.
    fn backup_to(&self, target: &Path) -> Result<Option<PathBuf>> {
        let rows: i64 = self.conn.query_row(
            "SELECT (SELECT count(*) FROM periods) + (SELECT count(*) FROM breaks)
                  + (SELECT count(*) FROM day_marks) + (SELECT count(*) FROM work_blocks)
                  + (SELECT count(*) FROM absences) + (SELECT count(*) FROM auto_counting)",
            [],
            |r| r.get(0),
        )?;
        if rows == 0 {
            return Ok(None);
        }
        let bdir = self.backup_dir();
        fs::create_dir_all(&bdir)?;
        let path = target.to_str().ok_or("Pfad des Backups ist kein gültiger Text")?;
        self.conn.execute("VACUUM INTO ?1", [path])?;
        prune_backups(&bdir)?;
        Ok(Some(target.to_path_buf()))
    }
}

/// Verwirft Frei-Markierungen ([`Day::free_day`]) an Tagen, die nach den Regeln `s` Arbeitstage
/// sind. Die Markierung entsteht beim ersten Entsperren an einem freien Tag; wird der Tag
/// nachträglich zum Arbeitstag (ein Stand der Arbeitszeitregeln rückwirkend geändert), hat er
/// ein Soll – dann muss auch zählen, was an ihm erfasst wurde, sonst stünde das volle Soll
/// gegen null Arbeitszeit. Tage, die nur aus der Markierung bestanden, entfallen. In der
/// Datenbank bleibt die Markierung stehen, bis der Tag neu geschrieben wird: Wer die Änderung
/// der Regeln zurücknimmt, bekommt sie zurück.
pub fn drop_stale_free_days(days: &mut Vec<Day>, s: &Settings) {
    for d in days.iter_mut().filter(|d| d.free_day.is_some()) {
        if s.is_workday(d.date) {
            d.free_day = None;
        }
    }
    days.retain(|d| !d.is_empty());
}

fn init_schema(conn: &mut Connection, dir: &Path) -> Result<Option<String>> {
    let mut skipped = None;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i32 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(format!(
            "Die Datenbank stammt von einer neueren Tagwerk-Version (Schema {version})."
        )
        .into());
    }
    // Kommen ohne neue Version dazu (siehe `SCHEMA_ABSENCES`).
    tx.execute_batch(SCHEMA_ABSENCES)?;
    tx.execute_batch(SCHEMA_FREE_DAYS)?;
    tx.execute_batch(SCHEMA_WORK_RULES)?;
    let has_free_days: bool = tx.query_row(
        "SELECT count(*) FROM pragma_table_info('work_rules') WHERE name = ?1",
        [WORK_RULES_FREE_DAYS],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if !has_free_days {
        tx.execute_batch(&format!(
            "ALTER TABLE work_rules ADD COLUMN {WORK_RULES_FREE_DAYS} INTEGER NOT NULL DEFAULT 0"
        ))?;
    }
    let mut imported_file = None;
    if version < SCHEMA_VERSION {
        tx.execute_batch(SCHEMA_SETTINGS)?;
        tx.execute_batch(SCHEMA_WORK)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    if version == 0 {
        tx.execute_batch(SCHEMA)?;
        let legacy = dir.join(LEGACY_FILE);
        if legacy.exists() {
            imported_file = Some(legacy.clone());
            let import = check_import(parse_file(&fs::read_to_string(&legacy)?), chrono::Local::now().naive_local());
            if !import.skipped.is_empty() {
                skipped = Some(import.skipped_text());
            }
            for d in &import.days {
                write_day(&tx, d)?;
            }
        }
    }
    tx.commit()?;
    if let Some(file) = imported_file {
        let archive = dir.join(LEGACY_IMPORTED);
        let original = if archive.exists() {
            file
        } else if let Err(e) = fs::rename(&file, &archive) {
            eprintln!("Tagwerk: {} konnte nicht umbenannt werden: {e}", file.display());
            file
        } else {
            archive
        };
        if let Some(reason) = skipped {
            return Ok(Some(format!(
                "{reason} Die ursprüngliche Datei ist unter {} erhalten. Korrigiere die betroffenen Tage und importiere sie erneut.",
                original.display()
            )));
        }
    }
    Ok(None)
}

fn load_between(conn: &Connection, from: &str, to: &str) -> Result<Vec<Day>> {
    let mut days: Vec<Day> = Vec::new();
    let parse = |s: String| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok();

    let mut stmt = conn.prepare(
        "SELECT date, from_s, to_s FROM periods WHERE date BETWEEN ?1 AND ?2 ORDER BY date, idx",
    )?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
    for row in rows {
        let (date, f, t): (String, i64, i64) = row?;
        if let Some(date) = parse(date) {
            day::day_mut(&mut days, date).periods.push(Span::new(f, t));
        }
    }

    let mut stmt = conn.prepare(
        "SELECT date, from_s, to_s, note FROM work_blocks WHERE date BETWEEN ?1 AND ?2 ORDER BY date, idx",
    )?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    for row in rows {
        let (date, f, t, note): (String, i64, i64, String) = row?;
        if let Some(date) = parse(date) {
            day::day_mut(&mut days, date).add_work(f, t, &note);
        }
    }

    // Erst die Tätigkeiten, dann die darüberliegenden Pausen laden (wie beim Markdown-Import).
    let mut stmt = conn.prepare(
        "SELECT date, from_s, to_s FROM breaks WHERE date BETWEEN ?1 AND ?2 ORDER BY date, idx",
    )?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
    for row in rows {
        let (date, f, t): (String, i64, Option<i64>) = row?;
        // Offene Mittagspausen früherer Versionen: Pausen ergeben sich jetzt aus den Sperrzeiten.
        if let (Some(date), Some(t)) = (parse(date), t) {
            day::day_mut(&mut days, date).breaks.push(Break { from: f, to: t.max(f) });
        }
    }

    let mut stmt = conn.prepare(
        "SELECT date, start_s, end_s FROM day_marks WHERE date BETWEEN ?1 AND ?2 ORDER BY date",
    )?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
    for row in rows {
        let (date, s, e): (String, Option<i64>, Option<i64>) = row?;
        if let Some(date) = parse(date) {
            let d = day::day_mut(&mut days, date);
            d.start = s;
            d.end = e;
        }
    }

    let mut stmt =
        conn.prepare("SELECT date, kind, half FROM absences WHERE date BETWEEN ?1 AND ?2 ORDER BY date")?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
    for row in rows {
        let (date, kind, half): (String, i64, i64) = row?;
        // Unbekannte Art (aus einer neueren Version): ohne Abwesenheit weiter.
        if let (Some(date), Some(kind)) = (parse(date), AbsenceKind::from_id(kind)) {
            day::day_mut(&mut days, date).absence = Some(Absence::new(kind, half != 0));
        }
    }

    let mut stmt = conn.prepare("SELECT date, counts FROM auto_counting WHERE date BETWEEN ?1 AND ?2 ORDER BY date")?;
    let rows = stmt.query_map([from, to], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
    for row in rows {
        let (date, state): (String, i64) = row?;
        // Unbekannter Zustand (aus einer neueren Version): zählt wie immer.
        if let (Some(date), Some(state)) = (parse(date), FreeDay::from_id(state)) {
            day::day_mut(&mut days, date).free_day = Some(state);
        }
    }

    days.retain(|d| !d.is_empty());
    Ok(days)
}

fn delete_day(conn: &Connection, date: NaiveDate) -> Result<()> {
    let key = date_key(date);
    conn.execute("DELETE FROM absences WHERE date = ?1", [&key])?;
    conn.execute("DELETE FROM auto_counting WHERE date = ?1", [&key])?;
    conn.execute("DELETE FROM periods WHERE date = ?1", [&key])?;
    conn.execute("DELETE FROM breaks WHERE date = ?1", [&key])?;
    conn.execute("DELETE FROM day_marks WHERE date = ?1", [&key])?;
    conn.execute("DELETE FROM work_blocks WHERE date = ?1", [&key])?;
    Ok(())
}

/// Ersetzt alle Zeilen eines Tages (ein leerer Tag wird nur gelöscht).
fn write_day(conn: &Connection, d: &Day) -> Result<()> {
    delete_day(conn, d.date)?;
    if d.is_empty() {
        return Ok(());
    }
    let key = date_key(d.date);
    for (i, p) in d.periods.iter().enumerate() {
        conn.execute(
            "INSERT INTO periods (date, idx, from_s, to_s) VALUES (?1, ?2, ?3, ?4)",
            params![key, i as i64, p.from, p.to],
        )?;
    }
    for (i, b) in d.breaks.iter().enumerate() {
        conn.execute(
            "INSERT INTO breaks (date, idx, from_s, to_s) VALUES (?1, ?2, ?3, ?4)",
            params![key, i as i64, b.from, b.to],
        )?;
    }
    for (i, w) in d.work.iter().enumerate() {
        conn.execute(
            "INSERT INTO work_blocks (date, idx, from_s, to_s, note) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key, i as i64, w.from, w.to, w.note],
        )?;
    }
    if d.start.is_some() || d.end.is_some() {
        conn.execute(
            "INSERT INTO day_marks (date, start_s, end_s) VALUES (?1, ?2, ?3)",
            params![key, d.start, d.end],
        )?;
    }
    if let Some(a) = d.absence {
        conn.execute(
            "INSERT INTO absences (date, kind, half) VALUES (?1, ?2, ?3)",
            params![key, a.kind.id(), a.half as i64],
        )?;
    }
    if let Some(f) = d.free_day {
        conn.execute("INSERT INTO auto_counting (date, counts) VALUES (?1, ?2)", params![key, f.id()])?;
    }
    Ok(())
}

/// Löscht alle bis auf die neuesten [`MAX_BACKUPS`] Backups (`.db` und ältere `.md`).
fn prune_backups(bdir: &Path) -> Result<()> {
    let mut names: Vec<PathBuf> = fs::read_dir(bdir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tagwerk-") && (n.ends_with(".db") || n.ends_with(".md")))
        })
        .collect();
    names.sort();
    if names.len() > MAX_BACKUPS {
        let excess = names.len() - MAX_BACKUPS;
        for p in names.into_iter().take(excess) {
            let _ = fs::remove_file(p);
        }
    }
    Ok(())
}

// ---------- Formatieren ----------

pub fn weekday_short(d: NaiveDate) -> &'static str {
    match d.weekday() {
        Weekday::Mon => "Mo",
        Weekday::Tue => "Di",
        Weekday::Wed => "Mi",
        Weekday::Thu => "Do",
        Weekday::Fri => "Fr",
        Weekday::Sat => "Sa",
        Weekday::Sun => "So",
    }
}

/// `Mo, 16.11.2026`
pub fn fmt_date(d: NaiveDate) -> String {
    format!("{}, {}", weekday_short(d), d.format("%d.%m.%Y"))
}

/// `16.11.2026`
pub fn fmt_date_short(d: NaiveDate) -> String {
    d.format("%d.%m.%Y").to_string()
}

/// `HH:MM:SS` für Dauern (Stunden dürfen > 24 sein).
pub fn fmt_hms(secs: i64) -> String {
    let s = secs.max(0);
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

/// `7:05 h` – kurz für Menü und Fenster.
pub fn fmt_hm(secs: i64) -> String {
    let m = secs.max(0) / 60;
    format!("{}:{:02} h", m / 60, m % 60)
}

fn parse_duration(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    let nums: Option<Vec<i64>> = parts.iter().map(|p| p.trim().parse::<i64>().ok()).collect();
    let nums = nums?;
    match nums.as_slice() {
        [h, m, s] => Some(h * 3600 + m * 60 + s),
        [h, m] => Some(h * 3600 + m * 60),
        _ => None,
    }
}

/// "Mo, 16.11.2026" oder "16.11.2026" oder "2026-11-16"
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let token = s.trim().rsplit(' ').next()?.trim();
    NaiveDate::parse_from_str(token, "%d.%m.%Y")
        .or_else(|_| NaiveDate::parse_from_str(token, "%Y-%m-%d"))
        .ok()
}

// ---------- Markdown: Import ----------

#[derive(PartialEq)]
enum Section {
    Summary,
    Corrections,
    Periods,
    Other,
}

/// Liest alle Tage aus einem Markdown-Text (Export oder Datei früherer Versionen;
/// unbekannte Zeilen werden ignoriert).
pub fn parse_file(text: &str) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut legacy: Vec<(NaiveDate, i64, i64, i64)> = Vec::new();
    let mut has_periods_section = false;
    let mut section = Section::Summary;

    for line in text.lines() {
        let line = line.trim();
        if let Some(head) = line.strip_prefix("## ") {
            let head = head.to_lowercase();
            section = if head.contains("korrektur") {
                Section::Corrections
            } else if head.contains("periode") {
                has_periods_section = true;
                Section::Periods
            } else {
                Section::Other
            };
            continue;
        }
        if !line.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        let Some(date) = cells.first().and_then(|c| parse_date(c)) else { continue };
        match section {
            Section::Summary if cells.len() >= 4 => {
                if let (Some(first), Some(last), Some(work)) =
                    (parse_clock(cells[1]), parse_clock(cells[2]), parse_duration(cells[3]))
                {
                    legacy.retain(|l| l.0 != date);
                    legacy.push((date, first, last.max(first), work));
                }
            }
            Section::Corrections if cells.len() >= 3 => {
                let kind = cells[1].to_lowercase();
                if kind.contains("erfassung") {
                    // Ohne Uhrzeiten; was gilt, steht in der Notiz.
                    let note = cells.get(4).copied().unwrap_or("");
                    day::day_mut(&mut days, date).free_day = Some(FreeDay::parse(note));
                    continue;
                }
                if kind.contains("abwesen") {
                    // Ohne Uhrzeiten; die Art steht in der Notiz.
                    if let Some(a) = cells.get(4).and_then(|c| Absence::parse(c)) {
                        day::day_mut(&mut days, date).absence = Some(a);
                    }
                    continue;
                }
                let Some(from) = parse_clock(cells[2]) else { continue };
                let to = cells.get(3).and_then(|c| parse_clock(c));
                let d = day::day_mut(&mut days, date);
                if kind.contains("beginn") || kind.contains("start") {
                    d.start = Some(from);
                } else if kind.contains("feierabend") || kind.contains("ende") {
                    d.end = Some(from);
                } else if kind.contains("pause") {
                    // „läuft“ (offene Pause früherer Versionen) wird ignoriert.
                    if let Some(to) = to {
                        d.add_break(from, to);
                    }
                } else if kind.contains("ohne mac") || kind.contains("arbeit") {
                    if let Some(to) = to {
                        let note = cells.get(4).copied().unwrap_or("");
                        // Erst alle Tätigkeiten sammeln. add_work würde frühere
                        // Zeilen bereits vor der Konfliktprüfung überschreiben.
                        if to > from {
                            d.work.push(day::WorkBlock {
                                from,
                                to,
                                note: if note == "–" { String::new() } else { note.to_string() },
                            });
                        }
                    }
                }
            }
            Section::Periods if cells.len() >= 3 => {
                if let (Some(from), Some(to)) = (parse_clock(cells[1]), parse_clock(cells[2])) {
                    day::day_mut(&mut days, date).add_period(from, to);
                }
            }
            _ => {}
        }
    }

    for d in &mut days {
        d.work.sort_by_key(|w| (w.from, w.to));
    }

    // Ältere Datei ohne Perioden: aus der Übersicht ableiten.
    if !has_periods_section {
        for (date, first, last, work) in legacy {
            let d = day::day_mut(&mut days, date);
            if !d.periods.is_empty() {
                continue;
            }
            let span = last - first;
            if work >= span || work <= 0 {
                d.add_period(first, (first + work.max(0)).min(DAY_END));
            } else {
                // Pause in die Mitte legen, damit Beginn, Ende und Arbeitszeit stimmen.
                let half = work / 2;
                d.add_period(first, first + half);
                d.add_period(last - (work - half), last);
            }
        }
    }
    days.retain(|d| !d.is_empty());
    days
}

/// Ergebnis der Prüfung eines Imports ([`check_import`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Import {
    /// Tage, die übernommen werden.
    pub days: Vec<Day>,
    /// Tage, die nicht übernommen werden, mit dem Grund.
    pub skipped: Vec<(NaiveDate, String)>,
}

impl Import {
    /// `Übersprungen: 12.03.2026 (Arbeitsbeginn nicht vor dem Feierabend), …` – leer, wenn
    /// nichts übersprungen wurde; bei vielen Tagen stehen die ersten drei da.
    pub fn skipped_text(&self) -> String {
        if self.skipped.is_empty() {
            return String::new();
        }
        let mut parts: Vec<String> =
            self.skipped.iter().take(3).map(|(d, why)| format!("{} ({why})", fmt_date_short(*d))).collect();
        if self.skipped.len() > 3 {
            parts.push(format!("und {} weitere", self.skipped.len() - 3));
        }
        format!("Übersprungen: {}.", parts.join(", "))
    }
}

/// Prüft eingelesene Tage ([`parse_file`]) auf das, was auch das Fenster „Aufzeichnungen“ nicht
/// zulässt: Zeiten in der Zukunft, einen Arbeitsbeginn, der nicht vor dem Feierabend liegt,
/// überlappende Tätigkeiten oder Pausen, Grenzen innerhalb einer Pause oder eine ganztägige
/// Abwesenheit neben anderen Einträgen. Solche Tage werden übersprungen –
/// eine Datei von Hand oder aus einer älteren Version brächte sonst Tage in die Datenbank, die
/// falsch rechnen und sich im Fenster nicht mehr herstellen ließen. Pausen ohne Dauer entfallen
/// stillschweigend.
pub fn check_import(days: Vec<Day>, now: NaiveDateTime) -> Import {
    let (today, clock) = (now.date(), day::secs_of(now.time()));
    let mut out = Import { days: Vec::new(), skipped: Vec::new() };
    for mut d in days {
        d.work.sort_by_key(|w| (w.from, w.to));
        d.breaks.retain(|b| b.to > b.from);
        d.sort_breaks();
        let latest = [
            d.periods.last().map(|p| p.to),
            d.work.last().map(|w| w.to),
            d.breaks.iter().map(|b| b.to).max(),
            d.start,
            d.end,
        ]
        .into_iter()
        .flatten()
        .max();
        let problem = if d.date > today && d.has_entries() {
            Some("Zeiten in der Zukunft")
        } else if d.date == today && latest.is_some_and(|t| t > clock) {
            Some("Zeiten nach der jetzigen Uhrzeit")
        } else if !day::bounds_in_order(d.start, d.end) {
            Some("Arbeitsbeginn nicht vor dem Feierabend")
        } else if d.work.windows(2).any(|pair| pair[0].to > pair[1].from) {
            Some("überlappende Tätigkeiten ohne Mac")
        } else if d.breaks.windows(2).any(|pair| pair[0].to > pair[1].from) {
            Some("überlappende Pausen")
        } else if d.bound_in_break() {
            Some("Arbeitsbeginn oder Feierabend innerhalb einer Pause")
        } else if d.locks_entries() && d.has_entries() {
            Some("ganztägige Abwesenheit neben anderen Einträgen")
        } else {
            None
        };
        match problem {
            Some(why) => out.skipped.push((d.date, why.to_string())),
            None if d.is_empty() => {}
            None => out.days.push(d),
        }
    }
    out
}

// ---------- Markdown: Export ----------

/// Standard-Zeitraum des Exports: die letzten 28 Tage bis einschließlich `today`.
pub fn default_export_range(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    (today - Duration::days(EXPORT_DAYS - 1), today)
}

/// Vorschlag für den Dateinamen: `tagwerk-2026-10-21_2026-11-17.md`.
pub fn export_file_name(from: NaiveDate, to: NaiveDate, format: ExportFormat) -> String {
    format!("tagwerk-{}_{}.{}", date_key(from), date_key(to), format.extension())
}

/// Format eines Exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    /// Vollständig: Übersicht, Hinweise, Korrekturen und erfasste Perioden – lässt sich wieder
    /// einlesen.
    Markdown,
    /// Die Übersicht als Tabelle für Excel oder Numbers.
    Csv,
    /// Die Übersicht mit Wochensummen und Hinweisen zum Drucken.
    Pdf,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 3] = [ExportFormat::Markdown, ExportFormat::Csv, ExportFormat::Pdf];

    /// Bezeichnung in der Auswahl.
    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Markdown => "Markdown (vollständig, wieder einlesbar)",
            ExportFormat::Csv => "CSV (Tabelle für Excel)",
            ExportFormat::Pdf => "PDF (zum Drucken)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Markdown => "md",
            ExportFormat::Csv => "csv",
            ExportFormat::Pdf => "pdf",
        }
    }

    /// Format nach Namen (`md`, `markdown`, `csv`, `pdf`) oder Dateiendung.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().trim_start_matches('.').to_lowercase().as_str() {
            "md" | "markdown" => Some(ExportFormat::Markdown),
            "csv" => Some(ExportFormat::Csv),
            "pdf" => Some(ExportFormat::Pdf),
            _ => None,
        }
    }

    /// Format nach der Endung des Dateinamens `path`.
    pub fn from_path(path: &str) -> Option<Self> {
        Path::new(path).extension().and_then(|e| e.to_str()).and_then(Self::from_name)
    }
}

/// Schreibt den Export für die Tage von `from` bis `to` im Format `format` nach `path`.
/// `days` darf auch den Tag vor `from` enthalten (für die Ruhezeit).
pub fn write_export(
    days: &[Day],
    from: NaiveDate,
    to: NaiveDate,
    now: NaiveDateTime,
    settings: &Settings,
    format: ExportFormat,
    path: &Path,
) -> Result<()> {
    match format {
        ExportFormat::Markdown => fs::write(path, export_markdown(days, from, to, now, settings))?,
        ExportFormat::Csv => fs::write(path, export_csv(&Report::new(days, from, to, now.date(), settings)))?,
        #[cfg(target_os = "macos")]
        ExportFormat::Pdf => crate::pdf::write(&Report::new(days, from, to, now.date(), settings), settings, now, path)?,
        #[cfg(not(target_os = "macos"))]
        ExportFormat::Pdf => return Err("PDF gibt es nur unter macOS.".into()),
    }
    Ok(())
}

/// Erklärung zum Soll eines Exports von `from` bis `to` (`today`: heute): worauf es beruht und
/// welche Tage zählen – so, wie [`rules::balance`] rechnet. Steht in PDF und Markdown.
pub fn target_note(settings: &Settings, from: NaiveDate, to: NaiveDate, today: NaiveDate) -> String {
    let basis = settings.target_basis(from, to);
    // Der laufende Tag zählt nur, soweit sein Soll erarbeitet ist (bis zum Feierabend).
    if from <= today && today <= to {
        format!("{basis}; Arbeitstage bis gestern auch ohne Eintrag, heute nur das schon Erarbeitete")
    } else {
        format!("{basis}; Arbeitstage bis gestern auch ohne Eintrag")
    }
}

/// Ein Tag in der Übersicht ([`Report`]), mit den Werten wie im Fenster „Aufzeichnungen“
/// (Arbeitszeit und Pausen nach den angezeigten Uhrzeiten).
#[derive(Clone, Debug, PartialEq)]
pub struct ReportDay {
    pub date: NaiveDate,
    pub first_start: Option<i64>,
    pub last_end: Option<i64>,
    pub work: i64,
    /// Auch ein Abschnitt innerhalb derselben Minute zählt als Arbeitstag.
    has_work: bool,
    has_balance: bool,
    pub pause: i64,
    /// Arbeitszeit, die in den Saldo eingeht (siehe [`Settings::counted_work`]; an einem freien
    /// Tag, an dem sie nicht zählt, 0).
    pub counted: i64,
    /// Soll, das in den Saldo eingeht (siehe [`Settings::counted_target`]).
    pub target: i64,
    /// Abwesenheit, z. B. `Urlaub (halber Tag)` (leer = keine).
    pub absence: String,
    /// Manuell korrigiert?
    pub corrected: bool,
    pub warnings: Vec<String>,
}

/// Übersicht eines Zeitraums: Grundlage für CSV und PDF.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub days: Vec<ReportDay>,
}

impl Report {
    /// `days`: alle Tage (für die Ruhezeit am ersten Tag und die Arbeitstage ohne Eintrag,
    /// die ab dem ersten erfassten Tag ins Soll zählen), `today`: heute.
    pub fn new(days: &[Day], from: NaiveDate, to: NaiveDate, today: NaiveDate, settings: &Settings) -> Self {
        let mut rows: Vec<ReportDay> = days
            .iter()
            .filter(|d| d.date >= from && d.date <= to)
            .filter_map(|d| {
                let r = d.record(settings)?;
                let (first_start, last_end) = d.report_bounds(settings);
                Some(ReportDay {
                    date: r.date,
                    first_start,
                    last_end,
                    work: r.shown_work_secs,
                    has_work: r.work_secs > 0,
                    has_balance: settings.day_balance(d, &r, today).is_some(),
                    pause: r.shown_pause_secs,
                    counted: settings.counted_work(d.date, r.shown_work_secs),
                    target: settings.counted_target(d, &r, today),
                    absence: d.absence.map(Absence::label).unwrap_or_default(),
                    corrected: d.has_corrections(),
                    warnings: rules::day_warnings(days, d.date, settings).iter().map(rules::Warning::text).collect(),
                })
            })
            .collect();
        // Arbeitstage ohne Eintrag: keine Arbeitszeit, aber das Soll.
        rows.extend(rules::missing_workdays(days, from, to, today, settings).into_iter().map(|date| ReportDay {
            date,
            first_start: None,
            last_end: None,
            work: 0,
            has_work: false,
            has_balance: true,
            pause: 0,
            counted: 0,
            target: settings.daily_target(date),
            absence: String::new(),
            corrected: false,
            warnings: Vec::new(),
        }));
        rows.sort_by_key(|d| d.date);
        Self { from, to, days: rows }
    }

    /// Summen: Arbeitszeit, Pausen, Soll und Zahl der Tage mit Arbeitszeit.
    pub fn totals(&self) -> (i64, i64, i64, usize) {
        self.days.iter().fold((0, 0, 0, 0), |(w, p, t, n), d| {
            (w + d.work, p + d.pause, t + d.target, n + usize::from(d.has_work))
        })
    }

    /// Saldo des Zeitraums (Arbeit an freien Tagen nur, wenn sie zählt).
    pub fn balance(&self) -> i64 {
        self.days.iter().map(ReportDay::balance).sum()
    }
}

impl ReportDay {
    /// Saldo des Tages: Arbeitszeit, die zählt, minus Soll.
    pub fn balance(&self) -> i64 {
        self.counted - self.target
    }

    /// Gibt es einen Saldo – Arbeitszeit, die zählt, oder ein Soll? Arbeit an einem freien Tag,
    /// die nicht zählt, hat keinen.
    pub fn has_balance(&self) -> bool {
        self.has_balance
    }
}

/// `7:48` (ohne Einheit, für Tabellen).
fn fmt_h_m(secs: i64) -> String {
    let m = secs.max(0) / 60;
    format!("{}:{:02}", m / 60, m % 60)
}

/// Die Übersicht als CSV für Tabellenprogramme: je Tag eine Zeile, Felder mit Semikolon
/// getrennt, Dezimalkomma, Zeilenende CRLF und BOM – so öffnet ein deutsches Excel die Datei
/// ohne Umweg. Salden haben ein einfaches Minuszeichen, damit sie sich weiterverrechnen lassen;
/// ein Tag ohne Saldo (Arbeit an einem freien Tag, die nicht zählt) hat dort ein leeres Feld –
/// wie Beginn und Ende an einem Tag ohne Arbeitszeit.
pub fn export_csv(report: &Report) -> String {
    let field = |s: &str| {
        if s.contains([';', '"', '\n']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    let mut out = String::from("\u{feff}");
    out.push_str(
        "Datum;Wochentag;Beginn;Ende;Arbeitszeit;Arbeitszeit (Std.);Pausen;Soll;Saldo;Abwesenheit;Korrigiert;Hinweise\r\n",
    );
    for d in &report.days {
        let balance = d.balance();
        let clock = |t: Option<i64>| t.map(fmt_clock).unwrap_or_default();
        let cells = [
            fmt_date_short(d.date),
            weekday_short(d.date).to_string(),
            clock(d.first_start),
            clock(d.last_end),
            fmt_h_m(d.work),
            format!("{:.2}", d.work as f64 / 3600.0).replace('.', ","),
            fmt_h_m(d.pause),
            fmt_h_m(d.target),
            if d.has_balance() {
                format!("{}{}", if balance < 0 { "-" } else { "+" }, fmt_h_m(balance.abs()))
            } else {
                String::new()
            },
            d.absence.clone(),
            if d.corrected { "ja" } else { "nein" }.to_string(),
            d.warnings.join(" | "),
        ];
        out.push_str(&cells.iter().map(|c| field(c)).collect::<Vec<_>>().join(";"));
        out.push_str("\r\n");
    }
    out
}

/// Markdown mit Übersicht (samt Summe und Saldo), Hinweisen, Korrekturen und erfassten
/// Perioden für die Tage von `from` bis einschließlich `to`. Lässt sich mit [`parse_file`]
/// wieder einlesen. `days` darf auch den Tag vor `from` enthalten (für die Ruhezeit).
pub fn export_markdown(
    days: &[Day],
    from: NaiveDate,
    to: NaiveDate,
    now: NaiveDateTime,
    settings: &Settings,
) -> String {
    let all = days;
    let days: Vec<&Day> = days.iter().filter(|d| d.date >= from && d.date <= to).collect();
    let mut s = String::new();
    s.push_str(&format!(
        "# Tagwerk – Arbeitszeiten {} bis {}\n\n",
        fmt_date_short(from),
        fmt_date_short(to)
    ));
    // Bei einem Wechsel der Regeln im Zeitraum stehen sie als Liste unter der Erklärung.
    let periods = settings.rules_between(from, to);
    let (pause, frame) = match periods.as_slice() {
        [(_, r)] => (format!("unter {} Min.", r.min_pause / 60), format!(" ({})", r.frame_text())),
        _ => ("unter der Mindestpause".to_string(), String::new()),
    };
    s.push_str(&format!(
        "Exportiert am {} um {} Uhr. Arbeitszeit = Zeit, in der der Mac entsperrt war, verrechnet \
         mit den manuellen Korrekturen. Sperren {pause} zählen als Arbeitszeit. Beginn und Ende \
         zeigen die tatsächlichen Uhrzeiten. Für die Arbeitszeit und die Pausen zwischen den \
         angerechneten Abschnitten zählt nur die Zeit im Arbeitszeitrahmen{frame}. \
         Der Saldo rechnet wie das Fenster „Aufzeichnungen“ mit den Uhrzeiten \
         in ganzen Minuten.\n\n",
        fmt_date_short(now.date()),
        now.format("%H:%M"),
    ));
    if periods.len() > 1 {
        s.push_str("Regeln:\n\n");
        for line in settings.summary_between(from, to) {
            s.push_str(&format!("- {line}\n"));
        }
        s.push('\n');
    }
    s.push_str("| Datum | Beginn | Ende | Arbeitszeit | Pausenzeit | Saldo |\n");
    s.push_str("|:------|:------:|:----:|------------:|-----------:|------:|\n");
    // `counted`: Arbeitszeit, die in den Saldo eingeht (ohne freie Tage, an denen sie nicht
    // zählt) – wie im Fenster nach den angezeigten Uhrzeiten, damit Markdown, CSV, PDF und
    // Fenster denselben Saldo nennen und die Summe zu den Zeilen passt. Arbeitszeit und
    // Pausenzeit stehen daneben sekundengenau.
    let (mut work, mut counted, mut pause, mut target, mut count) = (0, 0, 0, 0, 0);
    // Arbeitstage ohne Eintrag stehen mit ihrem Soll dazwischen.
    let mut missing = rules::missing_workdays(all, from, to, now.date(), settings).into_iter().peekable();
    let mut add_missing = |s: &mut String, target: &mut i64, before: Option<NaiveDate>| {
        while let Some(date) = missing.next_if(|m| before.is_none_or(|b| *m < b)) {
            let day_target = settings.daily_target(date);
            *target += day_target;
            s.push_str(&format!(
                "| {} | – | – | {} | {} | {} |\n",
                fmt_date(date),
                fmt_hms(0),
                fmt_hms(0),
                rules::fmt_balance(-day_target)
            ));
        }
    };
    for d in &days {
        let Some(r) = d.record(settings) else { continue };
        add_missing(&mut s, &mut target, Some(d.date));
        let day_target = settings.counted_target(d, &r, now.date());
        let day_counted = settings.counted_work(d.date, r.shown_work_secs);
        let day_balance = settings.day_balance(d, &r, now.date());
        work += r.work_secs;
        counted += day_counted;
        pause += r.pause_secs();
        target += day_target;
        if r.work_secs > 0 {
            count += 1;
        }
        let (first, last) = d.report_bounds(settings);
        let clock = |at: Option<i64>| at.map_or_else(|| "–".to_string(), fmt_clock_s);
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            fmt_date(r.date),
            clock(first),
            clock(last),
            fmt_hms(r.work_secs),
            fmt_hms(r.pause_secs()),
            day_balance.map_or("–".to_string(), rules::fmt_balance),
        ));
    }
    add_missing(&mut s, &mut target, None);
    let label = if count == 1 { "Arbeitstag" } else { "Arbeitstage" };
    s.push_str(&format!(
        "| **Summe: {count} {label}** | | | **{}** | **{}** | **{}** |\n",
        fmt_hms(work),
        fmt_hms(pause),
        rules::fmt_balance(counted - target)
    ));
    s.push_str(&format!("\nSoll: {} ({}).\n", fmt_hm(target), target_note(settings, from, to, now.date())));

    s.push_str(&format!("\n{HEAD_WARNINGS}\n\n"));
    let warnings: Vec<(NaiveDate, rules::Warning)> = days
        .iter()
        .flat_map(|d| rules::day_warnings(all, d.date, settings).into_iter().map(|w| (d.date, w)))
        .collect();
    if warnings.is_empty() {
        s.push_str("Keine Verstöße gegen Arbeitszeitgesetz oder Arbeitszeitrahmen.\n");
    } else {
        s.push_str("| Datum | Hinweis |\n");
        s.push_str("|:------|:--------|\n");
        for (date, w) in warnings {
            s.push_str(&format!("| {} | {} |\n", fmt_date(date), w.text()));
        }
    }

    s.push_str(&format!("\n{HEAD_CORRECTIONS}\n\n"));
    s.push_str("Manuell festgelegt. Art: Arbeitsbeginn, Pause, Arbeit ohne Mac (z. B. Telefonat oder Meeting), Feierabend, Abwesenheit (Urlaub, Sonderurlaub, Krank, Feiertag, Zeitausgleich) oder Erfassung (freier Tag: erfasste Zeit gezählt oder nicht).\n\n");
    s.push_str("| Datum | Art | Von | Bis | Notiz |\n");
    s.push_str("|:------|:----|:---:|:---:|:------|\n");
    for d in &days {
        let date = fmt_date(d.date);
        if let Some(st) = d.start {
            s.push_str(&format!("| {date} | {KIND_START} | {} | – | |\n", fmt_clock_s(st)));
        }
        for w in &d.work {
            s.push_str(&format!(
                "| {date} | {KIND_WORK} | {} | {} | {} |\n",
                fmt_clock_s(w.from),
                fmt_clock_s(w.to),
                w.note.replace('|', "/").replace('\n', " ")
            ));
        }
        for b in &d.breaks {
            s.push_str(&format!(
                "| {date} | {KIND_BREAK} | {} | {} | |\n",
                fmt_clock_s(b.from),
                fmt_clock_s(b.to)
            ));
        }
        if let Some(e) = d.end {
            s.push_str(&format!("| {date} | {KIND_END} | {} | – | |\n", fmt_clock_s(e)));
        }
        if let Some(a) = d.absence {
            s.push_str(&format!("| {date} | {KIND_ABSENCE} | – | – | {} |\n", a.label()));
        }
        if let Some(f) = d.free_day {
            s.push_str(&format!("| {date} | {KIND_COUNTING} | – | – | {} |\n", f.label()));
        }
    }

    s.push_str(&format!("\n{HEAD_PERIODS}\n\n"));
    s.push_str("Automatisch erfasst (Mac entsperrt, Tagwerk aktiv), ungekürzt.\n\n");
    s.push_str("| Datum | Von | Bis |\n");
    s.push_str("|:------|:---:|:---:|\n");
    for d in &days {
        let date = fmt_date(d.date);
        for p in &d.periods {
            s.push_str(&format!("| {date} | {} | {} |\n", fmt_clock_s(p.from), fmt_clock_s(p.to)));
        }
    }
    s
}

// ---------- Status der Menüleisten-App ----------

/// Was die Menüleisten-App gerade tut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Angehalten (z. B. gesperrt), ohne dass der Benutzer „Arbeit unterbrechen“ gewählt hat.
    Paused,
    /// Der Benutzer hat „Arbeit unterbrechen“ gewählt – seit diesem Zeitpunkt.
    Break(NaiveDateTime),
    /// Der Benutzer arbeitet ohne Mac weiter (Meeting, Telefonat …) – seit diesem Zeitpunkt.
    Away(NaiveDateTime, Activity),
    /// Außerhalb des Arbeitszeitrahmens: es wird nichts gezählt.
    Outside,
    /// Automatische Erfassung läuft außerhalb des Rahmens.
    OutsideRunning,
    /// Freier Tag ohne „Heute erfassen“: es wird erfasst, aber nicht gezählt.
    FreeDay,
    Closed,
    /// Heute ganztägig abwesend (Urlaub, Krank …): es wird nichts erfasst.
    Absent,
}

const STATUS_TIME: &str = "%Y-%m-%dT%H:%M:%S";

impl Status {
    pub fn running(self) -> bool {
        matches!(self, Self::Running | Self::OutsideRunning | Self::Away(..))
    }

    /// Während „Arbeit unterbrechen“ ist der Pausenbeginn der späteste Feierabend.
    pub fn break_start(self, date: NaiveDate) -> Option<i64> {
        match self {
            Self::Break(since) if since.date() == date => Some(day::secs_of(since.time())),
            _ => None,
        }
    }

    fn to_line(self) -> String {
        match self {
            Status::Running => "running".into(),
            Status::Paused => "paused".into(),
            Status::Break(since) => format!("break {}", since.format(STATUS_TIME)),
            Status::Away(since, a) => format!("away {} {}", since.format(STATUS_TIME), a.key()),
            Status::Outside => "outside".into(),
            Status::OutsideRunning => "outside running".into(),
            Status::FreeDay => "free".into(),
            Status::Closed => "closed".into(),
            Status::Absent => "absent".into(),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        match words.next()? {
            "running" => Some(Status::Running),
            "paused" => Some(Status::Paused),
            "break" => NaiveDateTime::parse_from_str(words.next()?, STATUS_TIME).ok().map(Status::Break),
            "away" => {
                let since = NaiveDateTime::parse_from_str(words.next()?, STATUS_TIME).ok()?;
                Some(Status::Away(since, Activity::from_key(words.next().unwrap_or(""))))
            }
            "outside" if words.next() == Some("running") => Some(Status::OutsideRunning),
            "outside" => Some(Status::Outside),
            "free" => Some(Status::FreeDay),
            "closed" => Some(Status::Closed),
            "absent" => Some(Status::Absent),
            _ => None,
        }
    }
}

pub fn write_status(status: Status) {
    let _ = fs::create_dir_all(data_dir());
    let _ = fs::write(status_file(), format!("{}\n", status.to_line()));
}

/// `None` = unbekannt (App läuft nicht).
pub fn read_status() -> Option<Status> {
    Status::parse(&fs::read_to_string(status_file()).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(hh: i64, mm: i64) -> i64 {
        hh * 3600 + mm * 60
    }

    #[test]
    fn status_line_round_trip() {
        let since = date(17).and_hms_opt(12, 3, 9).unwrap();
        for st in [
            Status::Running,
            Status::Paused,
            Status::Break(since),
            Status::Away(since, Activity::Meeting),
            Status::Away(since, Activity::Other),
            Status::Outside,
            Status::OutsideRunning,
            Status::FreeDay,
            Status::Closed,
            Status::Absent,
        ] {
            assert_eq!(Status::parse(&st.to_line()), Some(st));
        }
        assert_eq!(Status::to_line(Status::Break(since)), "break 2026-11-17T12:03:09");
        assert_eq!(Status::to_line(Status::Away(since, Activity::Call)), "away 2026-11-17T12:03:09 call");
        assert_eq!(Status::parse("away 2026-11-17T12:03:09"), Some(Status::Away(since, Activity::Other)));
        assert_eq!(Status::parse("break"), None);
        assert_eq!(Status::parse("break\n"), None);
        assert_eq!(Status::parse("paused\n"), Some(Status::Paused));
    }

    fn date(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }

    fn now() -> NaiveDateTime {
        date(17).and_hms_opt(10, 0, 0).unwrap()
    }

    fn st() -> Settings {
        Settings::default()
    }

    /// Eigener, leerer Ordner je Test (Tests laufen parallel).
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tagwerk-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_days() -> Vec<Day> {
        let mut d = Day::new(date(16));
        d.add_period(h(8, 12), h(11, 58));
        d.add_period(h(12, 41), h(17, 30));
        d.start = Some(h(8, 0));
        d.breaks.push(Break { from: h(12, 0), to: h(12, 45) });
        d.end = Some(h(17, 15));
        d.add_work(h(18, 0), h(18, 30), "Telefonat");
        let mut short_lock = Day::new(date(17));
        short_lock.add_period(h(8, 0), h(9, 30));
        short_lock.add_period(h(9, 40), h(10, 0)); // 10 Min. gesperrt: zählt als Arbeit
        vec![d, short_lock]
    }

    #[test]
    fn pause_preserves_meeting_across_database_and_markdown() {
        let dir = temp_dir("pause-meeting");
        let mut db = Db::open_in(&dir).unwrap();
        let mut d = Day::new(date(16));
        d.add_work(h(12, 0), h(13, 0), "Meeting");
        d.add_break(h(12, 15), h(12, 45));
        let days = vec![d];
        db.save_days(&days, &[], now()).unwrap();
        let md = export_markdown(&days, date(16), date(16), now(), &st());
        for mut restored in [db.load().unwrap(), parse_file(&md)] {
            assert_eq!(restored, days);
            assert_eq!(restored[0].visible_work().len(), 2);
            restored[0].breaks.clear();
            assert_eq!(restored[0].record(&st()).unwrap().work_secs, h(1, 0));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_order_does_not_change_the_meeting_or_its_pause() {
        let work = "| 16.11.2026 | Arbeit ohne Mac | 11:00 | 14:00 | Meeting |";
        let pause = "| 16.11.2026 | Pause | 12:00 | 12:30 | |";
        let load = |a, b| check_import(parse_file(&format!("## Korrekturen\n{a}\n{b}")), now());
        let original = load(work, pause);
        assert_eq!(original, load(pause, work));
        assert_eq!(original.days[0].record(&st()).unwrap().work_secs, h(2, 30));
        assert_eq!(original.days[0].work[0].span(), Span::new(h(11, 0), h(14, 0)));
        let mut day = original.days[0].clone();
        day.add_break(h(11, 45), h(12, 15));
        let result = check_import(vec![day], now());
        assert!(result.days.is_empty());
        assert_eq!(result.skipped, [(date(16), "überlappende Pausen".to_string())]);
        let mut day = original.days[0].clone();
        day.start = Some(h(12, 10));
        assert!(check_import(vec![day], now()).days.is_empty());
    }

    #[test]
    fn db_roundtrip_and_partial_save() {
        let dir = temp_dir("roundtrip");
        let mut db = Db::open_in(&dir).unwrap();
        let days = sample_days();
        db.save_days(&days, &[], now()).unwrap();
        assert_eq!(db.load().unwrap(), days);
        assert_eq!(db.load_range(date(17), date(17)).unwrap(), vec![days[1].clone()]);

        // Nur einen Tag schreiben: der andere bleibt unberührt.
        let mut changed = days[1].clone();
        changed.end = Some(h(9, 45));
        db.save_days(&[changed.clone()], &[], now()).unwrap();
        assert_eq!(db.load().unwrap(), vec![days[0].clone(), changed]);

        // Löschen und leere Tage
        db.save_days(&[Day::new(date(17))], &[date(16)], now()).unwrap();
        assert!(db.load().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_day_and_external_change() {
        let dir = temp_dir("edit");
        let mut a = Db::open_in(&dir).unwrap();
        let mut b = Db::open_in(&dir).unwrap();
        a.save_days(&sample_days(), &[], now()).unwrap();
        assert!(!a.changed_externally(), "eigene Änderung zählt nicht");
        assert!(b.changed_externally());
        b.edit_day(date(16), now(), |d| d.breaks.clear()).unwrap();
        assert!(a.changed_externally());
        assert!(a.load().unwrap()[0].breaks.is_empty());
        assert!(!a.changed_externally());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn consistency_reject_overlapping_activities_in_both_orders() {
        let meeting = "| 16.11.2026 | Arbeit ohne Mac | 11:00 | 14:00 | Meeting |";
        let call = "| 16.11.2026 | Arbeit ohne Mac | 12:00 | 12:30 | Telefonat |";
        let load = |a, b| check_import(parse_file(&format!("## Korrekturen\n{a}\n{b}")), now());
        let result = load(meeting, call);
        assert!(result.days.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result, load(call, meeting));
    }

    #[test]
    fn consistency_migration_and_manual_import_accept_the_same_days() {
        let dir = temp_dir("migration-check");
        let text = "## Korrekturen\n| 15.11.2020 | Pause | 12:00 | 12:30 | |\n\
                    | 15.11.2020 | Pause | 12:15 | 12:45 | |\n## Erfasste Perioden\n\
                    | 15.11.2020 | 08:00 | 17:00 |\n| 16.11.2020 | 08:00 | 09:00 |";
        fs::write(dir.join(LEGACY_FILE), text).unwrap();
        let db = Db::open_in(&dir).unwrap();
        let expected = check_import(parse_file(text), now());
        assert_eq!(expected.days.len(), 1);
        assert_eq!(db.load().unwrap(), expected.days);
        assert!(db.migration_notice.as_ref().unwrap().contains("überlappende Pausen"));
        assert_eq!(fs::read_to_string(dir.join(LEGACY_IMPORTED)).unwrap(), text);
        drop(db);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn consistency_subminute_day_retains_count_and_balance() {
        let mut d = Day::new(date(16));
        d.add_period(h(9, 0) + 10, h(9, 0) + 50);
        let days = [d];
        let report = Report::new(&days, date(16), date(16), date(16), &st());
        assert_eq!(report.totals(), (0, 0, 0, 1));
        assert!(report.days[0].has_balance());
        assert!(export_csv(&report).contains(";0:00;+0:00;"));
        let md = export_markdown(&days, date(16), date(16), date(16).and_hms_opt(10, 0, 0).unwrap(), &st());
        assert!(md.contains("1 Arbeitstag") && md.contains("+0:00 h"));
    }

    #[test]
    fn imports_legacy_markdown_once() {
        let dir = temp_dir("import");
        let days = sample_days();
        fs::write(dir.join(LEGACY_FILE), export_markdown(&days, date(1), date(30), now(), &st())).unwrap();
        let db = Db::open_in(&dir).unwrap();
        assert_eq!(db.load().unwrap(), days);
        assert!(!dir.join(LEGACY_FILE).exists());
        assert!(dir.join(LEGACY_IMPORTED).exists());
        drop(db);
        // Erneutes Öffnen importiert nichts doppelt, auch wenn wieder eine Datei daliegt.
        fs::write(dir.join(LEGACY_FILE), "| Mo, 02.11.2026 | 08:00:00 | 09:00:00 | 01:00:00 | 0 |\n").unwrap();
        let db = Db::open_in(&dir).unwrap();
        assert_eq!(db.load().unwrap(), days);
        assert!(dir.join(LEGACY_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_range_sum_and_roundtrip() {
        let days = sample_days();
        let md = export_markdown(&days, date(16), date(17), now(), &st());
        assert!(md.contains("# Tagwerk – Arbeitszeiten 16.11.2026 bis 17.11.2026"), "{md}");
        assert!(md.contains("| Mo, 16.11.2026 | 08:00:00 | 18:30:00 | 08:58:00 | 01:32:00 | +1:10 h |"), "{md}");
        assert!(md.contains("| Mo, 16.11.2026 | Pause | 12:00:00 | 12:45:00 | |"));
        assert!(md.contains("| Mo, 16.11.2026 | Arbeit ohne Mac | 18:00:00 | 18:30:00 | Telefonat |"), "{md}");
        // Der Dienstag ist heute und noch offen: Sein Soll zählt nur, soweit es erarbeitet ist.
        assert!(md.contains("| Di, 17.11.2026 | 08:00:00 | 10:00:00 | 02:00:00 | 00:00:00 | +0:00 h |"), "{md}");
        assert!(md.contains("| **Summe: 2 Arbeitstage** | | | **10:58:00** | **01:32:00** | **+1:10 h** |"), "{md}");
        assert!(md.contains("Soll: 9:48 h (39 Std./Woche, Mo–Fr; Arbeitstage bis gestern auch ohne Eintrag, heute nur das schon Erarbeitete)."), "{md}");
        assert!(md.contains("Keine Verstöße"), "{md}");
        assert_eq!(parse_file(&md), days);

        let only_16 = export_markdown(&days, date(10), date(16), now(), &st());
        assert!(!only_16.contains("17.11.2026 |"));
        assert!(only_16.contains("**Summe: 1 Arbeitstag**"));
        assert_eq!(parse_file(&only_16), vec![days[0].clone()]);
    }

    #[test]
    fn settings_roundtrip_and_schema_upgrade() {
        let dir = temp_dir("settings");
        // Datenbank im Schema 1 (ohne Einstellungen) mit einer offenen Mittagspause
        {
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute("INSERT INTO periods VALUES ('2026-11-16', 0, 28800, 36000)", []).unwrap();
            conn.execute("INSERT INTO breaks VALUES ('2026-11-16', 0, 36000, NULL)", []).unwrap();
        }
        let mut db = Db::open_in(&dir).unwrap();
        assert_eq!(db.load_settings().unwrap(), Settings::default());
        let days = db.load().unwrap();
        assert_eq!(days.len(), 1);
        assert!(days[0].breaks.is_empty(), "offene Pause wird ignoriert");

        let old = rules::WorkRules {
            min_pause: 20 * 60,
            weekly_target: h(38, 30),
            frame_from: h(6, 0),
            frame_to: h(20, 0),
            workdays: 0b0_1111,
            free_days_count: false,
        };
        let new = rules::WorkRules { weekly_target: h(30, 0), free_days_count: true, ..old };
        let custom = Settings {
            work: vec![
                rules::RulesPeriod { from: None, rules: old },
                rules::RulesPeriod { from: Some(date(16)), rules: new },
            ],
            min_work: 30 * 60,
            icon_set: rules::IconSet::Schlossuhr,
            show_time: true,
            hotkeys: true,
            auto_workdays_only: false,
            idle_secs: 10 * 60,
            ask_after_lock: true,
            notify_limit: false,
            notify_break: false,
            account_from: Some(date(2)),
            account_carry: -h(3, 30),
        };
        let mut other = Db::open_in(&dir).unwrap();
        other.save_settings(&custom, date(20)).unwrap();
        assert!(db.changed_externally(), "Einstellungen ändern die Datenbank");
        assert_eq!(db.load_settings().unwrap(), custom);
        // Für ältere Versionen stehen in `settings` die Regeln, die beim Speichern galten.
        let weekly: i64 = db.conn.query_row("SELECT value FROM settings WHERE key = ?1", [KEY_WEEKLY], |r| r.get(0)).unwrap();
        assert_eq!(weekly, h(30, 0));
        // Datenbank einer älteren Version (ohne Stände): Die Regeln aus `settings` gelten seit jeher.
        db.conn.execute("DELETE FROM work_rules", []).unwrap();
        let legacy = db.load_settings().unwrap();
        // Ob Arbeit an freien Tagen zählt, kennen ältere Versionen nicht: der Standard.
        let new_legacy = rules::WorkRules { free_days_count: false, ..new };
        assert_eq!(legacy.work, vec![rules::RulesPeriod { from: None, rules: new_legacy }]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_rules_get_the_free_days_column() {
        let dir = temp_dir("free-days-column");
        // `work_rules` in der ersten Fassung (ohne `free_days_count`), wie eine ältere Version
        // sie anlegt und füllt.
        {
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(SCHEMA_SETTINGS).unwrap();
            conn.execute_batch(SCHEMA_WORK).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
            conn.execute_batch(
                "CREATE TABLE work_rules (
                    valid_from TEXT PRIMARY KEY,
                    min_pause_s INTEGER NOT NULL,
                    weekly_target_s INTEGER NOT NULL,
                    frame_from_s INTEGER NOT NULL,
                    frame_to_s INTEGER NOT NULL,
                    workdays INTEGER NOT NULL
                ) WITHOUT ROWID;
                INSERT INTO work_rules VALUES ('', 900, 140400, 25200, 79200, 31);
                INSERT INTO work_rules VALUES ('2026-11-16', 900, 115200, 25200, 79200, 15);",
            )
            .unwrap();
        }
        let mut db = Db::open_in(&dir).unwrap();
        let s = db.load_settings().unwrap();
        assert_eq!(s.work.len(), 2);
        assert!(s.work.iter().all(|p| !p.rules.free_days_count), "Standard: zählt nicht");
        // Speichern und wieder laden: Die Einstellung bleibt je Stand erhalten.
        let mut changed = s.clone();
        changed.set_rules(Some(date(16)), rules::WorkRules { free_days_count: true, ..s.work[1].rules }, None);
        db.save_settings(&changed, date(20)).unwrap();
        let again = Db::open_in(&dir).unwrap().load_settings().unwrap();
        assert_eq!(again, changed);
        assert!(!again.rules(date(13)).free_days_count && again.rules(date(16)).free_days_count);
        // Eine ältere Version speichert ohne die Spalte: dann gilt der Standard.
        db.conn.execute(
            "INSERT OR REPLACE INTO work_rules (valid_from, min_pause_s, weekly_target_s, frame_from_s, frame_to_s, workdays)
             VALUES ('2026-11-16', 900, 115200, 25200, 79200, 15)",
            [],
        )
        .unwrap();
        assert!(!db.load_settings().unwrap().rules(date(16)).free_days_count);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn absences_survive_database_and_export() {
        let dir = temp_dir("absences");
        let mut half = Day::new(date(16));
        half.add_period(h(8, 0), h(12, 0));
        half.absence = Some(Absence::new(AbsenceKind::Vacation, true));
        // Ein Tag nur mit Abwesenheit, ohne jede erfasste Zeit.
        let mut off = Day::new(date(18));
        off.absence = Some(Absence::new(AbsenceKind::TimeOff, false));
        let days = vec![half, off];
        let mut db = Db::open_in(&dir).unwrap();
        db.save_days(&days, &[], now()).unwrap();
        assert_eq!(db.load().unwrap(), days);
        // Abwesenheit wieder entfernen: Der Tag ohne Zeiten verschwindet ganz.
        db.edit_day(date(18), now(), |d| d.absence = None).unwrap();
        assert_eq!(db.load().unwrap(), days[..1]);
        // Die Schema-Version bleibt – ältere Versionen öffnen die Datenbank weiter.
        let version: i32 = db.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Markdown: Die Abwesenheit steht bei den Korrekturen und kommt beim Einlesen zurück.
        let evening = date(18).and_hms_opt(18, 0, 0).unwrap();
        let md = export_markdown(&days, date(16), date(22), evening, &st());
        assert!(md.contains("| Mo, 16.11.2026 | Abwesenheit | – | – | Urlaub (halber Tag) |"), "{md}");
        assert!(md.contains("| Mi, 18.11.2026 | Abwesenheit | – | – | Zeitausgleich |"), "{md}");
        assert_eq!(parse_file(&md), days);
        // Halbes Soll am Montag, volles am Dienstag ohne Eintrag und am Mittwoch:
        // 4:00 − (3:54 + 7:48 + 7:48).
        assert!(md.contains("| Di, 17.11.2026 | – | – | 00:00:00 | 00:00:00 | −7:48 h |"), "{md}");
        assert!(md.contains("| **Summe: 1 Arbeitstag** | | | **04:00:00** | **00:00:00** | **−15:30 h** |"), "{md}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_show_actual_bounds_and_only_credit_work_in_frame() {
        let mut day = Day::new(date(16));
        day.add_period(h(6, 30), h(8, 0));
        let mut early = Day::new(date(17));
        early.add_period(h(5, 0), h(6, 0));
        let days = [day, early];
        let report = Report::new(&days, date(16), date(17), date(17), &st());
        let csv = export_csv(&report);
        assert!(csv.contains(";06:30;08:00;1:00;"), "{csv}");
        assert!(csv.contains(";05:00;06:00;0:00;"), "{csv}");
        let md = export_markdown(&days, date(16), date(17), now(), &st());
        assert!(md.contains("| 06:30:00 | 08:00:00 | 01:00:00 |"), "{md}");
        assert!(md.contains("| 05:00:00 | 06:00:00 | 00:00:00 |"), "{md}");
    }

    #[test]
    fn csv_has_one_row_per_day() {
        // Mo 16.11.: 08:00–12:00 und 12:45–17:30 mit manueller Pause; Sa 21.11.: 1 Std.
        let mut mon = Day::new(date(16));
        mon.add_period(h(8, 0), h(12, 0));
        mon.add_period(h(12, 45), h(17, 30));
        mon.add_break(h(15, 0), h(15, 15));
        let mut sat = Day::new(date(21));
        sat.add_period(h(10, 0), h(11, 0));
        let days = vec![mon, sat];
        // Stand Dienstag: Der Dienstag zählt erst mit Arbeitszeit.
        let report = Report::new(&days, date(16), date(22), date(17), &st());
        assert_eq!(report.totals(), (h(8, 30) + h(1, 0), h(1, 0), h(7, 48), 2));
        let csv = export_csv(&report);
        let lines: Vec<&str> = csv.trim_start_matches('\u{feff}').split("\r\n").collect();
        assert!(csv.starts_with('\u{feff}'), "BOM für Excel");
        assert_eq!(
            lines[0],
            "Datum;Wochentag;Beginn;Ende;Arbeitszeit;Arbeitszeit (Std.);Pausen;Soll;Saldo;Abwesenheit;Korrigiert;Hinweise"
        );
        assert_eq!(lines[1], "16.11.2026;Mo;08:00;17:30;8:30;8,50;1:00;7:48;+0:42;;ja;");
        // Arbeit am Wochenende zählt nicht im Saldo: Das Feld bleibt leer.
        assert_eq!(lines[2], "21.11.2026;Sa;10:00;11:00;1:00;1,00;0:00;0:00;;;nein;Arbeit am Wochenende – zählt nicht im Saldo");
        assert_eq!(report.balance(), h(0, 42));
        // Mit dem Schalter im Stand als Mehrarbeit.
        let counted = st().with_rules(rules::WorkRules { free_days_count: true, ..rules::WorkRules::DEFAULT });
        let report_counted = Report::new(&days, date(16), date(22), date(17), &counted);
        assert_eq!(report_counted.balance(), h(1, 42));
        let csv_counted = export_csv(&report_counted);
        assert!(
            csv_counted.contains("21.11.2026;Sa;10:00;11:00;1:00;1,00;0:00;0:00;+1:00;;nein;Arbeit am Wochenende – zählt ohne Soll als Mehrarbeit"),
            "{csv_counted}"
        );
        assert_eq!(lines.len(), 4, "Zeilenende nach der letzten Zeile");
        // Eine Woche später: Di bis Fr ohne Eintrag stehen mit ihrem Soll dazwischen.
        let later = Report::new(&days, date(16), date(22), date(30), &st());
        assert_eq!(later.totals(), (h(9, 30), h(1, 0), 5 * h(7, 48), 2));
        let lines: Vec<String> = export_csv(&later).split("\r\n").map(str::to_string).collect();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[2], "17.11.2026;Di;;;0:00;0,00;0:00;7:48;-7:48;;nein;");
        assert!(lines[6].starts_with("21.11.2026;Sa;10:00"));
        // Zeitausgleich ohne Arbeitszeit: keine Uhrzeiten, das volle Soll als Minus.
        let mut off = Day::new(date(18));
        off.absence = Some(Absence::new(AbsenceKind::TimeOff, false));
        let csv = export_csv(&Report::new(&[off], date(16), date(22), date(18), &st()));
        assert!(csv.contains("18.11.2026;Mi;;;0:00;0,00;0:00;7:48;-7:48;Zeitausgleich;ja;\r\n"), "{csv}");
        // Ein Hinweis mit Semikolon wird in Anführungszeichen gesetzt.
        let quoted = Report { days: vec![ReportDay { warnings: vec!["a; b \"c\"".to_string()], ..report.days[0].clone() }], ..report };
        assert!(export_csv(&quoted).contains(";ja;\"a; b \"\"c\"\"\"\r\n"), "{}", export_csv(&quoted));
    }

    #[test]
    fn export_formats_by_name() {
        assert_eq!(ExportFormat::from_name("CSV"), Some(ExportFormat::Csv));
        assert_eq!(ExportFormat::from_name("markdown"), Some(ExportFormat::Markdown));
        assert_eq!(ExportFormat::from_path("/tmp/zeiten.PDF"), Some(ExportFormat::Pdf));
        assert_eq!(ExportFormat::from_path("zeiten"), None);
        assert_eq!(export_file_name(date(1), date(30), ExportFormat::Csv), "tagwerk-2026-11-01_2026-11-30.csv");
        for f in ExportFormat::ALL {
            assert_eq!(ExportFormat::from_name(f.extension()), Some(f));
        }
    }

    #[test]
    fn default_range_is_28_days() {
        let (from, to) = default_export_range(date(17));
        assert_eq!((from, to), (NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(), date(17)));
        assert_eq!(export_file_name(from, to, ExportFormat::Markdown), "tagwerk-2026-10-21_2026-11-17.md");
    }

    #[test]
    fn legacy_file_becomes_periods() {
        let md = "| Datum | Erster Login | Letzter Logout | Arbeitszeit | Pausenzeit |\n\
                  |---|---|---|---|---|\n\
                  | Mo, 09.11.2026 | 08:00:00 | 17:00:00 | 08:00:00 | 01:00:00 |\n\
                  | Di, 10.11.2026 | 08:00:00 | 12:00:00 | 04:00:00 | 00:00:00 |\n";
        let days = parse_file(md);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].periods, vec![Span::new(h(8, 0), h(12, 0)), Span::new(h(13, 0), h(17, 0))]);
        assert_eq!(days[1].periods, vec![Span::new(h(8, 0), h(12, 0))]);
        let r = days[0].record(&st()).unwrap();
        assert_eq!((r.work_secs, r.pause_secs()), (h(8, 0), h(1, 0)));
        // nach Export und erneutem Einlesen bleiben die Werte gleich
        assert_eq!(parse_file(&export_markdown(&days, date(1), date(30), now(), &st())), days);
    }

    #[test]
    fn daily_backup_keeps_last_15() {
        let dir = temp_dir("backup");
        let mut db = Db::open_in(&dir).unwrap();
        let start = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        for i in 0..20 {
            let day = start + Duration::days(i);
            let mut d = Day::new(day);
            d.add_period(h(8, 0), h(9, 0));
            let t = day.and_hms_opt(12, 0, 0).unwrap();
            db.save_days(&[d.clone()], &[], t).unwrap();
            db.save_days(&[d], &[], t).unwrap(); // zweites Speichern am selben Tag: kein neues Backup
        }
        let bdir = db.backup_dir();
        // Erstes Speichern (leere DB) erzeugt kein Backup: 19 Tage, davon 15 übrig.
        assert_eq!(fs::read_dir(&bdir).unwrap().count(), MAX_BACKUPS);
        assert!(bdir.join("tagwerk-2026-10-20.db").exists());
        assert!(!bdir.join("tagwerk-2026-10-05.db").exists());
        // Ein Backup ist eine vollständige Datenbank mit dem Stand vor der Änderung.
        let backup = Connection::open(bdir.join("tagwerk-2026-10-20.db")).unwrap();
        let n: i64 = backup.query_row("SELECT count(*) FROM periods", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 19);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_database_and_its_backups() {
        let dir = temp_dir("encrypted");
        let mut d = Day::new(date(16));
        d.add_period(h(8, 0), h(12, 0));
        Db::open_in(&dir).unwrap().save_days(&[d], &[], now() - Duration::days(1)).unwrap();
        let key = crypt::Key::generate().unwrap();
        crypt::convert_dir(&dir, None, Some(&key)).unwrap();
        // Ohne bekannten Schlüssel nicht zu öffnen …
        let err = Db::open_with(&dir, None).err().expect("verschlüsselt");
        assert_eq!(err.downcast_ref::<crypt::KeyError>(), Some(&crypt::KeyError::Missing));
        // … mit ihm wie gewohnt; der Prozess merkt ihn sich (an Stelle des Schlüsselbunds).
        crypt::remember(&dir, &key);
        let mut db = Db::open_in(&dir).unwrap();
        assert_eq!(db.load().unwrap().len(), 1);
        let mut d = Day::new(date(17));
        d.add_period(h(9, 0), h(10, 0));
        db.save_days(&[d], &[], now()).unwrap();
        assert_eq!(Db::open_in(&dir).unwrap().load().unwrap().len(), 2);
        // Das tägliche Backup ist mit demselben Schlüssel verschlüsselt.
        let backup = db.backup_dir().join("tagwerk-2026-11-17.db");
        assert!(crypt::is_encrypted(&backup).unwrap());
        assert!(crypt::key_fits(&backup, &key));
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_day_counting_survives_database_and_export() {
        let dir = temp_dir("counting");
        // Samstag nicht gezählt, Sonntag gezählt.
        let mut sat = Day::new(date(21));
        sat.add_period(h(10, 0), h(12, 0));
        sat.free_day = Some(FreeDay::Uncounted);
        let mut sun = Day::new(date(22));
        sun.add_period(h(9, 0), h(10, 0));
        sun.free_day = Some(FreeDay::Counted);
        let days = vec![sat, sun];
        let mut db = Db::open_in(&dir).unwrap();
        db.save_days(&days, &[], now()).unwrap();
        assert_eq!(db.load().unwrap(), days);
        // Die Schema-Version bleibt – ältere Versionen öffnen die Datenbank weiter.
        let version: i32 = db.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // Einträge löschen löscht auch die Entscheidung.
        db.edit_day(date(22), now(), |d| *d = Day::new(date(22))).unwrap();
        assert_eq!(db.load().unwrap(), days[..1]);

        let evening = date(22).and_hms_opt(18, 0, 0).unwrap();
        let md = export_markdown(&days, date(16), date(22), evening, &st());
        assert!(md.contains("| Sa, 21.11.2026 | Erfassung | – | – | freier Tag, nicht gezählt |"), "{md}");
        assert!(md.contains("| So, 22.11.2026 | Erfassung | – | – | freier Tag, gezählt |"), "{md}");
        assert_eq!(parse_file(&md), days);
        // Nur der Sonntag zählt.
        assert!(md.contains("| So, 22.11.2026 | 09:00:00 | 10:00:00 | 01:00:00 |"), "{md}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_and_csv_name_the_same_balance() {
        // 08:00:10–16:48:00 Uhr: sekundengenau 8:47:50, angezeigt 8:48 Std. – Saldo +1:00.
        let mut mon = Day::new(date(16));
        mon.add_period(h(8, 0) + 10, h(16, 48));
        let mut tue = Day::new(date(17));
        tue.add_period(h(8, 0) + 20, h(15, 0));
        let days = vec![mon, tue];
        let later = date(23).and_hms_opt(10, 0, 0).unwrap();
        let md = export_markdown(&days, date(16), date(17), later, &st());
        assert!(md.contains("| Mo, 16.11.2026 | 08:00:10 | 16:48:00 | 08:47:50 | 00:00:00 | +1:00 h |"), "{md}");
        assert!(md.contains("| Di, 17.11.2026 | 08:00:20 | 15:00:00 | 06:59:40 | 00:00:00 | −0:48 h |"), "{md}");
        // Die Summe ist die Summe der Zeilen.
        assert!(md.contains("| **Summe: 2 Arbeitstage** | | | **15:47:30** | **00:00:00** | **+0:12 h** |"), "{md}");
        let report = Report::new(&days, date(16), date(17), date(23), &st());
        let csv = export_csv(&report);
        assert!(csv.contains("16.11.2026;Mo;08:00;16:48;8:48;8,80;0:00;7:48;+1:00;"), "{csv}");
        assert!(csv.contains("17.11.2026;Di;08:00;15:00;7:00;7,00;0:00;7:48;-0:48;"), "{csv}");
        assert_eq!(report.balance(), h(0, 12));
        // Fußzeile zum Soll: mit dem laufenden Tag im Zeitraum sagt sie, wie er zählt.
        assert_eq!(
            target_note(&st(), date(16), date(22), date(23)),
            "39 Std./Woche, Mo–Fr; Arbeitstage bis gestern auch ohne Eintrag"
        );
        assert!(target_note(&st(), date(16), date(22), date(17)).ends_with("heute nur das schon Erarbeitete"));
    }

    #[test]
    fn stale_free_day_marks_are_dropped_on_load() {
        let dir = temp_dir("stale-marks");
        let mut db = Db::open_in(&dir).unwrap();
        // Vier-Tage-Woche ohne Freitag: Am Freitag wurde erfasst, aber nicht gezählt; am
        // Freitag davor steht nur die Entscheidung.
        let four = st().with_rules(rules::WorkRules { workdays: 0b0_1111, ..rules::WorkRules::DEFAULT });
        db.save_settings(&four, date(23)).unwrap();
        let mut fri = Day::new(date(20));
        fri.add_period(h(8, 0), h(16, 0));
        fri.free_day = Some(FreeDay::Uncounted);
        let mut mark_only = Day::new(date(13));
        mark_only.free_day = Some(FreeDay::Stopped);
        let mut sat = Day::new(date(21));
        sat.add_period(h(10, 0), h(11, 0));
        sat.free_day = Some(FreeDay::Uncounted);
        let days = vec![mark_only, fri.clone(), sat.clone()];
        db.save_days(&days, &[], now()).unwrap();
        assert_eq!(db.load().unwrap(), days);
        assert_eq!(days[1].record(&four).unwrap().work_secs, 0);
        // Der Stand wird rückwirkend Mo–Fr: Der Freitag hat ein Soll – und seine Zeit zählt.
        db.save_settings(&st(), date(23)).unwrap();
        let loaded = db.load().unwrap();
        fri.free_day = None;
        assert_eq!(loaded, vec![fri.clone(), sat.clone()], "Samstag bleibt, der leere Freitag entfällt");
        assert_eq!(loaded[0].record(&st()).unwrap().work_secs, h(8, 0));
        assert_eq!(db.load_range(date(20), date(20)).unwrap(), vec![fri]);
        // Zurück zur Vier-Tage-Woche: Die Markierung ist noch da.
        db.save_settings(&four, date(23)).unwrap();
        assert_eq!(db.load().unwrap(), days);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_skips_what_the_window_would_refuse() {
        let noon = date(18).and_hms_opt(12, 0, 0).unwrap();
        let mut fine = Day::new(date(16));
        fine.add_period(h(8, 0), h(16, 0));
        fine.breaks.push(Break { from: h(12, 0), to: h(12, 0) }); // ohne Dauer: entfällt
        let mut reversed = Day::new(date(17));
        reversed.add_period(h(8, 0), h(16, 0));
        reversed.start = Some(h(18, 0));
        reversed.end = Some(h(12, 0));
        let mut later_today = Day::new(date(18));
        later_today.add_period(h(8, 0), h(13, 0));
        let mut future = Day::new(date(19));
        future.add_work(h(9, 0), h(10, 0), "Meeting");
        let mut planned = Day::new(date(20));
        planned.absence = Some(Absence::new(AbsenceKind::Vacation, false));
        let mut locked = Day::new(date(13));
        locked.absence = Some(Absence::new(AbsenceKind::Sick, false));
        locked.add_period(h(8, 0), h(9, 0));
        let import = check_import(vec![locked, fine.clone(), reversed, later_today, future, planned.clone()], noon);
        fine.breaks.clear();
        assert_eq!(import.days, vec![fine, planned], "geplante Abwesenheit geht, Zeiten in der Zukunft nicht");
        let why: Vec<(u32, &str)> = import.skipped.iter().map(|(d, w)| (chrono::Datelike::day(d), w.as_str())).collect();
        assert_eq!(
            why,
            [
                (13, "ganztägige Abwesenheit neben anderen Einträgen"),
                (17, "Arbeitsbeginn nicht vor dem Feierabend"),
                (18, "Zeiten nach der jetzigen Uhrzeit"),
                (19, "Zeiten in der Zukunft"),
            ]
        );
        assert_eq!(
            import.skipped_text(),
            "Übersprungen: 13.11.2026 (ganztägige Abwesenheit neben anderen Einträgen), 17.11.2026 (Arbeitsbeginn \
             nicht vor dem Feierabend), 18.11.2026 (Zeiten nach der jetzigen Uhrzeit), und 1 weitere."
        );
        // Ein eigener Export kommt unverändert durch.
        let days = sample_days();
        let md = export_markdown(&days, date(16), date(17), now(), &st());
        assert_eq!(check_import(parse_file(&md), now()), Import { days, skipped: Vec::new() });
    }

    #[test]
    fn consistency_rapid_imports_preserve_distinct_backups() {
        let dir = temp_dir("rapid-import");
        let mut db = Db::open_in(&dir).unwrap();
        let days = sample_days();
        db.import_days(&days, now()).unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..MAX_BACKUPS + 3 {
            let path = db.import_days(&days, now()).unwrap().unwrap();
            assert!(path.exists());
            assert!(seen.insert(path));
        }
        assert_eq!(db.load().unwrap(), days);
        drop(db);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn import_backs_up_the_state_before() {
        let dir = temp_dir("import-backup");
        let mut db = Db::open_in(&dir).unwrap();
        // Leere Datenbank: nichts zu sichern.
        assert_eq!(db.import_days(&sample_days()[..1], now()).unwrap(), None);
        let later = now() + Duration::seconds(90);
        let backup = db.import_days(&sample_days()[1..], later).unwrap().expect("Sicherung");
        assert_eq!(backup.file_name().unwrap().to_str().unwrap(), "tagwerk-2026-11-17-vor-import-100130.db");
        assert!(backup.exists());
        assert_eq!(db.load().unwrap(), sample_days());
        let _ = fs::remove_dir_all(&dir);
    }
}

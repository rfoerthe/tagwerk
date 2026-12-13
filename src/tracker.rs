//! Zeiterfassungs-Logik: automatische Perioden starten/stoppen, manuelle Entscheidungen
//! (Arbeit unterbrechen, Arbeitsbeginn, Feierabend) eintragen und alles auf Tage verteilen.
//!
//! Pausen entstehen durch Sperren des Macs oder über „Arbeit unterbrechen“. Eine Unterbrechung, die
//! mindestens so lange dauert wie die eingestellte Mindestpause, ist eine Pause; kürzere
//! zählen zur Arbeitszeit. Eine Pause über „Arbeit unterbrechen“ endet mit „Weiter arbeiten“ oder
//! beim nächsten Entsperren bzw. Aufwachen des Macs.
//!
//! „Ohne Mac weiterarbeiten“ (Meeting, Telefonat …) zählt die Zeit bis zum nächsten Entsperren
//! bzw. bis „Zurück am Mac“ als Arbeit ohne Mac – auch wenn der Mac dazwischen gesperrt ist.
//! Mit dem Feierabend endet es. Wählt bis Mitternacht niemand „Zurück am Mac“, war es
//! vergessen: Dann endet die Arbeit ohne Mac mit dem Arbeitszeitrahmen (danach zählte sie
//! ohnehin nicht), und [`Tracker::forgotten`] merkt sie sich für eine Mitteilung – das wahre
//! Ende kennt nur der Benutzer.
//!
//! Nach dem Feierabend wird weiter aufgezeichnet, aber nichts mehr gezählt
//! ([`Day::unframed_spans`] endet dort): Wer ihn zurücknimmt, bekommt die Zeit dazwischen
//! zurück.
//!
//! An freien Tagen (Samstag, Sonntag, abgewählte Arbeitstage) wird erfasst, aber nicht gezählt,
//! wenn das eingestellt ist: Beim ersten Entsperren bekommt der Tag die Markierung
//! [`FreeDay::Uncounted`] – bis „Heute erfassen“ die Zeit zählen lässt (erst dann bietet das
//! Menü Arbeitsbeginn, Arbeit unterbrechen, Ohne Mac weiterarbeiten und Feierabend an). Löscht man im Fenster „Aufzeichnungen“ alle
//! Einträge des Tages, bleibt die Erfassung für heute aus ([`FreeDay::Stopped`]) – auch nach
//! „Heute erfassen“ –, bis es wieder gewählt ist.
//!
//! An einem Tag mit ganztägiger Abwesenheit (Urlaub, Sonderurlaub, Krank, Feiertag, Zeitausgleich) wird
//! nichts erfasst, und die manuellen Entscheidungen greifen nicht – bis die Abwesenheit im
//! Fenster „Aufzeichnungen“ wieder auf „Keine“ steht.

use crate::day::{self, Absence, Activity, Day, FreeDay, Mode, Span, WorkBlock, DAY_END};
use crate::rules::{self, Settings, Warning};
use crate::store::{self, Status};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime};

/// Warum gerade nicht automatisch erfasst wird.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    Startup,
    /// Beenden der App, Feierabend o. Ä. (überschreibt keinen anderen Grund).
    Manual,
    /// Der Benutzer hat „Arbeit unterbrechen“ gewählt.
    Break,
    Locked,
    Sleep,
    SessionInactive,
    /// Der Benutzer arbeitet ohne Mac weiter (zählt als Arbeitszeit).
    Away,
    /// Der Mac ist entsperrt, aber seit längerer Zeit ohne Eingabe (Inaktivitätserkennung).
    Idle,
}

pub struct Tracker {
    pub days: Vec<Day>,
    /// Stand der Datenbank nach dem letzten Laden/Speichern (um nur Änderungen zu schreiben).
    saved: Vec<Day>,
    /// Beginn der laufenden automatischen Periode.
    pub running_since: Option<NaiveDateTime>,
    pub paused_since: Option<NaiveDateTime>,
    pub pause_reason: PauseReason,
    /// Art der Arbeit ohne Mac (nur bei [`PauseReason::Away`]).
    pub away: Activity,
    /// Arbeit ohne Mac, die bis Mitternacht niemand beendet hat (Tag und Eintrag, wie er jetzt
    /// steht) – die Menüleiste meldet sie beim nächsten Entsperren und leert das Feld.
    pub forgotten: Option<(NaiveDate, WorkBlock)>,
    pub settings: Settings,
}

/// Warum Arbeitsbeginn oder Feierabend nicht übernommen wurde.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Der Arbeitsbeginn läge nicht vor dem Feierabend (um diese Uhrzeit).
    StartNotBeforeEnd(i64),
    /// Der Feierabend läge nicht nach dem manuellen Arbeitsbeginn (um diese Uhrzeit).
    EndNotAfterStart(i64),
    InBreak(day::Break),
}

impl Refused {
    /// Meldung für den Benutzer.
    pub fn text(self) -> String {
        match self {
            Refused::InBreak(b) => format!(
                "Die Zeit liegt in der Pause von {} bis {} Uhr. Bitte beginne nach der Pause oder beende die Arbeit davor.",
                day::fmt_clock(b.from), day::fmt_clock(b.to)
            ),
            Refused::StartNotBeforeEnd(end) => {
                format!("Der Arbeitsbeginn muss vor dem Feierabend um {} Uhr liegen.", day::fmt_clock(end))
            }
            Refused::EndNotAfterStart(start) => {
                format!("Der Feierabend muss nach dem Arbeitsbeginn um {} Uhr liegen.", day::fmt_clock(start))
            }
        }
    }
}

/// Kennzahlen für heute (inklusive laufender Periode).
pub struct TodayInfo {
    pub work_secs: i64,
    pub pause_secs: i64,
    /// Dauer für Erinnerungen einschließlich der Arbeit außerhalb des Rahmens.
    pub actual_secs: i64,
    /// Zu bearbeitende Grenze, auch wenn ein Telefonat davorliegt.
    pub start_bound: Option<i64>,
    /// Beginn der ersten tatsächlichen Tätigkeit.
    pub first_start: Option<i64>,
    /// Beginn wurde manuell festgelegt.
    pub start_manual: bool,
    /// Erstes automatisches Entsperren heute, auch außerhalb des Arbeitszeitrahmens (über
    /// Mitternacht gearbeitet: 00:00 Uhr) – ein Beginn danach lässt die Zeit davor entfallen.
    pub auto_first: Option<i64>,
    pub mode: Mode,
    /// Sollarbeitszeit heute.
    pub target_secs: i64,
    /// Saldo dieser Woche (Montag bis heute, siehe [`rules::balance`]).
    pub week_balance: i64,
    /// Stand des Zeitkontos (siehe [`rules::account`]).
    pub account: i64,
    /// Arbeit am Stück seit der letzten Pause von mindestens 15 Minuten.
    pub stretch_secs: i64,
    /// Hinweise zu Verstößen gegen die Regeln.
    pub warnings: Vec<Warning>,
}

fn secs(t: NaiveDateTime) -> i64 {
    day::secs_of(t.time())
}

/// Gemeinsame Prüfung für das Menü und die Korrekturen von heute. Erst die
/// laufende Pause berücksichtigen, dann den tatsächlich gespeicherten Wert prüfen.
pub fn closing_time(at: i64, pause: Option<i64>, start: Option<i64>) -> Result<i64, Refused> {
    let at = pause.map_or(at, |since| at.min(since));
    if let Some(start) = start.filter(|s| !day::bounds_in_order(Some(*s), Some(at))) {
        return Err(Refused::EndNotAfterStart(start));
    }
    Ok(at)
}

impl Tracker {
    pub fn new(days: Vec<Day>, settings: Settings) -> Self {
        let saved = days.clone();
        Self {
            days,
            saved,
            running_since: None,
            paused_since: None,
            pause_reason: PauseReason::Startup,
            away: Activity::Other,
            forgotten: None,
            settings,
        }
    }

    /// Liegt `now` im Arbeitszeitrahmen? Außerhalb wird nichts gezählt.
    pub fn in_frame(&self, now: NaiveDateTime) -> bool {
        self.settings.rules(now.date()).in_frame(secs(now))
    }

    pub fn is_running(&self) -> bool {
        self.running_since.is_some()
    }

    /// Pause über „Arbeit unterbrechen“ (endet nicht von selbst, nur durch „Weiter arbeiten“ oder
    /// Entsperren/Aufwachen).
    pub fn on_break(&self) -> bool {
        self.running_since.is_none() && self.pause_reason == PauseReason::Break
    }

    /// „Arbeit unterbrechen“: laufende Erfassung anhalten.
    pub fn take_break(&mut self, now: NaiveDateTime) -> bool {
        self.running_since.is_some() && self.stop(now, PauseReason::Break)
    }

    /// Nach dem App-Start oder dem Widerrufen von „Alle Einträge löschen“.
    /// Eine ältere Statusdatei darf einen geleerten freien Tag nicht reaktivieren.
    pub fn resume_activity(&mut self, status: Option<Status>, now: NaiveDateTime, locked: bool) {
        let today = |since: NaiveDateTime| since <= now && since.date() == now.date();
        if self.free_day(now.date()) != Some(FreeDay::Stopped)
            && self.absent(now.date()).is_none()
            && self.mode(now) == Mode::Auto
        {
            match status {
                Some(Status::Away(since, activity)) if today(since) => {
                    let since = self.day(now.date()).map_or(since, |day| day.away_start(since, now, activity.note()));
                    self.restore_away(since, activity);
                    return;
                }
                Some(Status::Break(since)) if today(since) && !locked => {
                    self.restore_break(since);
                    return;
                }
                _ => {}
            }
        }
        if locked || !self.start(now) {
            self.pause_reason = if locked { PauseReason::Locked } else { PauseReason::Manual };
            self.paused_since = Some(now);
        }
    }

    /// Eine Pause über „Arbeit unterbrechen“ fortsetzen, die vor einem Neustart der App begonnen hat.
    fn restore_break(&mut self, since: NaiveDateTime) {
        self.running_since = None;
        self.paused_since = Some(since);
        self.pause_reason = PauseReason::Break;
    }

    /// Angehalten, weil am entsperrten Mac länger nichts eingegeben wurde?
    pub fn on_idle(&self) -> bool {
        self.running_since.is_none() && self.pause_reason == PauseReason::Idle
    }

    /// Inaktivität: Die Erfassung endet rückwirkend bei der letzten Eingabe `last_input`
    /// (frühestens am Beginn der laufenden Periode) – wie eine Sperre ab diesem Zeitpunkt.
    /// Erst ab der Mindestpause wird daraus eine Pause.
    pub fn go_idle(&mut self, last_input: NaiveDateTime) -> bool {
        let Some(since) = self.running_since else { return false };
        self.stop(last_input.max(since), PauseReason::Idle)
    }

    /// Seit wann der Mac gesperrt war bzw. geschlafen hat (`None`, wenn die Erfassung läuft
    /// oder aus einem anderen Grund angehalten ist) – für die Nachfrage beim Entsperren.
    pub fn locked_since(&self) -> Option<NaiveDateTime> {
        let locked = matches!(self.pause_reason, PauseReason::Locked | PauseReason::Sleep | PauseReason::SessionInactive);
        (self.running_since.is_none() && locked).then_some(self.paused_since).flatten()
    }

    /// Arbeitet der Benutzer gerade ohne Mac weiter (Meeting, Telefonat …)?
    pub fn on_away(&self) -> bool {
        self.running_since.is_none() && self.pause_reason == PauseReason::Away
    }

    /// „Ohne Mac weiterarbeiten“: Ab jetzt zählt die Zeit als Arbeit ohne Mac, auch wenn der Mac
    /// gesperrt wird – bis zum nächsten Entsperren bzw. Aufwachen oder „Zurück am Mac“.
    pub fn go_away(&mut self, now: NaiveDateTime, activity: Activity) -> bool {
        if self.on_away() || matches!(self.mode(now), Mode::Closed(_)) || self.absent(now.date()).is_some() {
            return false;
        }
        if let Some(since) = self.running_since.take() {
            Self::commit(&mut self.days, since, now);
        }
        self.paused_since = Some(now);
        self.pause_reason = PauseReason::Away;
        self.away = activity;
        true
    }

    /// „Ohne Mac weiterarbeiten“ fortsetzen, das vor einem Neustart der App begonnen hat.
    fn restore_away(&mut self, since: NaiveDateTime, activity: Activity) {
        self.running_since = None;
        self.paused_since = Some(since);
        self.pause_reason = PauseReason::Away;
        self.away = activity;
    }

    /// Arbeit ohne Mac bis `until` eintragen und beenden (die Erfassung startet der Aufrufer).
    pub fn end_away(&mut self, until: NaiveDateTime) {
        if !self.on_away() {
            return;
        }
        if let Some(since) = self.paused_since {
            let until = until.max(since);
            // Zwischendurch gespeichert wurde die laufende Arbeit ohne Mac bis „jetzt“; endet sie
            // früher (z. B. zum Feierabend), entfällt der Rest.
            if until.date() == since.date() {
                if let Some(d) = self.days.iter_mut().find(|d| d.date == until.date()) {
                    d.cut_work(secs(until), DAY_END);
                }
            }
            Self::commit_work(&mut self.days, since, until, self.away.note());
        }
        self.paused_since = Some(until);
        self.pause_reason = PauseReason::Manual;
    }

    /// Ganztägige Abwesenheit am Tag `date` (siehe [`Day::locks_entries`]): Dann wird nichts
    /// erfasst und nichts von Hand eingetragen.
    pub fn absent(&self, date: NaiveDate) -> Option<Absence> {
        self.day(date).filter(|d| d.locks_entries()).and_then(|d| d.absence)
    }

    /// Zustand für die Statusdatei und die Anzeige.
    pub fn status(&self, now: NaiveDateTime) -> Status {
        if self.absent(now.date()).is_some() {
            return Status::Absent;
        }
        match self.mode(now) {
            Mode::Closed(_) => Status::Closed,
            Mode::Auto => match self.paused_since {
                Some(since) if self.on_away() => Status::Away(since, self.away),
                Some(since) if self.on_break() => Status::Break(since),
                _ if self.counting(now.date()) == Some(false) => Status::FreeDay,
                _ if !self.in_frame(now) && self.is_running() => Status::OutsideRunning,
                _ if !self.in_frame(now) => Status::Outside,
                _ if self.is_running() => Status::Running,
                _ => Status::Paused,
            },
        }
    }

    /// Was am freien Tag `date` für die automatische Erfassung gilt (siehe [`Day::free_day`]).
    /// `None`: Der Tag ist kein freier Tag, oder es wurde dort noch nichts erfasst.
    pub fn free_day(&self, date: NaiveDate) -> Option<FreeDay> {
        self.day(date).and_then(|d| d.free_day)
    }

    /// Zählt die automatische Erfassung am freien Tag `date`? `None` wie bei
    /// [`Tracker::free_day`].
    pub fn counting(&self, date: NaiveDate) -> Option<bool> {
        self.free_day(date).map(FreeDay::counts)
    }

    /// „Heute erfassen“ an- oder ausschalten: Die automatisch erfasste Zeit des Tages zählt
    /// (rückwirkend ab dem ersten Entsperren) bzw. zählt nicht mehr. Nach dem Löschen aller
    /// Einträge ([`FreeDay::Stopped`]) erfasst der Aufrufer danach wieder.
    pub fn set_counting(&mut self, date: NaiveDate, on: bool) -> bool {
        let state = if on { FreeDay::Counted } else { FreeDay::Uncounted };
        if self.absent(date).is_some() || self.free_day(date) == Some(state) {
            return false;
        }
        self.day_mut(date).free_day = Some(state);
        true
    }

    /// Erstes Erfassen an einem freien Tag: Die Zeit zählt erst nach „Heute erfassen“.
    fn mark_free_day(&mut self, date: NaiveDate) {
        if !self.settings.auto_counts_on(date) && self.free_day(date).is_none() {
            self.day_mut(date).free_day = Some(FreeDay::Uncounted);
        }
    }

    fn day(&self, date: NaiveDate) -> Option<&Day> {
        self.days.iter().find(|d| d.date == date)
    }

    fn day_mut(&mut self, date: NaiveDate) -> &mut Day {
        day::day_mut(&mut self.days, date)
    }

    fn cleanup(&mut self) {
        self.days.retain(|d| !d.is_empty());
    }

    /// Modus von heute (Feierabend oder automatisch).
    pub fn mode(&self, now: NaiveDateTime) -> Mode {
        self.day(now.date()).map(Day::mode).unwrap_or(Mode::Auto)
    }

    /// Automatische Erfassung starten. An einem ganztägigen Abwesenheitstag passiert nichts.
    /// Nach Feierabend wird weiter aufgezeichnet – gezählt wird davon nichts, solange er
    /// steht. Beendet „Ohne Mac weiterarbeiten“ (die Zeit bis jetzt zählt als Arbeit ohne Mac).
    pub fn start(&mut self, now: NaiveDateTime) -> bool {
        if self.running_since.is_some()
            || self.absent(now.date()).is_some()
            || self.free_day(now.date()) == Some(FreeDay::Stopped)
        {
            return false;
        }
        self.end_away(now);
        self.mark_free_day(now.date());
        self.running_since = Some(now);
        self.paused_since = None;
        true
    }

    pub fn stop(&mut self, now: NaiveDateTime, reason: PauseReason) -> bool {
        let Some(since) = self.running_since.take() else {
            // Ohne Mac weiterarbeiten: Sperren, Ruhezustand oder Beenden der App ändern nichts.
            if self.on_away() {
                return false;
            }
            // schon pausiert: nur den Grund ggf. präzisieren
            if reason != PauseReason::Manual {
                self.pause_reason = reason;
            }
            return false;
        };
        Self::commit(&mut self.days, since, now);
        self.paused_since = Some(now);
        self.pause_reason = reason;
        true
    }

    /// Tageswechsel: laufende Periode an Mitternacht teilen.
    /// Gibt `true` zurück, wenn sich etwas geändert hat (dann speichern).
    pub fn roll_over(&mut self, now: NaiveDateTime) -> bool {
        let mut changed = false;
        if let Some(since) = self.running_since {
            if now.date() > since.date() {
                let midnight = now.date().and_hms_opt(0, 0, 0).unwrap();
                Self::commit(&mut self.days, since, midnight);
                self.running_since = Some(midnight);
                // Heute ganztägig abwesend: ab Mitternacht wird nichts erfasst.
                if self.absent(now.date()).is_some() {
                    self.running_since = None;
                    self.paused_since = Some(midnight);
                    self.pause_reason = PauseReason::Manual;
                } else {
                    self.mark_free_day(now.date());
                }
                changed = true;
            }
        }
        if let (true, Some(since)) = (self.on_away(), self.paused_since) {
            if now.date() > since.date() {
                // Bis Mitternacht hat niemand „Zurück am Mac“ gewählt: vergessen. Die Arbeit ohne
                // Mac endet mit dem Arbeitszeitrahmen – danach zählte sie ohnehin nicht, stünde
                // aber als Arbeit bis Mitternacht im Tag (und verkürzte die Ruhezeit). Begann
                // sie erst nach dem Rahmen, entfällt sie ganz.
                let start = since.date().and_hms_opt(0, 0, 0).unwrap();
                let frame_to = self.settings.rules(since.date()).frame_to;
                let until = since.max(start + Duration::seconds(frame_to));
                let note = self.away.note().to_string();
                self.end_away(until);
                if until > since {
                    let to = if until.date() > since.date() { DAY_END } else { secs(until) };
                    self.forgotten = Some((since.date(), WorkBlock { from: secs(since), to, note }));
                }
                // Danach wird erst nach dem Entsperren wieder erfasst.
                self.paused_since = Some(start + Duration::days(1));
                changed = true;
            }
        }
        changed
    }

    /// Alle Tage inklusive der laufenden Periode bzw. der laufenden Arbeit ohne Mac bis `now`
    /// (für Anzeige und Speichern).
    pub fn snapshot(&self, now: NaiveDateTime) -> Vec<Day> {
        let mut days = self.days.clone();
        if let Some(since) = self.running_since {
            Self::commit(&mut days, since, now);
        }
        if let (true, Some(since)) = (self.on_away(), self.paused_since) {
            Self::commit_work(&mut days, since, now, self.away.note());
        }
        days
    }

    /// Pausen von heute (Lücken zwischen den Arbeitsabschnitten).
    pub fn pauses_today(&self, now: NaiveDateTime) -> Vec<Span> {
        let snap = self.snapshot(now);
        snap.iter().find(|d| d.date == now.date()).map(|d| d.pauses(&self.settings)).unwrap_or_default()
    }

    /// Arbeit ohne Mac nachtragen (z. B. eine Pause als Arbeitszeit zählen).
    pub fn add_work(&mut self, date: NaiveDate, from: i64, to: i64, note: &str) {
        if self.absent(date).is_some() {
            return;
        }
        self.day_mut(date).add_work(from, to, note);
        self.cleanup();
    }

    /// Arbeit ohne Mac von `from` bis `to` löschen – die Zeit zählt wieder wie erfasst (eine
    /// Sperre ab der Mindestpause wird wieder zur Pause). Liegt darin die gerade laufende
    /// Arbeit ohne Mac, endet sie ohne Eintrag; dann liefert die Funktion `true`, und der
    /// Aufrufer startet ggf. die Erfassung.
    pub fn remove_work(&mut self, date: NaiveDate, from: i64, mut to: i64, now: NaiveDateTime) -> bool {
        if self.absent(date).is_some() {
            return false;
        }
        let away = self.on_away()
            && self.paused_since.is_some_and(|since| since.date() == date && (from..to).contains(&secs(since)));
        if away {
            // Zwischendurch gespeichert wurde die laufende Arbeit ohne Mac bis „jetzt“.
            if now.date() == date {
                to = to.max(secs(now));
            }
            self.pause_reason = PauseReason::Manual;
        }
        if let Some(d) = self.days.iter_mut().find(|d| d.date == date) {
            d.cut_work(from, to);
        }
        self.cleanup();
        away
    }

    /// Nach dem Wiederholen einer Löschung ist die Datenbank bereits korrigiert.
    /// Die laufende Tätigkeit beenden, ohne sie erneut einzutragen.
    pub fn discard_away(&mut self, now: NaiveDateTime, locked: bool) {
        if self.on_away() {
            self.pause_reason = PauseReason::Manual;
            self.paused_since = Some(now);
            if !locked {
                self.start(now);
            }
        }
    }

    pub fn today(&self, now: NaiveDateTime) -> TodayInfo {
        let snap = self.snapshot(now);
        let s = &self.settings;
        let date = now.date();
        let monday = date - Duration::days(date.weekday().num_days_from_monday() as i64);
        let (week_work, week_target) = rules::balance(&snap, monday, date, date, s);
        let mut info = TodayInfo {
            work_secs: 0,
            pause_secs: 0,
            actual_secs: 0,
            start_bound: None,
            first_start: None,
            start_manual: false,
            auto_first: None,
            mode: Mode::Auto,
            target_secs: s.daily_target(date),
            week_balance: week_work - week_target,
            account: rules::account(&snap, date, s),
            stretch_secs: 0,
            warnings: Vec::new(),
        };
        let Some(d) = snap.iter().find(|d| d.date == date) else { return info };
        // Mit Abwesenheit gilt deren Soll (halber Urlaubstag: die Hälfte).
        info.target_secs = s.day_target(date, d.absence);
        if let Some(rec) = d.record(s) {
            info.work_secs = rec.shown_work_secs;
            info.pause_secs = rec.shown_pause_secs;
            info.start_bound = d.edit_bounds(s).0;
            info.first_start = d.report_bounds(s).0;
        }
        let actual = d.actual_spans(s);
        info.actual_secs = actual.iter().map(Span::len).sum();
        info.stretch_secs = Day::current_stretch_secs(&actual);
        info.start_manual = d.start.is_some();
        info.auto_first = d.auto_bounds(s).map(|(first, _)| first);
        info.mode = d.mode();
        info.warnings = rules::day_warnings(&snap, date, s);
        info
    }

    /// Speichert nur die Tage, die sich seit dem letzten Laden/Speichern geändert haben,
    /// damit Korrekturen aus dem Fenster „Aufzeichnungen“ an anderen Tagen erhalten bleiben.
    pub fn save(&mut self, db: &mut store::Db, now: NaiveDateTime) -> store::Result<()> {
        let snap = self.snapshot(now);
        let (changed, removed) = Self::diff(&self.saved, &snap);
        db.save_days(&changed, &removed, now)?;
        self.saved = snap;
        Ok(())
    }

    /// Geänderte bzw. neue Tage und Tage, die es nicht mehr gibt.
    fn diff(old: &[Day], new: &[Day]) -> (Vec<Day>, Vec<NaiveDate>) {
        let changed = new
            .iter()
            .filter(|d| old.iter().find(|o| o.date == d.date) != Some(*d))
            .cloned()
            .collect();
        let removed = old
            .iter()
            .filter(|o| !new.iter().any(|d| d.date == o.date))
            .map(|o| o.date)
            .collect();
        (changed, removed)
    }

    // ---------- manuelle Entscheidungen (immer für heute) ----------

    /// Arbeitsbeginn festlegen (`None` = wieder das erste Entsperren verwenden).
    ///
    /// Arbeit ohne Mac vor dem neuen Beginn entfällt (die letzte Angabe gilt); zurück kommt,
    /// was entfallen ist. Läuft gerade Arbeit ohne Mac, zählt sie erst ab dem Beginn. Ein
    /// Beginn, der nicht vor dem Feierabend liegt, wird abgelehnt (siehe
    /// [`day::bounds_in_order`]).
    pub fn set_start(&mut self, now: NaiveDateTime, at: Option<i64>) -> Result<Vec<WorkBlock>, Refused> {
        if self.absent(now.date()).is_some() {
            return Ok(Vec::new());
        }
        let at = at.map(|a| a.min(secs(now)));
        let snapshot = self.snapshot(now);
        if let Some(d) = snapshot.iter().find(|d| d.date == now.date()) {
            if let Some(b) = at.and_then(|at| d.break_at_bound(at, true)) {
                return Err(Refused::InBreak(b));
            }
            let end = d.edit_bounds(&self.settings).1;
            if let Some(end) = end.filter(|end| !day::bounds_in_order(at, Some(*end))) {
                if d.end.is_some() || at != Some(secs(now)) || !(self.is_running() || self.on_away()) {
                    return Err(Refused::StartNotBeforeEnd(end));
                }
            }
        }
        if let (Some(at), true, Some(since)) = (at, self.on_away(), self.paused_since) {
            if since.date() == now.date() && secs(since) < at {
                // Auch den noch nicht abgeschlossenen Teil für den Kürzungshinweis berücksichtigen.
                Self::commit_work(&mut self.days, since, now, self.away.note());
                self.paused_since = Some(now.date().and_hms_opt(0, 0, 0).unwrap() + Duration::seconds(at));
            }
        }
        let cut = self.day_mut(now.date()).set_start(at);
        self.cleanup();
        Ok(cut)
    }

    /// Feierabend um `at` (höchstens jetzt). Arbeit ohne Mac danach entfällt (die letzte Angabe
    /// gilt); zurück kommt, was entfallen ist. Aufgezeichnet wird weiter, gezählt nicht mehr.
    ///
    /// Die Grenze gilt auch außerhalb des Arbeitszeitrahmens. Während einer
    /// Unterbrechung endet der Tag spätestens am Beginn der Unterbrechung.
    pub fn close_day(&mut self, now: NaiveDateTime, at: i64) -> Result<Vec<WorkBlock>, Refused> {
        if self.absent(now.date()).is_some() {
            return Ok(Vec::new());
        }
        let at = closing_time(
            at.clamp(0, secs(now)),
            self.status(now).break_start(now.date()),
            self.today(now).start_bound,
        )?;
        if let Some(b) = self.day(now.date()).and_then(|d| d.break_at_bound(at, false)) {
            return Err(Refused::InBreak(b));
        }
        if self.on_away() {
            let until = now.date().and_hms_opt(0, 0, 0).unwrap() + Duration::seconds(at);
            self.end_away(until);
        }
        if self.on_break() {
            self.pause_reason = PauseReason::Manual;
        }
        Ok(self.day_mut(now.date()).set_end(Some(at)))
    }

    /// Feierabend zurücknehmen. Die Erfassung startet der Aufrufer (falls entsperrt).
    pub fn reopen_day(&mut self, now: NaiveDateTime) {
        if self.absent(now.date()).is_some() {
            return;
        }
        if let Some(d) = self.days.iter_mut().find(|d| d.date == now.date()) {
            d.end = None;
        }
        self.cleanup();
    }

    /// Nur das letzte Stück des laufenden Termins fortschreiben. Beim Widerrufen
    /// kann es wieder länger werden, wenn der Block mit demselben Ende zurückkommt.
    fn update_away_start(&mut self, day: &Day, now: NaiveDateTime) {
        let Some(since) = self.paused_since.filter(|t| t.date() == day.date) else { return };
        let saved = self.saved.iter().find(|d| d.date == day.date);
        let note = self.away.note();
        // Derselbe Termin kann durch eine andere Tätigkeit geteilt worden sein.
        // Bei ⌘Z beginnt er wieder am ursprünglichen Anfang des letzten Blocks.
        let mut since = since;
        if let Some(last) = day.work.last() {
            let old = saved.and_then(|d| d.work.last());
            let same_end = old.is_some_and(|w| w.to == last.to && w.from <= secs(since) && w.to >= secs(since));
            let was_empty = last.to == secs(since) && saved.is_some_and(|d| d.start == Some(last.to));
            if last.note == note && (same_end || was_empty) {
                since = day.date.and_hms_opt(0, 0, 0).unwrap() + Duration::seconds(last.from);
            }
        }
        self.paused_since = Some(day.away_start(since, now, note));
    }

    /// Nach einer Änderung der Datenbank von außen (Fenster „Aufzeichnungen“) neu einlesen.
    /// Die laufende Periode bleibt erhalten; doppelt gespeicherte Zeiten werden zusammengefasst.
    pub fn replace_days(&mut self, days: Vec<Day>, settings: Settings, now: NaiveDateTime) {
        // Tag im Fenster „Aufzeichnungen“ gelöscht: Was gerade läuft, zählt erst ab jetzt –
        // sonst brächte das nächste Speichern die laufende Periode bzw. Arbeit ohne Mac seit
        // ihrem Beginn zurück. Gelöscht heißt: keine Einträge mehr (an einem freien Tag bleibt
        // die Entscheidung zur Erfassung stehen).
        let has_entries = |list: &[Day], date: NaiveDate| list.iter().any(|d| d.date == date && d.has_entries());
        let deleted = |since: NaiveDateTime| has_entries(&self.saved, since.date()) && !has_entries(&days, since.date());
        if self.running_since.is_some_and(deleted) {
            self.running_since = Some(now);
        }
        if self.on_away() {
            if self.paused_since.is_some_and(deleted) {
                self.paused_since = Some(now);
            } else if let Some(day) = days.iter().find(|d| d.date == now.date()) {
                self.update_away_start(day, now);
            }
        }
        self.saved = days.clone();
        self.days = days;
        self.settings = settings;
        if let Mode::Closed(at) = self.mode(now) {
            // Feierabend im Fenster „Aufzeichnungen“ beendet auch eine Unterbrechung.
            if self.on_break() {
                self.pause_reason = PauseReason::Manual;
            }
            if self.on_away() {
                let until = now.date().and_hms_opt(0, 0, 0).unwrap() + Duration::seconds(at.clamp(0, secs(now)));
                self.end_away(until);
            }
        }
        // Heute ganztägig abwesend (eingetragen in „Aufzeichnungen“): Was läuft, endet ohne
        // Eintrag – der Tag nimmt keine Zeiten an.
        if self.absent(now.date()).is_some()
            && (self.running_since.is_some_and(|since| since.date() == now.date()) || self.on_away())
        {
            self.running_since = None;
            self.paused_since = Some(now);
            self.pause_reason = PauseReason::Manual;
        }
        // Auch eine Pause oder Arbeit ohne Mac endet beim Leeren eines freien Tages.
        if self.free_day(now.date()) == Some(FreeDay::Stopped) {
            self.running_since = None;
            self.paused_since = Some(now);
            self.pause_reason = PauseReason::Manual;
        }
        self.sync_free_day(now.date());
    }

    /// Nach geänderten Einstellungen (Arbeitstage, „Nur an Arbeitstagen“): Ist heute kein
    /// freier Tag mehr, zählt die Erfassung wieder; ist er es geworden und wird gerade
    /// erfasst, zählt sie erst nach „Heute erfassen“ – wie beim ersten Entsperren.
    fn sync_free_day(&mut self, today: NaiveDate) {
        if self.settings.auto_counts_on(today) {
            if self.free_day(today) == Some(FreeDay::Uncounted) {
                self.day_mut(today).free_day = None;
                self.cleanup();
            }
        } else if self.running_since.is_some() {
            self.mark_free_day(today);
        }
    }

    /// Arbeit ohne Mac von `start` bis `end` eintragen (über Mitternacht auf die Tage verteilt).
    fn commit_work(days: &mut Vec<Day>, start: NaiveDateTime, end: NaiveDateTime, note: &str) {
        if end <= start {
            return;
        }
        let mut s = start;
        while s.date() < end.date() {
            day::day_mut(days, s.date()).add_work(secs(s), DAY_END, note);
            s = (s.date() + Duration::days(1)).and_hms_opt(0, 0, 0).unwrap();
        }
        let d = day::day_mut(days, s.date());
        let from = secs(d.away_start(s, end, note));
        let resumed = d.breaks.iter().any(|b| b.to == from);
        if let Some(last) = d.work.last_mut().filter(|w| {
            w.note == note && w.from <= from && (from < w.to || resumed && from == w.to)
        }) {
            // Der Termin liegt unter einer Pause weiterhin vollständig vor.
            last.to = last.to.max(secs(end));
        } else {
            d.add_work(from, secs(end), note);
        }
        days.retain(|d| !d.is_empty());
    }

    fn commit(days: &mut Vec<Day>, start: NaiveDateTime, end: NaiveDateTime) {
        if end < start {
            return;
        }
        let mut s = start;
        while s.date() < end.date() {
            day::day_mut(days, s.date()).add_period(secs(s), DAY_END);
            s = (s.date() + Duration::days(1)).and_hms_opt(0, 0, 0).unwrap();
        }
        // Endet die Periode genau um Mitternacht, bekommt der neue Tag keinen leeren Abschnitt
        // (sonst hätte z. B. ein Urlaubstag plötzlich einen Eintrag).
        if s < end || s == start {
            day::day_mut(days, s.date()).add_period(secs(s), secs(end));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(d: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    fn hm(h: i64, m: i64) -> i64 {
        h * 3600 + m * 60
    }

    #[test]
    fn work_and_pause() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.stop(dt(16, 12, 0), PauseReason::Locked);
        t.start(dt(16, 12, 30));
        let info = t.today(dt(16, 13, 0));
        assert_eq!(info.work_secs, 4 * 3600 + 30 * 60);
        assert_eq!(info.pause_secs, 30 * 60);
        assert_eq!(info.first_start, Some(hm(8, 0)));
    }

    #[test]
    fn manual_break_until_resumed() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        assert_eq!(t.status(dt(16, 9, 0)), Status::Running);
        assert!(t.take_break(dt(16, 12, 0)));
        assert!(t.on_break());
        assert_eq!(t.status(dt(16, 12, 30)), Status::Break(dt(16, 12, 0)));
        // während der Pause wird nichts gezählt
        assert_eq!(t.today(dt(16, 12, 30)).work_secs, hm(4, 0));
        // App beendet: Grund bleibt „Pause“
        t.stop(dt(16, 12, 31), PauseReason::Manual);
        assert!(t.on_break());
        assert!(t.start(dt(16, 12, 45)));
        assert!(!t.on_break());
        let info = t.today(dt(16, 13, 0));
        assert_eq!(info.work_secs, hm(4, 15));
        assert_eq!(info.pause_secs, hm(0, 45));
        // kürzer als die Mindestpause: zählt als Arbeitszeit
        t.take_break(dt(16, 14, 0));
        t.start(dt(16, 14, 10));
        assert_eq!(t.today(dt(16, 15, 0)).work_secs, hm(6, 15));
    }

    #[test]
    fn lock_during_break_ends_it_on_unlock() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.take_break(dt(16, 12, 0));
        t.stop(dt(16, 12, 5), PauseReason::Locked);
        assert!(!t.on_break());
        assert_eq!(t.status(dt(16, 12, 10)), Status::Paused);
        // beim Entsperren läuft die Erfassung wieder; Pause ab 12:00
        assert!(t.start(dt(16, 12, 40)));
        assert_eq!(t.today(dt(16, 13, 0)).pause_secs, hm(0, 40));
        // Neustart der App während einer Pause
        let mut t = Tracker::new(t.snapshot(dt(16, 13, 0)), Settings::default());
        t.restore_break(dt(16, 13, 0));
        assert_eq!(t.status(dt(16, 13, 5)), Status::Break(dt(16, 13, 0)));
    }

    #[test]
    fn away_counts_while_locked_until_unlock() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        assert!(t.go_away(dt(16, 12, 0), Activity::Meeting));
        assert!(t.on_away());
        assert!(!t.go_away(dt(16, 12, 1), Activity::Call), "läuft schon");
        assert_eq!(t.status(dt(16, 12, 5)), Status::Away(dt(16, 12, 0), Activity::Meeting));
        // Sperren ändert nichts, die Zeit zählt weiter.
        assert!(!t.stop(dt(16, 12, 5), PauseReason::Locked));
        assert!(t.on_away());
        let info = t.today(dt(16, 13, 0));
        assert_eq!((info.work_secs, info.pause_secs), (hm(5, 0), 0));
        // Beenden der App: bleibt bestehen
        t.stop(dt(16, 13, 0), PauseReason::Manual);
        assert!(t.on_away());
        // Entsperren beendet es; die Zeit ist als Arbeit ohne Mac eingetragen.
        assert!(t.start(dt(16, 13, 30)));
        assert!(!t.on_away());
        assert_eq!(t.status(dt(16, 13, 31)), Status::Running);
        let d = &t.days[0];
        assert_eq!(d.work.len(), 1);
        assert_eq!((d.work[0].from, d.work[0].to, d.work[0].note.as_str()), (hm(12, 0), hm(13, 30), "Meeting"));
        assert_eq!(t.today(dt(16, 14, 0)).work_secs, hm(6, 0));
        // Neustart der App während der Arbeit ohne Mac
        let mut t2 = Tracker::new(t.snapshot(dt(16, 14, 0)), Settings::default());
        t2.restore_away(dt(16, 14, 0), Activity::Call);
        assert_eq!(t2.today(dt(16, 14, 30)).work_secs, hm(6, 30));
        // Feierabend während der Arbeit ohne Mac: endet zum Feierabend
        t2.close_day(dt(16, 15, 0), hm(14, 45)).unwrap();
        assert!(!t2.on_away());
        assert_eq!(t2.today(dt(16, 16, 0)).work_secs, hm(6, 45));
        assert!(!t2.go_away(dt(16, 16, 0), Activity::Other), "nach Feierabend nicht möglich");
    }

    #[test]
    fn away_over_midnight_and_from_break() {
        let all_day = Settings::default().with_rules(crate::rules::WorkRules { frame_from: 0, frame_to: DAY_END, ..Default::default() });
        let mut t = Tracker::new(vec![], all_day.clone());
        t.start(dt(16, 22, 0));
        t.take_break(dt(16, 22, 30));
        assert!(t.go_away(dt(16, 23, 0), Activity::Other));
        // Mitternacht beendet die Arbeit ohne Mac (auch wenn das Wochenende dazwischen liegt).
        assert!(t.roll_over(dt(18, 0, 10)));
        assert!(!t.on_away());
        assert_eq!(t.days.len(), 1);
        assert_eq!(t.days[0].work[0].to, DAY_END);
        assert_eq!(t.days[0].record(&all_day).unwrap().pause_secs(), hm(0, 30));
        assert!(t.start(dt(18, 8, 0)));
        assert_eq!(t.today(dt(18, 9, 0)).work_secs, hm(1, 0));
        // Feierabend von außen (Fenster „Aufzeichnungen“) beendet sie ebenfalls.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_away(dt(16, 16, 0), Activity::Meeting);
        let mut days = t.snapshot(dt(16, 17, 0));
        days[0].end = Some(hm(16, 30));
        t.replace_days(days, Settings::default(), dt(16, 17, 0));
        assert!(!t.on_away());
        assert_eq!(t.today(dt(16, 17, 0)).work_secs, hm(8, 30));
    }

    fn meeting() -> Tracker {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_away(dt(16, 12, 0), Activity::Meeting);
        t.saved = t.snapshot(dt(16, 13, 0));
        t
    }

    #[test]
    fn new_activity_survives_ongoing_meeting_and_restart() {
        let now = dt(16, 13, 0);
        let later = dt(16, 13, 5);
        for to in [hm(12, 45), hm(13, 0)] {
            let mut t = meeting();
            let mut days = t.saved.clone();
            days[0].add_work(hm(12, 15), to, "Telefonat");
            t.replace_days(days, Settings::default(), now);
            assert_eq!(t.status(now), Status::Away(dt(16, 0, 0) + Duration::seconds(to), Activity::Meeting));
            let mut restarted = Tracker::new(t.snapshot(now), Settings::default());
            restarted.resume_activity(Some(t.status(now)), now, false);
            let blocks = restarted.snapshot(later).remove(0).work;
            assert_eq!(blocks.len(), 3);
            assert_eq!((blocks[1].note.as_str(), blocks[1].to), ("Telefonat", to));
            assert_eq!((blocks[2].from, blocks[2].to), (to, hm(13, 5)));
        }
    }

    #[test]
    fn ongoing_meeting_respects_record_edits() {
        let mut t = meeting();
        let mut edited = t.saved.clone();
        edited[0].add_break(hm(12, 15), hm(12, 45));
        t.replace_days(edited, Settings::default(), dt(16, 13, 0));
        assert_eq!(t.paused_since, Some(dt(16, 12, 45)));
        let mut restarted = Tracker::new(t.snapshot(dt(16, 13, 0)), Settings::default());
        let stale = Status::Away(dt(16, 12, 0), Activity::Meeting);
        restarted.resume_activity(Some(stale), dt(16, 13, 5), false);
        assert_eq!(restarted.today(dt(16, 13, 5)).pause_secs, hm(0, 30));
        assert_eq!(t.today(dt(16, 13, 5)).pause_secs, hm(0, 30));
        t.start(dt(16, 13, 10));
        let visible = t.days[0].visible_work();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[1].to, hm(13, 10));

        let mut t = meeting();
        let mut edited = t.saved.clone();
        edited[0].set_start(Some(hm(12, 15)));
        t.replace_days(edited, Settings::default(), dt(16, 13, 0));
        assert_eq!(t.today(dt(16, 13, 0)).work_secs, hm(0, 45));
        assert_eq!(t.paused_since, Some(dt(16, 12, 15)));
    }

    #[test]
    fn closing_during_break_uses_effective_end() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 6, 0));
        t.take_break(dt(16, 6, 45));
        t.close_day(dt(16, 7, 30), hm(7, 30)).unwrap();
        assert_eq!(t.mode(dt(16, 7, 30)), Mode::Closed(hm(6, 45)));
        assert_eq!(t.today(dt(16, 7, 30)).work_secs, 0);
    }

    #[test]
    fn clearing_free_day_ends_break_and_away() {
        let now = dt(21, 12, 0);
        for away in [false, true] {
            let mut t = Tracker::new(vec![], Settings::default());
            t.start(dt(21, 8, 0));
            t.set_counting(now.date(), true);
            if away {
                t.go_away(dt(21, 11, 0), Activity::Meeting);
            } else {
                t.take_break(dt(21, 11, 0));
            }
            t.saved = t.snapshot(now);
            let mut cleared = Day::new(now.date());
            cleared.free_day = Some(FreeDay::Stopped);
            t.replace_days(vec![cleared.clone()], Settings::default(), now);
            assert!(!t.on_away() && !t.on_break());
            assert!(!t.start(dt(21, 12, 30)));
            assert_eq!(t.snapshot(dt(21, 13, 0)), vec![cleared]);
        }
    }

    #[test]
    fn stopped_survives_restart_even_when_all_days_usually_count() {
        let now = dt(21, 13, 0);
        let mut day = Day::new(now.date());
        day.free_day = Some(FreeDay::Stopped);
        let all = Settings { auto_workdays_only: false, ..Settings::default() };
        let mut t = Tracker::new(vec![day.clone()], all.clone());
        t.resume_activity(Some(Status::Away(dt(21, 12, 0), Activity::Meeting)), now, false);
        t.replace_days(vec![day.clone()], all, now);
        assert_eq!(t.status(now), Status::FreeDay);
        assert!(!t.start(now));
        assert_eq!(t.snapshot(now), vec![day]);
        assert!(t.start(dt(22, 8, 0)));
    }

    #[test]
    fn removing_adjacent_block_keeps_ongoing_meeting() {
        let mut t = meeting();
        let now = dt(16, 13, 0);
        t.add_work(now.date(), hm(11, 0), hm(12, 0), "Telefonat");
        assert!(!t.remove_work(now.date(), hm(11, 0), hm(12, 0), now));
        assert!(t.on_away());
    }

    #[test]
    fn deleted_day_restarts_running_capture() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        // Gespeichert, dann im Fenster „Aufzeichnungen“ alle Einträge von heute gelöscht.
        let mut db_days = t.snapshot(dt(16, 13, 0));
        t.replace_days(db_days.clone(), Settings::default(), dt(16, 13, 0));
        db_days.retain(|d| d.date != dt(16, 0, 0).date());
        t.replace_days(db_days, Settings::default(), dt(16, 13, 30));
        assert!(t.is_running(), "die Erfassung läuft weiter");
        assert_eq!(t.today(dt(16, 14, 0)).work_secs, hm(0, 30), "erst ab dem Löschen");
        // Ohne Löschen bleibt die laufende Periode, wie sie war.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        let days = t.snapshot(dt(16, 13, 0));
        t.replace_days(days, Settings::default(), dt(16, 13, 0));
        assert_eq!(t.today(dt(16, 14, 0)).work_secs, hm(6, 0));
        // Laufende Arbeit ohne Mac zählt nach dem Löschen ebenfalls erst ab jetzt.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        assert!(t.go_away(dt(16, 12, 0), Activity::Meeting));
        let days = t.snapshot(dt(16, 13, 0));
        t.replace_days(days, Settings::default(), dt(16, 13, 0));
        t.replace_days(vec![], Settings::default(), dt(16, 13, 30));
        assert!(t.on_away());
        assert_eq!(t.today(dt(16, 14, 0)).work_secs, hm(0, 30));
    }

    #[test]
    fn full_day_absence_stops_capture() {
        use crate::day::AbsenceKind;
        let vacation = Some(Absence::new(AbsenceKind::Vacation, false));
        let mut off = Day::new(dt(17, 0, 0).date());
        off.absence = vacation;
        // Urlaub am Dienstag im Voraus eingetragen; am Montag wird bis in die Nacht erfasst.
        let mut t = Tracker::new(vec![off.clone()], Settings::default().with_rules(crate::rules::WorkRules { frame_to: DAY_END, ..Default::default() }));
        assert!(t.start(dt(16, 22, 0)));
        // Um Mitternacht endet die Erfassung: Der Urlaubstag nimmt keine Zeit an.
        assert!(t.roll_over(dt(17, 0, 5)));
        assert!(!t.is_running());
        assert_eq!(t.status(dt(17, 9, 0)), Status::Absent);
        assert_eq!(t.absent(dt(17, 0, 0).date()), vacation);
        // Entsperren, Befehle und Nachträge tun nichts.
        assert!(!t.start(dt(17, 9, 0)));
        assert!(!t.go_away(dt(17, 9, 0), Activity::Meeting));
        assert_eq!(t.set_start(dt(17, 9, 0), Some(hm(8, 0))), Ok(vec![]));
        assert_eq!(t.close_day(dt(17, 9, 0), hm(9, 0)), Ok(vec![]));
        t.add_work(dt(17, 0, 0).date(), hm(10, 0), hm(11, 0), "Meeting");
        let tue = t.snapshot(dt(17, 12, 0)).into_iter().find(|d| d.date == dt(17, 0, 0).date()).unwrap();
        assert_eq!(tue, off, "nur die Abwesenheit");
        // Halber Tag: Die Erfassung läuft.
        let mut half = off.clone();
        half.absence = Some(Absence::new(AbsenceKind::Vacation, true));
        let mut t = Tracker::new(vec![half], Settings::default());
        assert!(t.start(dt(17, 9, 0)));
        assert_ne!(t.status(dt(17, 10, 0)), Status::Absent);
        // Ganztags in „Aufzeichnungen“ eingetragen, während die Erfassung lief: Sie endet.
        let mut t = Tracker::new(vec![], Settings::default());
        assert!(t.start(dt(17, 9, 0)));
        t.replace_days(vec![off], Settings::default(), dt(17, 9, 30));
        assert!(!t.is_running());
        assert_eq!(t.today(dt(17, 10, 0)).work_secs, 0);
    }

    #[test]
    fn reminders_use_actual_work_even_when_credit_starts_later() {
        use crate::rules::{BreakAlert, LimitAlert};
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 6, 30));
        let info = t.today(dt(16, 12, 31));
        assert_eq!((info.stretch_secs, info.work_secs), (hm(6, 1), hm(5, 31)));
        assert_eq!(BreakAlert::level(info.stretch_secs), Some(BreakAlert::Reached));
        let info = t.today(dt(16, 16, 31));
        assert_eq!((info.actual_secs, info.work_secs), (hm(10, 1), hm(9, 31)));
        assert_eq!(LimitAlert::level(info.actual_secs), Some(LimitAlert::Reached));
    }

    #[test]
    fn first_activity_is_not_the_manual_bound() {
        let mut day = Day::new(dt(16, 0, 0).date());
        day.add_period(hm(8, 0), hm(17, 0));
        day.set_start(Some(hm(9, 0)));
        day.add_work(hm(7, 0), hm(7, 30), "Telefonat");
        day.add_break(hm(12, 0), hm(13, 0));
        let mut t = Tracker::new(vec![day.clone()], Settings::default());
        let now = dt(16, 17, 0);
        let info = t.today(now);
        assert_eq!(info.first_start, Some(hm(7, 0)));
        assert_eq!(info.start_bound, Some(hm(9, 0)));
        assert!(matches!(t.set_start(now, Some(hm(12, 30))), Err(Refused::InBreak(_))));
        assert!(matches!(t.close_day(now, hm(12, 30)), Err(Refused::InBreak(_))));
        assert_eq!(t.snapshot(now), [day]);
    }

    #[test]
    fn pause_counted_as_work() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.stop(dt(16, 12, 0), PauseReason::Locked);
        t.start(dt(16, 12, 45));
        let pauses = t.pauses_today(dt(16, 13, 0));
        assert_eq!(pauses, vec![Span::new(hm(12, 0), hm(12, 45))]);
        t.add_work(dt(16, 0, 0).date(), pauses[0].from, pauses[0].to, "Telefonat");
        assert!(t.pauses_today(dt(16, 13, 0)).is_empty());
        assert_eq!(t.today(dt(16, 13, 0)).work_secs, hm(5, 0));
        // Wieder löschen: Die Pause ist zurück.
        assert!(!t.remove_work(dt(16, 0, 0).date(), pauses[0].from, pauses[0].to, dt(16, 13, 0)));
        assert!(t.days[0].work.is_empty());
        assert_eq!(t.pauses_today(dt(16, 13, 0)), pauses);
        assert_eq!(t.today(dt(16, 13, 0)).work_secs, hm(4, 15));
    }

    #[test]
    fn remove_running_away_work() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.stop(dt(16, 12, 0), PauseReason::Locked);
        t.start(dt(16, 12, 30));
        assert!(t.go_away(dt(16, 13, 0), Activity::Meeting));
        // Zwischendurch gespeichert und von außen neu eingelesen (wie nach „Aufzeichnungen“).
        let days = t.snapshot(dt(16, 13, 20));
        t.replace_days(days, Settings::default(), dt(16, 13, 20));
        assert!(t.on_away());
        // In der Wochenansicht (Stand 13:10) gelöscht: endet ohne Eintrag.
        assert!(t.remove_work(dt(16, 0, 0).date(), hm(13, 0), hm(13, 10), dt(16, 13, 30)));
        assert!(!t.on_away());
        assert!(t.days[0].work.is_empty());
        assert!(t.start(dt(16, 13, 30)));
        assert_eq!(t.pauses_today(dt(16, 14, 0)), vec![Span::new(hm(12, 0), hm(12, 30)), Span::new(hm(13, 0), hm(13, 30))]);
        // Ein anderer Block lässt laufende Arbeit ohne Mac unberührt.
        t.add_work(dt(16, 0, 0).date(), hm(12, 0), hm(12, 30), "Telefonat");
        t.go_away(dt(16, 14, 0), Activity::Call);
        assert!(!t.remove_work(dt(16, 0, 0).date(), hm(12, 0), hm(12, 30), dt(16, 14, 10)));
        assert!(t.on_away());
    }

    #[test]
    fn idle_ends_at_the_last_input() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        // Um 10:12 fällt auf: seit 10:00 keine Eingabe mehr.
        assert!(t.go_idle(dt(16, 10, 0)));
        assert!(t.on_idle() && !t.is_running());
        assert_eq!(t.status(dt(16, 10, 12)), Status::Paused);
        assert_eq!(t.locked_since(), None, "keine Sperre: keine Nachfrage");
        assert!(!t.go_idle(dt(16, 10, 5)), "läuft nicht mehr");
        // Zurück nach 40 Min.: eine Pause ab der letzten Eingabe.
        assert!(t.start(dt(16, 10, 40)));
        assert!(!t.on_idle());
        let info = t.today(dt(16, 11, 0));
        assert_eq!((info.work_secs, info.pause_secs), (hm(2, 20), hm(0, 40)));
        // Nur kurz weg (unter der Mindestpause): zählt weiter als Arbeit.
        t.go_idle(dt(16, 11, 0));
        t.start(dt(16, 11, 10));
        assert_eq!(t.today(dt(16, 11, 30)).work_secs, hm(2, 50));
        // Wird der Mac währenddessen gesperrt, ist es eine Sperre seit der letzten Eingabe.
        t.go_idle(dt(16, 12, 0));
        t.stop(dt(16, 12, 20), PauseReason::Locked);
        assert!(!t.on_idle());
        assert_eq!(t.locked_since(), Some(dt(16, 12, 0)));
        // Die letzte Eingabe liegt nie vor dem Beginn der laufenden Periode.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_idle(dt(16, 7, 30));
        assert_eq!(t.paused_since, Some(dt(16, 8, 0)));
    }

    #[test]
    fn today_reports_stretch_and_account() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.stop(dt(16, 10, 0), PauseReason::Locked);
        t.start(dt(16, 10, 5)); // 5 Min.: keine Pause, die Arbeit am Stück läuft weiter
        assert_eq!(t.today(dt(16, 11, 0)).stretch_secs, hm(3, 0));
        t.stop(dt(16, 12, 0), PauseReason::Locked);
        t.start(dt(16, 12, 30)); // 30 Min. Pause: neu
        let info = t.today(dt(16, 13, 0));
        assert_eq!(info.stretch_secs, hm(0, 30));
        // Zeitkonto: Der laufende Tag steht bei null, bis das Soll erreicht ist – was fehlt,
        // zählt erst mit dem Feierabend. Dazu der Übertrag.
        assert_eq!(info.account, 0);
        t.settings.account_carry = hm(10, 0);
        assert_eq!(t.today(dt(16, 13, 0)).account, hm(10, 0));
        t.close_day(dt(16, 13, 0), hm(13, 0)).unwrap();
        assert_eq!(t.today(dt(16, 13, 0)).account, hm(10, 0) + hm(4, 30) - hm(7, 48));
    }

    #[test]
    fn midnight_split() {
        let all_day = Settings::default().with_rules(crate::rules::WorkRules { frame_from: 0, frame_to: DAY_END, ..Default::default() });
        let mut t = Tracker::new(vec![], all_day.clone());
        t.start(dt(16, 23, 0));
        t.roll_over(dt(17, 0, 30));
        t.stop(dt(17, 1, 0), PauseReason::Manual);
        assert_eq!(t.days.len(), 2);
        assert_eq!(t.days[0].record(&all_day).unwrap().work_secs, 3600);
        assert_eq!(t.days[1].record(&all_day).unwrap().work_secs, 3600);
        // im Standard-Rahmen (07:00–22:00) zählt davon nichts
        assert_eq!(t.days[0].record(&Settings::default()).unwrap().work_secs, 0);
    }

    #[test]
    fn short_lock_counts_as_work_long_lock_as_pause() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.stop(dt(16, 10, 0), PauseReason::Locked);
        t.start(dt(16, 10, 10)); // 10 Min. gesperrt
        t.stop(dt(16, 12, 0), PauseReason::Locked);
        t.start(dt(16, 12, 40)); // 40 Min. gesperrt
        let info = t.today(dt(16, 13, 0));
        assert_eq!(info.work_secs, hm(4, 20));
        assert_eq!(info.pause_secs, hm(0, 40));
        assert_eq!(info.target_secs, hm(7, 48));
        // Heute zählt das Soll nur, soweit es erarbeitet ist: kein Minus am laufenden Tag.
        assert_eq!(info.week_balance, 0);
        // Am Tag darauf fehlt der Rest.
        t.stop(dt(16, 13, 0), PauseReason::Locked);
        assert_eq!(t.today(dt(17, 6, 0)).week_balance, hm(4, 20) - hm(7, 48));
    }

    #[test]
    fn nothing_counted_outside_frame() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 6, 30));
        assert!(!t.in_frame(dt(16, 6, 59)));
        assert!(t.in_frame(dt(16, 7, 0)));
        let info = t.today(dt(16, 6, 50));
        assert_eq!((info.work_secs, info.first_start), (0, Some(hm(6, 30))));
        let info = t.today(dt(16, 8, 0));
        assert_eq!((info.work_secs, info.first_start), (hm(1, 0), Some(hm(6, 30))));
        assert!(matches!(&info.warnings[..], [Warning::OutsideFrame { spans, .. }] if spans.len() == 1));
        // Zurücksetzen heißt: ab dem ersten Entsperren, auch wenn es vor dem Rahmen liegt.
        assert_eq!(info.auto_first, Some(hm(6, 30)));
    }

    #[test]
    fn consistency_outside_status_separates_capture_and_credit() {
        let mut t = Tracker::new(vec![], Settings::default());
        let at = dt(16, 6, 45);
        t.start(dt(16, 6, 0));
        assert_eq!(t.status(at), Status::OutsideRunning);
        assert!(t.status(at).running());
        assert_eq!(t.today(at).work_secs, 0);
        t.stop(at, PauseReason::Locked);
        assert_eq!(t.status(at), Status::Outside);
        assert!(!t.status(at).running());
    }

    #[test]
    fn closed_day_counts_nothing_until_reopened() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.close_day(dt(16, 17, 20), hm(17, 0)).unwrap();
        // Aufgezeichnet wird weiter – auch nach einer Sperre –, gezählt nicht.
        assert!(t.is_running());
        assert_eq!(t.status(dt(16, 17, 30)), Status::Closed);
        t.stop(dt(16, 17, 40), PauseReason::Locked);
        assert!(t.start(dt(16, 18, 0)));
        assert_eq!(t.today(dt(16, 20, 0)).work_secs, hm(9, 0));
        // Feierabend aufgehoben: Die Zeit dazwischen ist wieder da (die Sperre von 20 Min.
        // ist eine Pause).
        t.reopen_day(dt(16, 20, 0));
        let info = t.today(dt(16, 20, 0));
        assert_eq!((info.work_secs, info.pause_secs), (hm(11, 40), hm(0, 20)));
        // nächster Tag: wieder automatisch
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.close_day(dt(16, 17, 0), hm(17, 0)).unwrap();
        t.stop(dt(16, 18, 0), PauseReason::Locked);
        assert!(t.start(dt(17, 8, 0)));
        assert_eq!(t.today(dt(17, 9, 0)).work_secs, hm(1, 0));
    }

    #[test]
    fn closing_before_frame_is_allowed_but_order_still_matters() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 21, 0));
        t.roll_over(dt(17, 0, 10));
        t.close_day(dt(17, 0, 10), hm(0, 10)).unwrap();
        assert_eq!(t.mode(dt(17, 0, 10)), Mode::Closed(hm(0, 10)));
        t.reopen_day(dt(17, 0, 10));
        t.stop(dt(17, 0, 20), PauseReason::Locked);
        t.start(dt(17, 8, 0));
        assert_eq!(t.today(dt(17, 9, 0)).work_secs, hm(1, 0));
        // Feierabend nicht nach dem manuellen Beginn – und umgekehrt.
        t.set_start(dt(17, 9, 0), Some(hm(8, 30))).unwrap();
        assert_eq!(t.close_day(dt(17, 9, 0), hm(8, 30)), Err(Refused::EndNotAfterStart(hm(8, 30))));
        assert_eq!(t.mode(dt(17, 9, 0)), Mode::Auto);
        t.add_work(dt(17, 0, 0).date(), hm(10, 0), hm(11, 0), "Meeting");
        t.close_day(dt(17, 12, 0), hm(12, 0)).unwrap();
        assert_eq!(t.set_start(dt(17, 13, 0), Some(hm(12, 30))), Err(Refused::StartNotBeforeEnd(hm(12, 0))));
        // Nichts geändert: Beginn, Arbeit ohne Mac und Arbeitszeit stehen noch.
        let d = t.days.iter().find(|d| d.date == dt(17, 0, 0).date()).unwrap();
        assert_eq!((d.start, d.end, d.work.len()), (Some(hm(8, 30)), Some(hm(12, 0)), 1));
        assert_eq!(t.today(dt(17, 13, 0)).work_secs, hm(3, 30));
        assert!(Refused::StartNotBeforeEnd(hm(12, 0)).text().contains("12:00"));
    }

    #[test]
    fn close_day_during_a_break_ends_with_the_break() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.take_break(dt(16, 16, 0));
        // „Feierabend → Jetzt“ eine halbe Stunde später: Die Pause wird keine Arbeitszeit.
        t.close_day(dt(16, 16, 30), hm(16, 30)).unwrap();
        assert_eq!(t.mode(dt(16, 16, 30)), Mode::Closed(hm(16, 0)));
        assert!(!t.on_break());
        assert_eq!(t.today(dt(16, 17, 0)).work_secs, hm(8, 0));
        // Ein früherer Feierabend bleibt, wie gewählt.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.take_break(dt(16, 16, 0));
        t.close_day(dt(16, 16, 30), hm(15, 0)).unwrap();
        assert_eq!(t.today(dt(16, 17, 0)).work_secs, hm(7, 0));
    }

    #[test]
    fn forgotten_away_ends_with_the_frame() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_away(dt(16, 17, 0), Activity::Meeting);
        // Zwischendurch gespeichert: bis „jetzt“.
        let snap = t.snapshot(dt(16, 23, 0));
        assert_eq!(snap[0].work[0].to, hm(23, 0));
        assert!(t.roll_over(dt(17, 7, 30)));
        assert!(!t.on_away());
        let d = &t.days[0];
        assert_eq!((d.work[0].from, d.work[0].to), (hm(17, 0), hm(22, 0)), "bis zum Ende des Rahmens");
        let (date, block) = t.forgotten.clone().unwrap();
        assert_eq!((date, block.describe().as_str()), (dt(16, 0, 0).date(), "Meeting 17:00–22:00"));
        assert!(rules::day_warnings(&t.days, date, &t.settings).iter().all(|w| !matches!(w, Warning::OutsideFrame { .. })));
        // Erst nach dem Rahmen begonnen: Es zählte ohnehin nichts – kein Eintrag, keine Meldung.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_away(dt(16, 22, 30), Activity::Meeting);
        t.roll_over(dt(17, 7, 30));
        assert!(t.days[0].work.is_empty() && t.forgotten.is_none());
        assert!(t.start(dt(17, 8, 0)));
    }

    #[test]
    fn manual_start_earlier_and_reset() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 12));
        t.set_start(dt(16, 9, 0), Some(hm(7, 30))).unwrap();
        let info = t.today(dt(16, 9, 0));
        assert_eq!(info.work_secs, hm(1, 30));
        assert!(info.start_manual);
        assert_eq!(info.auto_first, Some(hm(8, 12)));
        t.set_start(dt(16, 9, 0), None).unwrap();
        assert_eq!(t.today(dt(16, 9, 0)).work_secs, hm(0, 48));
    }

    #[test]
    fn start_after_an_appointment_drops_it() {
        // Morgens ein Termin ohne Mac, später soll der Tag erst um 09:20 beginnen.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(16, 8, 0));
        t.go_away(dt(16, 8, 5), Activity::Meeting);
        t.start(dt(16, 9, 0));
        assert_eq!(t.today(dt(16, 10, 0)).first_start, Some(hm(8, 0)));
        let cut = t.set_start(dt(16, 10, 0), Some(hm(9, 20))).unwrap();
        assert_eq!(cut.iter().map(WorkBlock::describe).collect::<Vec<_>>(), ["Meeting 08:05–09:00"]);
        let info = t.today(dt(16, 10, 0));
        assert_eq!((info.first_start, info.work_secs), (Some(hm(9, 20)), hm(0, 40)));
        // Feierabend vor einem nachgetragenen Termin: Der Termin entfällt.
        t.add_work(dt(16, 0, 0).date(), hm(9, 40), hm(9, 55), "Telefonat");
        let cut = t.close_day(dt(16, 10, 0), hm(9, 30)).unwrap();
        assert_eq!(cut.len(), 1);
        assert_eq!(t.today(dt(16, 10, 0)).work_secs, hm(0, 10));
        // Läuft gerade Arbeit ohne Mac, zählt sie erst ab dem neuen Beginn.
        let mut t = Tracker::new(vec![], Settings::default());
        t.go_away(dt(16, 8, 0), Activity::Call);
        let cut = t.set_start(dt(16, 9, 0), Some(hm(8, 30))).unwrap();
        assert_eq!(cut.iter().map(WorkBlock::describe).collect::<Vec<_>>(), ["Telefonat 08:00–08:30"]);
        assert_eq!(t.today(dt(16, 9, 0)).work_secs, hm(0, 30));
    }

    #[test]
    fn save_writes_only_changed_days() {
        let mut old = Day::new(NaiveDate::from_ymd_opt(2026, 11, 10).unwrap());
        old.add_period(hm(8, 0), hm(9, 0));
        let mut t = Tracker::new(vec![old.clone()], Settings::default());
        t.start(dt(16, 8, 0));
        let snap = t.snapshot(dt(16, 9, 0));
        let (changed, removed) = Tracker::diff(&t.saved, &snap);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].date, dt(16, 0, 0).date());
        assert!(removed.is_empty());
        let (changed, removed) = Tracker::diff(&snap, &snap[1..]);
        assert!(changed.is_empty());
        assert_eq!(removed, vec![old.date]);
    }

    #[test]
    fn free_day_is_recorded_but_not_counted() {
        // Samstag, 21.11.2026
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(21, 10, 0));
        assert_eq!(t.counting(dt(21, 10, 0).date()), Some(false));
        assert_eq!(t.status(dt(21, 11, 0)), Status::FreeDay);
        assert_eq!(t.today(dt(21, 11, 0)).work_secs, 0);
        // Erfasst wird trotzdem – nachträglich gezählt ab dem ersten Entsperren.
        assert!(t.set_counting(dt(21, 11, 0).date(), true));
        assert_eq!(t.status(dt(21, 11, 0)), Status::Running);
        assert_eq!(t.today(dt(21, 11, 0)).work_secs, hm(1, 0));
        // Nach erneutem Entsperren bleibt es dabei.
        t.stop(dt(21, 12, 0), PauseReason::Locked);
        t.start(dt(21, 13, 0));
        assert_eq!(t.counting(dt(21, 13, 0).date()), Some(true));
        // Und wieder aus.
        assert!(t.set_counting(dt(21, 13, 0).date(), false));
        assert_eq!(t.today(dt(21, 14, 0)).work_secs, 0);
    }

    #[test]
    fn workdays_and_setting_off_count_as_before() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(20, 8, 0)); // Freitag
        assert_eq!(t.counting(dt(20, 8, 0).date()), None);
        assert_eq!(t.status(dt(20, 9, 0)), Status::Running);
        // Freitag abgewählt: ein freier Tag.
        let four = Settings::default().with_rules(crate::rules::WorkRules { workdays: 0b0_1111, ..Default::default() });
        let mut t = Tracker::new(vec![], four);
        t.start(dt(20, 8, 0));
        assert_eq!(t.status(dt(20, 9, 0)), Status::FreeDay);
        // Einstellung aus: Auch am Samstag zählt alles.
        let all = Settings { auto_workdays_only: false, ..Settings::default() };
        let mut t = Tracker::new(vec![], all);
        t.start(dt(21, 8, 0));
        assert_eq!(t.counting(dt(21, 8, 0).date()), None);
        assert_eq!(t.today(dt(21, 9, 0)).work_secs, hm(1, 0));
    }

    #[test]
    fn midnight_into_free_day_and_settings_change() {
        // Freitag 23:00 bis Samstag 01:00: ab Mitternacht nicht mehr gezählt.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(20, 23, 0));
        assert!(t.roll_over(dt(21, 0, 30)));
        assert_eq!(t.counting(dt(21, 0, 30).date()), Some(false));
        assert_eq!(t.counting(dt(20, 0, 0).date()), None);

        // Einstellung ausgeschaltet: Heute zählt wieder.
        let days = t.snapshot(dt(21, 1, 0));
        let all = Settings { auto_workdays_only: false, ..Settings::default() };
        t.replace_days(days.clone(), all, dt(21, 1, 0));
        assert_eq!(t.counting(dt(21, 1, 0).date()), None);
        // Und wieder an: Was gerade erfasst wird, zählt erst nach „Heute erfassen“.
        t.replace_days(t.snapshot(dt(21, 1, 0)), Settings::default(), dt(21, 1, 0));
        assert_eq!(t.counting(dt(21, 1, 0).date()), Some(false));
    }

    #[test]
    fn clearing_an_uncounted_free_day_stops_recording() {
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(21, 1, 0));
        assert_eq!(t.free_day(dt(21, 1, 0).date()), Some(FreeDay::Uncounted));
        // „Alle Einträge löschen“ im Fenster „Aufzeichnungen“: nur die Entscheidung bleibt.
        let mut cleared = Day::new(dt(21, 0, 0).date());
        cleared.free_day = Some(FreeDay::Stopped);
        t.replace_days(vec![cleared.clone()], Settings::default(), dt(21, 1, 23));
        assert!(!t.is_running());
        assert_eq!(t.snapshot(dt(21, 1, 30)), vec![cleared.clone()], "kein neuer Abschnitt ab jetzt");
        assert_eq!(t.status(dt(21, 1, 30)), Status::FreeDay);
        // Entsperren startet nichts …
        assert!(!t.start(dt(21, 9, 0)));
        // … bis „Heute erfassen“: dann zählt es ab jetzt.
        assert!(t.set_counting(dt(21, 9, 0).date(), true));
        assert!(t.start(dt(21, 9, 0)));
        assert_eq!(t.today(dt(21, 10, 0)).work_secs, hm(1, 0));

        // Auch mit „Heute erfassen“: Nach dem Löschen ist der Haken weg und die Erfassung aus.
        let mut t = Tracker::new(vec![], Settings::default());
        t.start(dt(22, 9, 0));
        t.set_counting(dt(22, 9, 0).date(), true);
        // Gespeichert wie in der App (zwischendurch samt laufender Periode).
        t.saved = t.snapshot(dt(22, 9, 59));
        let mut cleared = Day::new(dt(22, 0, 0).date());
        cleared.free_day = Some(FreeDay::Stopped);
        t.replace_days(vec![cleared.clone()], Settings::default(), dt(22, 10, 0));
        assert!(!t.is_running());
        assert_eq!(t.counting(dt(22, 10, 0).date()), Some(false));
        assert_eq!(t.snapshot(dt(22, 11, 0)), vec![cleared]);
    }
}

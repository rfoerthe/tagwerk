#!/usr/bin/env python3
"""Rollierende Tagwerk-Testdaten als importierbares Markdown.

18 volle Monate plus laufender Monat bis gestern. Zufallstage reproduzieren
Sperren, Arbeit ohne Mac, Abwesenheiten und die sechswöchigen Regelverstöße.
Feste Fälle prüfen zusätzlich Korrekturen und die Trennung von Anrechnung
und tatsächlicher Arbeitszeit. Das Wochenbudget gilt für die Arbeitstage
der jeweiligen Woche, anteilig bei Abwesenheiten und Teilwochen.

python3 testdata/generate_testdata.py --today 2026-12-13 --seed 20261117
testdata/testdb.sh erstellt auch die Regelstände und prüft den Tagwerk-Export.
"""

import argparse
import calendar
import datetime as dt
import random
import sys
from dataclasses import dataclass

SEED = 20261117
MONTHS = 18  # volle Kalendermonate vor dem laufenden Monat
CYCLE = 6  # Wochen, nach denen sich die Regelverstöße wiederholen
FRAME = (7 * 3600, 22 * 3600)
MIN_PAUSE = 15 * 60
MIN_REST = 11 * 3600
MAX_WORK = 10 * 3600
WEEK_TARGET = 39 * 3600
VACATION_DAYS = 30  # Urlaubstage im Jahr (halbe Tage zählen halb)
TIME_OFF_DAYS = 6  # Zeitausgleichstage im Jahr
SPECIAL_LEAVE_EVERY = 6  # Monate zwischen zwei Tagen Sonderurlaub
SPECIAL_LEAVE_OFFSET = 3  # Monate vor dem laufenden: der jüngste Sonderurlaub
SATURDAY_WORK = (4 * 3600, 6 * 3600 - 60)  # Arbeit am Samstag vor dem Sonderurlaub
WORK_SHARE = 0.25  # Anteil der Werktage mit Arbeit ohne Mac
NO_BREAK_SHARE = 0.10  # Anteil der Werktage mit mehr als 6 Std. Arbeit ohne Pause
H = 3600
M = 60
DAY = 24 * H
EARLIEST = 7 * H + 5 * M  # frühester Beginn normaler Tage
LATEST_END = 20 * H  # spätestes Ende normaler Tage (Ruhezeit bis 7 Uhr)
WORK_RANGE = (5 * H + 15 * M, 9 * H + 45 * M)  # Arbeitszeit normaler Tage
# Arbeitszeit der Tage ohne Pause: über 6 Std., aber unter 9 Std. (sonst wären 45 Min. nötig)
NO_BREAK_RANGE = (6 * H + 10 * M, 8 * H + 45 * M)
NO_BREAK = "no_break"
WEEKDAYS = ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"]
KIND_WORK = "Arbeit ohne Mac"
KIND_ABSENCE = "Abwesenheit"
KIND_COUNTING = "Erfassung"
COUNTED_FREE_DAY = "freier Tag, gezählt"
UNCOUNTED_FREE_DAY = "freier Tag, nicht gezählt"
SICK = "Krank"
MIN_WORK = 10 * M
WEEK_TOLERANCE = 8
HOLIDAY, VACATION, TIME_OFF, SPECIAL_LEAVE = "Feiertag", "Urlaub", "Zeitausgleich", "Sonderurlaub"
SATURDAY = "saturday"

# Regelverstöße: (Woche im Sechs-Wochen-Abschnitt ab 0, Arten an aufeinanderfolgenden
# Tagen, Wunsch-Wochentage 0=Mo)
SPECIALS = [
    (1, ("late_end", "early_start"), [1, 0, 2, 3]),
    (2, ("after_22",), [3, 2, 1, 0, 4]),
    (3, ("before_7",), [0, 1, 2, 3, 4]),
    (4, ("pause_20",), [2, 1, 3, 0, 4]),
    (4, ("pause_30_long",), [4, 3, 2, 1, 0]),
]
# Erwartete Hinweise je Art (wie Tagwerk sie meldet)
EXPECTED = {
    "early_start": {"Ruhezeit"},
    "after_22": {"außerhalb Rahmen"},
    "before_7": {"außerhalb Rahmen"},
    "pause_20": {"Pause 30 Min."},
    "pause_30_long": {"Pause 45 Min."},
    NO_BREAK: {"Pause 30 Min."},
    SATURDAY: {"Wochenende"},
    "early_meeting": {"außerhalb Rahmen"},
    "midnight": {"außerhalb Rahmen"},
    "actual_threshold": {"Pause 45 Min.", "außerhalb Rahmen"},
    "long_stretch": {"über 6 Std. am Stück"},
    "max_work": {"über 10 Std."},
    "seconds": {"Wochenende"},
}
VARIANTS = ["meeting", "call_pause", "other", "networking", "back_to_back", "call_morning", "call_evening"]
# Arten, die in einer Sperre nachgetragen werden: (Dauer in Min. von–bis, Notiz)
LOCKED = {
    "meeting": ((45, 90), "Meeting"),
    "other": ((30, 75), ""),
    "networking": ((30, 60), "Networking"),
    "back_to_back": ((51, 90), "Meeting"),  # wird in Meeting + Telefonat geteilt
}


# ---------- Kalender ----------------------------------------------------------


def easter(year):
    """Ostersonntag (gregorianisch, anonymer Algorithmus)."""
    a, b, c = year % 19, year // 100, year % 100
    d, e = b // 4, b % 4
    f = (b + 8) // 25
    g = (b - f + 1) // 3
    h = (19 * a + b - d - g + 15) % 30
    i, k = c // 4, c % 4
    l = (32 + 2 * e + 2 * i - h - k) % 7
    m = (a + 11 * h + 22 * l) // 451
    month = (h + l - 7 * m + 114) // 31
    day = (h + l - 7 * m + 114) % 31 + 1
    return dt.date(year, month, day)


def holidays(year):
    """Bundesweite gesetzliche Feiertage."""
    e = easter(year)
    return {
        dt.date(year, 1, 1),
        e - dt.timedelta(days=2),
        e + dt.timedelta(days=1),
        dt.date(year, 5, 1),
        e + dt.timedelta(days=39),
        e + dt.timedelta(days=50),
        dt.date(year, 10, 3),
        dt.date(year, 12, 25),
        dt.date(year, 12, 26),
    }


def workday_of(hol):
    return lambda d: d.weekday() < 5 and d not in hol


def monday_on_or_after(d):
    return d + dt.timedelta(days=-d.weekday() % 7)


def vacation_plan(year, hol, rng):
    """Urlaub eines Jahres: Datum → halber Tag? (zusammen VACATION_DAYS Tage)."""
    workday, plan = workday_of(hol), {}

    def take(days, half=False):
        for d in days:
            if workday(d) and d not in plan and used() + (0.5 if half else 1) <= VACATION_DAYS:
                plan[d] = half

    def used():
        return sum(0.5 if h else 1 for h in plan.values())

    def week(monday, days):
        return [monday + dt.timedelta(days=i) for i in range(days)]

    e = easter(year)
    take([dt.date(year, 12, 24), dt.date(year, 12, 31)], half=True)  # Heiligabend, Silvester
    take(dt.date(year, 12, d) for d in range(27, 31))
    take(e - dt.timedelta(days=k) for k in range(6, 2, -1))  # Karwoche bis Gründonnerstag
    take([e + dt.timedelta(days=40)])  # Brückentag nach Christi Himmelfahrt
    summer = monday_on_or_after(dt.date(year, 7, 1)) + dt.timedelta(weeks=rng.randint(0, 5))
    take(week(summer, 7 * rng.choice([2, 3])))
    autumn = monday_on_or_after(dt.date(year, 10, 5)) + dt.timedelta(weeks=rng.randint(0, 3))
    take(week(autumn, 5))
    # Der Rest einzeln, meist an einem Montag oder Freitag (verlängertes Wochenende).
    days = [dt.date(year, 1, 1) + dt.timedelta(days=i) for i in range(365 + calendar.isleap(year))]
    singles = [d for d in days if workday(d) and d not in plan]
    while used() < VACATION_DAYS and singles:
        d = rng.choice(singles)
        if d.weekday() in (0, 4) or rng.random() < 0.3:
            take([d])
        singles.remove(d)
    if used() != VACATION_DAYS:
        raise NoFit(f"{year}: nicht genug Urlaubstage")
    return plan


def time_off_plan(year, hol, taken, rng):
    """Zeitausgleich eines Jahres: zuerst Brückentage, dann Freitage (ohne Urlaub `taken`)."""
    workday = workday_of(hol)
    days = [dt.date(year, 1, 1) + dt.timedelta(days=i) for i in range(365 + calendar.isleap(year))]
    free = [d for d in days if workday(d) and d not in taken]
    bridges = [
        d for d in free
        if (d.weekday() == 4 and d - dt.timedelta(days=1) in hol)
        or (d.weekday() == 0 and d + dt.timedelta(days=1) in hol)
    ]
    fridays = [d for d in free if d.weekday() == 4 and d not in bridges]
    rng.shuffle(bridges)
    rng.shuffle(fridays)
    return set((bridges + fridays)[:TIME_OFF_DAYS])


def plan_absences(first, last, hol, rng):
    """Abwesenheiten im Zeitraum: Datum → (Art, halber Tag?). Nur Werktage (Mo–Fr)."""
    out = {}
    for year in range(first.year, last.year + 1):
        vacation = vacation_plan(year, hol, rng)
        time_off = time_off_plan(year, hol, vacation, rng)
        for d, half in vacation.items():
            out[d] = (VACATION, half)
        for d in time_off:
            out[d] = (TIME_OFF, False)
        for d in holidays(year):
            if d.weekday() < 5:
                out[d] = (HOLIDAY, False)
    return {d: a for d, a in out.items() if first <= d <= last}


def special_leave_plan(first, last, hol, absences, rng):
    """Sonderurlaub alle SPECIAL_LEAVE_EVERY Monate: Datum des Sonderurlaubs → Samstag davor
    (in der Vorwoche), an dem 4 bis 6 Std. gearbeitet wird.

    Die Monate zählen vom laufenden Monat (der von `last + 1`) rückwärts: 3, 9, 15 …
    Monate davor. Gewählt wird ein Werktag ohne Feiertag und andere Abwesenheit, dessen
    Samstag der Vorwoche im Zeitraum liegt und kein Feiertag ist."""
    today = last + dt.timedelta(days=1)
    current = today.year * 12 + today.month - 1
    out = {}
    back = SPECIAL_LEAVE_OFFSET
    while True:
        year, month0 = divmod(current - back, 12)
        start = dt.date(year, month0 + 1, 1)
        if start < first.replace(day=1):
            break
        end = dt.date(year + (month0 == 11), (month0 + 1) % 12 + 1, 1) - dt.timedelta(days=1)
        days = [start + dt.timedelta(days=i) for i in range((end - start).days + 1)]
        saturday = lambda d: d - dt.timedelta(days=d.weekday() + 2)
        candidates = [
            d for d in days
            if first <= saturday(d) and d <= last and d.weekday() < 5
            and d not in hol and d not in absences and saturday(d) not in hol
        ]
        # Bei vier oder fünf regulären Tagen passen mindestens vier zusätzliche
        # Samstagsstunden noch in das ±8-%-Band der gesamten Wochenansicht.
        candidates = [d for d in candidates if sum(
            saturday(d) - dt.timedelta(days=i) not in absences
            for i in range(1, 6)
        ) >= 4]
        if not candidates:
            raise NoFit(f"{start}: kein freier Samstag vor dem Sonderurlaub")
        d = rng.choice(candidates)
        out[d] = saturday(d)
        back += SPECIAL_LEAVE_EVERY
    return out


def absence_label(kind, half):
    return f"{kind} (halber Tag)" if half else kind


def period_for(today):
    """(erster Tag, letzter Tag): Erster des Monats 18 Monate vor dem aktuellen bis gestern."""
    months = today.year * 12 + today.month - 1 - MONTHS
    return dt.date(months // 12, months % 12 + 1, 1), today - dt.timedelta(days=1)


# ---------- Erwartete Zeiten und Regeln -----------------------------------------


@dataclass(frozen=True)
class Rules:
    weekly: int = WEEK_TARGET
    min_pause: int = MIN_PAUSE

    @property
    def daily(self):
        return self.weekly // 5


def rule_history(first):
    # Vier vollständige Wochen in Teilzeit, danach wieder die heutigen Regeln.
    start = monday_on_or_after(first) + dt.timedelta(weeks=16)
    return {dt.date.min: Rules(), start: Rules(35 * H, 20 * M),
            start + dt.timedelta(weeks=4): Rules()}


def rules_on(history, date):
    return history[max(d for d in history if d <= date)]


def target_on(history, absences, date):
    if date.weekday() >= 5:
        return 0
    target = rules_on(history, date).daily
    kind, half = absences.get(date, (None, False))
    if kind is None or kind == TIME_OFF:
        return target
    return target // 2 if half else 0


def shown(spans):
    """Erst jede angezeigte Uhrzeit auf Minuten kürzen, dann summieren."""
    return sum((t // M - f // M) * M for f, t in spans)


def signed_time(seconds):
    return ("+" if seconds >= 0 else "-") + f"{abs(seconds) // H}:{abs(seconds) % H // M:02d}"


def union(spans):
    out = []
    for f, t in sorted(spans):
        if out and f <= out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], t))
        else:
            out.append((f, t))
    return out


def fill_gaps(spans, min_pause):
    out = []
    for f, t in union(spans):
        if out and f - out[-1][1] < min_pause:
            out[-1] = (out[-1][0], max(out[-1][1], t))
        else:
            out.append((f, t))
    return out


def clip(spans, lo, hi):
    return [(max(f, lo), min(t, hi)) for f, t in spans if min(t, hi) > max(f, lo)]


class Day:
    def __init__(self, periods, blocks=(), kind=None, *, start=None, end=None,
                 breaks=(), expected=None, counting=None):
        self.periods = list(periods)
        self.blocks = list(blocks)
        self.kind = kind
        self.start, self.end = start, end
        self.breaks = list(breaks)
        self.counting = counting
        # Feste Fälle haben explizite Soll-Abschnitte. So müssen wir die
        # komplexen Korrekturregeln von Day::unframed_spans nicht nachbauen.
        self.expected = expected
        self.min_pause = MIN_PAUSE

    def shift(self, by):
        self.periods = [(f + by, t + by) for f, t in self.periods]
        self.blocks = [(f + by, t + by, n) for f, t, n in self.blocks]

    def first(self):
        return min([f for f, _ in self.periods] + [f for f, _, _ in self.blocks])

    def last(self):
        return max([t for _, t in self.periods] + [t for _, t, _ in self.blocks])

    def unframed(self):
        if self.expected is not None:
            return self.expected
        return fill_gaps(self.periods + [(f, t) for f, t, _ in self.blocks], self.min_pause)

    def spans(self):
        return clip(self.unframed(), *FRAME)

    def work(self):
        return shown(self.spans())

    def pause(self):
        spans = self.spans()
        return shown([(a[1], b[0]) for a, b in zip(spans, spans[1:])])

    def outside(self):
        all_ = self.unframed()
        out = clip(all_, 0, FRAME[0]) + clip(all_, FRAME[1], DAY)
        return [s for s in out if s[1] - s[0] >= M]

    def actual(self):
        return union(self.spans() + self.outside())


def warnings(days):
    """Vorprüfung für die Planung. Maßgeblich ist danach der echte Export."""
    out, prev = {}, None
    for d, day in sorted(days.items()):
        spans, found = day.actual(), set()
        work = sum(t - f for f, t in spans)
        pause = stretch = longest = 0
        for i, (f, t) in enumerate(spans):
            if i and f - spans[i - 1][1] >= 15 * M:
                pause += f - spans[i - 1][1]
                stretch = 0
            stretch += t - f
            longest = max(longest, stretch)
        if work > 9 * H and pause < 45 * M:
            found.add("Pause 45 Min.")
        elif work > 6 * H and pause < 30 * M:
            found.add("Pause 30 Min.")
        if longest > 6 * H and pause > 0:
            found.add("über 6 Std. am Stück")
        if work > MAX_WORK:
            found.add("über 10 Std.")
        if spans and prev is not None:
            rest = (d - prev[0]).days * DAY + spans[0][0] - prev[1]
            if rest < MIN_REST:
                found.add("Ruhezeit")
        if day.outside():
            found.add("außerhalb Rahmen")
        if day.spans() and d.weekday() >= 5:
            found.add("Wochenende")
        if found:
            out[d] = found
        if spans:
            prev = (d, spans[-1][1])
    return out


# ---------- Tage bauen ----------------------------------------------------------


def counts(lock, min_pause):
    """Zählt eine Sperre als Arbeitszeit? (kurz oder als Arbeit ohne Mac nachgetragen)"""
    _, dur, note = lock
    return note is not None or dur < min_pause


def build_day(start, work, locks, min_pause=MIN_PAUSE):
    """Perioden (entsperrt) und Arbeit ohne Mac für einen Tag.

    `work` ist die gezählte Arbeitszeit der Perioden samt der Sperren, die zählen.
    `locks` sind (Position in gezählter Arbeitszeit, Dauer, Notiz): Notiz None = normale
    Sperre (ab 15 Min. eine Pause), sonst als Arbeit ohne Mac nachgetragen."""
    periods, blocks, t, elapsed = [], [], start, 0
    for lock in sorted(locks, key=lambda l: l[0]):
        pos, dur, note = lock
        run = pos - elapsed
        assert run > 0, (start, work, locks)
        periods.append((t, t + run))
        if note is not None:
            blocks.append((t + run, t + run + dur, note))
        t += run + dur
        elapsed = pos + (dur if counts(lock, min_pause) else 0)
    assert work > elapsed, (start, work, locks)
    periods.append((t, t + (work - elapsed)))
    return periods, blocks


def free_pos(rng, lo, hi, dur, note, taken, min_pause, gap=30 * M):
    """Position für eine Sperre mit Abstand zu den anderen (oder None)."""
    if hi < lo:
        return None
    own = dur if counts((0, dur, note), min_pause) else 0
    for _ in range(50):
        pos = rng.randint(lo, hi)
        if all(
            pos > p + (d if counts((p, d, n), min_pause) else 0) + gap or pos + own + gap < p
            for p, d, n in taken
        ):
            return pos
    return None


def short_locks(rng, work, taken, min_pause):
    """0–3 kurze Sperren (3–12 Min.) über den Tag verteilt, nicht in der Nähe anderer Sperren."""
    out = []
    for _ in range(rng.randint(0, 3)):
        dur = rng.randint(3 * M, 12 * M) + rng.randint(0, 59)
        pos = free_pos(rng, 45 * M, work - 45 * M, dur, None, taken + out, min_pause)
        if pos is not None:
            out.append((pos, dur, None))
    return out


def normal_day(rng, work, variant, min_start, min_pause):
    """Ein Tag mit `work` gezählter Arbeitszeit; `variant` ist die Art der Arbeit ohne Mac,
    NO_BREAK (durchgearbeitet: keine Sperre ab 15 Min. – einziger Regelverstoß des Tages)
    oder None. Gibt None zurück, wenn die Art nicht in den Tag passt."""
    call = rng.randint(15, 40) * M if variant in ("call_morning", "call_evening") else 0
    pwork = work - call  # Arbeitszeit an den Perioden
    start = int(min(max(rng.gauss(8 * H, 35 * M), EARLIEST), 9 * H + 30 * M)) + rng.randint(0, 59)
    locks = []
    if variant == NO_BREAK:
        pass  # keine Mittags- und keine Kaffeepause, nur kurze Sperren
    elif work > 6 * H or rng.random() < 0.5:
        # Mittagspause gegen 12–13 Uhr; ab 9 Std. Arbeit mindestens 45 Min.
        lunch = rng.randint(45, 60) if work > 9 * H else rng.randint(30, 55)
        pos = min(max(12 * H + rng.randint(0, 50) * M - start, 3 * H), pwork - 2 * H)
        # Auch hinter der Mittagspause dürfen höchstens sechs Stunden liegen.
        pos = max(pos, pwork - 6 * H)
        locks.append((pos, lunch * M, None))
    if variant != NO_BREAK and work > 6 * H and rng.random() < 0.3:
        # Kaffeepause am Nachmittag (zählt als Pause)
        locks.append((int(pwork * 0.8), rng.randint(min_pause // M, 22) * M, None))
    if variant == "call_pause" or variant in LOCKED:
        if variant == "call_pause":
            dur, note = rng.randint(20, 35) * M + rng.randint(0, 59), "Telefonat"
        else:
            (lo, hi), note = LOCKED[variant]
            dur = rng.randint(lo, hi) * M
        pos = free_pos(rng, 75 * M, pwork - dur - 60 * M, dur, note, locks, min_pause)
        if pos is None:
            return None
        locks.append((pos, dur, note))
    locks += short_locks(rng, pwork, locks, min_pause)
    day = Day(*build_day(start, pwork, locks, min_pause), kind=variant)
    if variant == "call_morning":
        gap = rng.randint(20, 45) * M + rng.randint(0, 59)
        first = day.first()
        day.blocks.insert(0, (first - gap - call, first - gap, "Telefonat"))
    elif variant == "call_evening":
        gap = rng.randint(30, 75) * M + rng.randint(0, 59)
        last = day.last()
        day.blocks.append((last + gap, last + gap + call, rng.choice(["Telefonat", "Telefonat", "Meeting"])))
    # in die erlaubte Zeit schieben: nicht vor 7 Uhr bzw. vor Ende der Ruhezeit,
    # spätestens um 20 Uhr fertig
    lower = max(EARLIEST, min_start)
    if day.first() < lower:
        day.shift(lower - day.first() + rng.randint(0, 15 * M))
    if day.last() > LATEST_END:
        day.shift(-min(day.last() - LATEST_END, day.first() - lower))
    if day.last() > LATEST_END:
        return None
    # Ganze Sperren behalten die sekundengenauen Grenzen des Macs. Nur frei
    # eingetragene Telefonate außerhalb einer Sperre beginnen auf volle Minuten.
    if variant == "back_to_back":
        # Nur die Trennlinie innerhalb der Sperre wird auf volle Minuten gesetzt.
        (f, t, _), = day.blocks
        cut = rng.randint((f + M - 1) // M + 30, t // M - 20) * M
        day.blocks = [(f, cut, "Meeting"), (cut, t, "Telefonat")]
    elif variant in ("call_morning", "call_evening"):
        day.blocks = [(f // M * M, t // M * M, n) for f, t, n in day.blocks]
    return day


def saturday_day(rng, min_start, min_pause, work):
    """Arbeit am Samstag vor dem Sonderurlaub: 4 bis 6 Std. am Stück ab 9–10:30 Uhr (nach
    der Ruhezeit), höchstens von kurzen Sperren unter 15 Min. unterbrochen."""
    start = max(rng.randint(9 * H, 10 * H + 30 * M), min_start) + rng.randint(0, 59)
    locks = short_locks(rng, work, [], min_pause)
    return Day(*build_day(start, work, locks, min_pause), kind=SATURDAY, counting=COUNTED_FREE_DAY)


def special_day(rng, kind):
    """Tage mit Regelverstoß."""
    s = rng.randint(0, 59)
    if kind == "late_end":  # Ende 21:2x – zusammen mit "early_start" am Folgetag < 11 Std. Ruhe
        p = build_day(11 * H + 40 * M + s, 9 * H, [(4 * H, 45 * M + 13, None), (7 * H, 6 * M + 40, None)])
    elif kind == "early_start":
        p = build_day(7 * H + 4 * M + s, 8 * H, [(5 * H, 40 * M + 7, None)])
    elif kind == "after_22":
        p = build_day(13 * H + 40 * M + s, 8 * H + 30 * M, [(4 * H + 30 * M, 45 * M + 21, None)])
    elif kind == "before_7":
        p = build_day(6 * H + 12 * M + s, 8 * H + 40 * M, [(6 * H, 40 * M + 30, None)])
    elif kind == "pause_20":
        p = build_day(8 * H + 2 * M + s, 7 * H, [(4 * H, 20 * M + 15, None)])
    elif kind == "pause_30_long":
        p = build_day(7 * H + 30 * M + s, 9 * H + 20 * M, [(4 * H + 30 * M, 30 * M + 40, None), (2 * H, 8 * M, None)])
    else:
        raise ValueError(kind)
    return Day(*p, kind=kind)


# ---------- Zeitraum planen -----------------------------------------------------


class NoFit(Exception):
    """Ein Tag lässt sich mit diesem Startwert nicht regelkonform bauen."""


def place_specials(mondays, workdays, current):
    """Datum → Art des Regelverstoßes (Wunschtag, sonst ein anderer Tag der Woche).

    `current` ist der Montag der laufenden Woche; von ihm aus zählen die
    Sechs-Wochen-Abschnitte rückwärts, in denen sich die Verstöße wiederholen."""
    out = {}
    for monday in mondays:
        position = (monday - current).days // 7 % CYCLE
        for week, kinds, candidates in SPECIALS:
            if week != position:
                continue
            for wd in candidates:
                dates = [monday + dt.timedelta(days=wd + i) for i in range(len(kinds))]
                if all(d in workdays and d not in out and d.weekday() < 5 for d in dates):
                    out.update(zip(dates, kinds))
                    break
    return out


def scenarios():
    """Unabhängig festgelegte Zeitabschnitte für problematische Bedienfolgen."""
    def t(h, m=0):
        return h * H + m * M

    return {
        # Dieselbe Mittagssperre in drei Bearbeitungszuständen. Die Sollzeiten
        # sind bewusst unabhängig von der Berechnung des Generators.
        "automatic_pause": Day([(t(8), t(12) + 37), (t(13) + 12, t(17))],
                               expected=[(t(8), t(12) + 37), (t(13) + 12, t(17))]),
        "mixed_pause": Day([(t(8), t(10)), (t(13), t(17))], [(t(10), t(12), "Meeting")],
                           breaks=[(t(11, 45), t(12))],
                           expected=[(t(8), t(11, 45)), (t(13), t(17))]),
        "shortened_pause": Day([(t(8), t(12)), (t(13), t(17))],
                               [(t(12), t(12, 15), "Telefonat"), (t(12, 45), t(13), "Telefonat")],
                               expected=[(t(8), t(12, 15)), (t(12, 45), t(17))]),
        "manual": Day([], start=t(8), end=t(16, 30), breaks=[(t(12), t(12, 30))],
                      expected=[(t(8), t(12)), (t(12, 30), t(16, 30))]),
        "early_meeting": Day([], [(t(6), t(9), "Meeting")], start=t(6), end=t(14, 45),
                             breaks=[(t(6, 15), t(6, 35)), (t(12), t(12, 30))],
                             expected=[(t(6), t(6, 15)), (t(6, 35), t(12)), (t(12, 30), t(14, 45))]),
        "meeting_pause": Day([], [(t(8), t(16, 30), "Meeting")], breaks=[(t(12), t(12, 30))],
                             expected=[(t(8), t(12)), (t(12, 30), t(16, 30))]),
        "both_sides": Day([(t(8), t(18))], [(t(7, 30), t(8), "Telefonat"), (t(18), t(18, 30), "Meeting")],
                          start=t(9), end=t(17), breaks=[(t(12), t(12, 30))],
                          expected=[(t(7, 30), t(8)), (t(9), t(12)), (t(12, 30), t(17)), (t(18), t(18, 30))]),
        "start_only": Day([], [(t(7), t(7, 30), "Telefonat"), (t(14), t(15, 30), "Meeting")],
                          start=t(8), breaks=[(t(12), t(12, 30))],
                          expected=[(t(7), t(7, 30)), (t(8), t(12)), (t(12, 30), t(15, 30))]),
        "end_only": Day([], [(t(8, 30), t(10), "Meeting"), (t(17), t(17, 30), "Telefonat")],
                        end=t(16), breaks=[(t(12), t(12, 30))],
                        expected=[(t(8, 30), t(12)), (t(12, 30), t(16)), (t(17), t(17, 30))]),
        "midnight": Day([], start=t(13, 45), end=DAY, breaks=[(t(18), t(18, 45))],
                        expected=[(t(13, 45), t(18)), (t(18, 45), DAY)]),
        "actual_threshold": Day([(t(6), t(15, 45))], breaks=[(t(11, 30), t(12))],
                                expected=[(t(6), t(11, 30)), (t(12), t(15, 45))]),
        "long_stretch": Day([(t(8), t(14, 15)), (t(15), t(16, 45))]),
        "max_work": Day([(t(8), t(13)), (t(13, 45), t(19))]),
        "short_call": Day([(t(8), t(12)), (t(12, 45), t(16, 30))],
                          [(t(12), t(12, 10), "Telefonat")]),
        # Die erste Sperre ist bei 20 Minuten Mindestpause zu kurz.
        "part_time": Day([(t(8), t(10)), (t(10, 15), t(12)), (t(12, 30), t(15, 30))],
                         expected=[(t(8), t(12)), (t(12, 30), t(15, 30))]),
        "uncounted": Day([(t(10), t(12))], counting=UNCOUNTED_FREE_DAY, expected=[]),
        "seconds": Day([(t(11) + 10, t(11) + 50)], counting=COUNTED_FREE_DAY),
    }


def place_scenarios(weeks, history, specials, saturdays, hol, last):
    """Pro Woche höchstens ein fester Fall. Abwesenheiten haben Vorrang."""
    fixed = {}
    reserved = set()
    for kind, day in scenarios().items():
        day.kind = kind
        for monday, week in reversed(list(weeks.items())):
            if monday in reserved or monday + dt.timedelta(days=6) > last:
                continue
            if (rules_on(history, monday).min_pause > MIN_PAUSE) != (kind == "part_time"):
                continue
            if kind in ("seconds", "uncounted"):
                date = monday + dt.timedelta(days=5 if kind == "seconds" else 6)
                if date in saturdays or date in hol:
                    continue
            else:
                if kind == "part_time":
                    candidates = [d for d in week if d not in specials
                                  and specials.get(d - dt.timedelta(days=1)) != "after_22"]
                    if not candidates:
                        continue
                    date = candidates[0]
                elif len(week) < 4 or any(d in specials for d in week):
                    continue
                else:
                    wd = 4 if kind == "midnight" else 0 if kind in ("early_meeting", "actual_threshold") else 2
                    date = monday + dt.timedelta(days=wd)
                if date not in week or (kind == "midnight" and date + dt.timedelta(days=1) in saturdays):
                    continue
            fixed[date] = day
            reserved.add(monday)
            break
        else:
            raise NoFit(f"Kein freier Platz für {kind}")
    return fixed


def week_limits(target):
    """Zulässige ganze Minuten, nach innen gerundet."""
    return ((target * (100 - WEEK_TOLERANCE) + 100 * M - 1) // (100 * M) * M,
            target * (100 + WEEK_TOLERANCE) // (100 * M) * M)


def distribute(rng, total, bounds):
    """Restbudget so verteilen, dass es für die übrigen Tage immer reicht."""
    remaining = total
    for i, (lo, hi) in enumerate(bounds):
        rest = bounds[i + 1:]
        low = max(lo, remaining - sum(b for _, b in rest))
        high = min(hi, remaining - sum(a for a, _ in rest))
        wish = round(rng.gauss(remaining / (len(rest) + 1), H) / M) * M
        value = max(low, min(high, wish))
        yield value
        remaining -= value


def generate(first, last, seed):
    rng = random.Random(seed)
    history = rule_history(first)
    hol = set().union(*(holidays(y) for y in range(first.year, last.year + 1)))
    absences = plan_absences(first, last, hol, rng)
    special_leave = special_leave_plan(first, last, hol, absences, rng)
    for d in special_leave:
        absences[d] = (SPECIAL_LEAVE, False)
    saturdays = set(special_leave.values())
    half_days = {d for d, (_, half) in absences.items() if half}
    all_days = [first + dt.timedelta(days=i) for i in range((last - first).days + 1)]
    workdays = [d for d in all_days if d.weekday() < 5 and d not in absences]
    # Ein Krankheitsfall von zwei zusammenhängenden Arbeitstagen.
    sick = next(d for d in workdays if d.weekday() == 1 and d + dt.timedelta(days=1) in workdays)
    for d in (sick, sick + dt.timedelta(days=1)):
        absences[d] = (SICK, False)
        workdays.remove(d)

    weeks = {}
    for d in all_days:
        monday = d - dt.timedelta(days=d.weekday())
        week = weeks.setdefault(monday, [])
        if d in workdays:
            week.append(d)
    today = last + dt.timedelta(days=1)
    specials = place_specials([m for m in weeks if m >= first], set(workdays),
                              today - dt.timedelta(days=today.weekday()))
    fixed = place_scenarios(weeks, history, specials, saturdays, hol, last)
    for d, kind in specials.items():
        fixed[d] = special_day(rng, kind)

    # Bestehende Fälle auf die Quote anrechnen, dann die übrigen gleichmäßig verteilen.
    free = [d for d in workdays if d not in fixed]
    count = round(len(workdays) * WORK_SHARE) - sum(bool(day.blocks) for day in fixed.values())
    variants = VARIANTS[:]
    rng.shuffle(variants)
    picks = [rng.choice(free[i * len(free) // count:(i + 1) * len(free) // count]) for i in range(count)]
    away = dict(zip(picks, (variants * count)[:count]))
    free = [d for d in free if d not in away]
    count = round(len(workdays) * NO_BREAK_SHARE)
    no_break = {rng.choice(free[i * len(free) // count:(i + 1) * len(free) // count]) for i in range(count)}

    # Der Zeitausgleich belastet den Saldo, nicht das Budget für Anwesenheit.
    cost = sum(target_on(history, absences, d) for d, (kind, _) in absences.items() if kind == TIME_OFF)
    extra = cost / len(workdays)
    plan, saturday_work, account = {}, {}, 0
    for monday, week in weeks.items():
        in_week = lambda d: 0 <= (d - monday).days < 7
        daily = rules_on(history, monday).daily
        account -= daily * sum(1 for d, (k, _) in absences.items() if k == TIME_OFF and in_week(d))
        half = sorted(d for d in half_days if in_week(d))
        for d in half:
            plan[d] = daily // 2 + rng.randint(-10, 10) * M
        target = daily * len(week) + daily // 2 * len(half)
        low, high = week_limits(target)
        saturday = monday + dt.timedelta(days=5)
        if saturday in saturdays:
            # Wochenstunden enthalten den Samstag, der Saldo hingegen nicht.
            # Beide Größen sollen das anteilige Budget einhalten.
            max_extra = min(SATURDAY_WORK[1], high - low)
            if max_extra < SATURDAY_WORK[0]:
                raise NoFit(f"{saturday}: zu kurze Vorwoche für Samstagsarbeit")
            saturday_work[saturday] = rng.randint(SATURDAY_WORK[0] // M, max_extra // M) * M
            high -= saturday_work[saturday]
        # In sehr kurzen Wochen kann ein starrer Verstoß schon allein das
        # Wochenbudget sprengen. In diesem Fall hat das Wochenbudget Vorrang.
        while True:
            opened = [d for d in week if d not in fixed]
            bounds = []
            for d in opened:
                lo, hi = NO_BREAK_RANGE if d in no_break else WORK_RANGE
                if specials.get(d - dt.timedelta(days=1)) == "after_22":
                    hi = min(hi, 8 * H)
                bounds.append((lo, hi))
            used = sum(plan[d] for d in half) + sum(fixed[d].work() for d in week if d in fixed)
            lo = max(low - used, sum(a for a, _ in bounds))
            hi = min(high - used, sum(b for _, b in bounds))
            if lo <= hi:
                break
            removable = [d for d in week if d in specials and d in fixed]
            if not removable:
                raise NoFit(f"{monday}: Wochenbudget nicht erreichbar")
            for d in removable:
                del fixed[d]
        wish = rng.uniform(low, high) + extra * len(week) - .3 * account
        rest = min(hi, max(lo, round((wish - used) / M) * M))
        plan.update(zip(opened, distribute(rng, rest, bounds)))
        account += used + rest - target

    days, prev = {}, None
    for d in sorted(set(plan) | set(fixed) | saturdays):
        rules = rules_on(history, d)
        min_start = 0
        if prev is not None:
            min_start = prev[1] + MIN_REST - (d - prev[0]).days * DAY + rng.randint(5, 25) * M
        if d in fixed:
            day = fixed[d]
        elif d in saturdays:
            day = saturday_day(rng, min_start, rules.min_pause, saturday_work[d])
        else:
            variant = NO_BREAK if d in no_break else away.get(d)
            for _ in range(20):
                day = normal_day(rng, plan[d], variant, min_start, rules.min_pause)
                if day is not None:
                    break
            if day is None:
                raise NoFit(f"{d}: kein passender Tagesablauf für {variant}")
        day.min_pause = rules.min_pause
        days[d] = day
        actual = day.actual()
        if actual:
            prev = (d, actual[-1][1])
    return days, hol, absences, special_leave


def expected_warnings(days):
    out = {}
    for d, day in days.items():
        if day.kind in EXPECTED:
            out[d] = EXPECTED[day.kind]
    return out


def no_break_days(days):
    return [d for d in sorted(days) if days[d].kind == NO_BREAK]


def no_break_ok(days):
    """Tage ohne Pause bestehen aus einem einzigen tatsächlichen Abschnitt."""
    for d in no_break_days(days):
        spans = days[d].actual()
        if len(spans) != 1 or spans[0][1] - spans[0][0] <= 6 * H:
            return False
    return True


# ---------- Ausgabe -------------------------------------------------------------


def clock(s):
    return f"{s // 3600:02d}:{s % 3600 // 60:02d}:{s % 60:02d}"


def date_cell(d):
    return f"{WEEKDAYS[d.weekday()]}, {d:%d.%m.%Y}"


def write_markdown(out, days, absences, first, last, seed):
    out.write(f"# Tagwerk – Testdaten {first:%d.%m.%Y} bis {last:%d.%m.%Y}\n\n")
    out.write(f"Erzeugt mit testdata/generate_testdata.py (Startwert {seed}).\n\n")
    out.write("## Korrekturen\n\n")

    out.write("| Datum | Art | Von | Bis | Notiz |\n|:------|:----|:---:|:---:|:------|\n")
    for d in sorted(set(days) | set(absences)):
        if d in absences:
            out.write(f"| {date_cell(d)} | {KIND_ABSENCE} | – | – | {absence_label(*absences[d])} |\n")
        if d not in days:
            continue
        day = days[d]
        for label, value in (("Arbeitsbeginn", day.start), ("Feierabend", day.end)):
            if value is not None:
                out.write(f"| {date_cell(d)} | {label} | {clock(value)} | – | |\n")
        for f, t in day.breaks:
            out.write(f"| {date_cell(d)} | Pause | {clock(f)} | {clock(t)} | |\n")
        for f, t, note in day.blocks:
            out.write(f"| {date_cell(d)} | {KIND_WORK} | {clock(f)} | {clock(t)} | {note} |\n")
        if day.counting is not None:
            out.write(f"| {date_cell(d)} | {KIND_COUNTING} | – | – | {days[d].counting} |\n")
    out.write("\n## Erfasste Perioden\n\n| Datum | Von | Bis |\n|:------|:---:|:---:|\n")
    for d in sorted(days):
        for f, t in days[d].periods:
            out.write(f"| {date_cell(d)} | {clock(f)} | {clock(t)} |\n")


def weeks(days, absences, history):
    """Arbeit an Werktagen und Wochenenden sowie anteiliges Wochenbudget."""
    totals = {}
    for d, day in sorted(days.items()):
        week = d.isocalendar()[:2]
        work, weekend, target = totals.get(week, (0, 0, 0))
        if d.weekday() < 5:
            work += day.work()
            target += target_on(history, absences, d)
        else:
            weekend += day.work()
        totals[week] = work, weekend, target
    return totals


@dataclass
class Dataset:
    first: dt.date
    last: dt.date
    seed: int
    days: dict
    absences: dict
    special_leave: dict
    history: dict

    @property
    def dates(self):
        return sorted(set(self.days) | set(self.absences))

    def balance(self):
        # Zeitausgleichstage belasten das Konto. Wochenendarbeit zählt nicht.
        return sum((self.days[d].work() if d in self.days else 0)
                   - target_on(self.history, self.absences, d)
                   for d in self.dates if d.weekday() < 5)

    def write(self, out):
        write_markdown(out, self.days, self.absences, self.first, self.last, self.seed)

    def check(self):
        cases = {day.kind for day in self.days.values()}
        missing = (set(scenarios()) | set(VARIANTS)) - cases
        if missing:
            raise NoFit(f"Fehlende Testfälle: {sorted(missing)}")
        for i in range((self.last - self.first).days + 1):
            d = self.first + dt.timedelta(days=i)
            if d.weekday() < 5 and d not in self.days and d not in self.absences:
                raise NoFit(f"{d}: Werktag ohne Eintrag")
        for d, day in self.days.items():
            if day.kind == "back_to_back" and day.blocks[0][1] % M:
                raise NoFit(f"{d}: ungeeignete Trennzeit zwischen zwei Tätigkeiten")
            if day.kind in LOCKED or day.kind == "call_pause":
                gap = (day.blocks[0][0], day.blocks[-1][1])
                if gap not in [(a[1], b[0]) for a, b in zip(day.periods, day.periods[1:])]:
                    raise NoFit(f"{d}: Arbeit ohne Mac weicht von der Sperre ab")
            for f, t, _ in day.blocks:
                if t - f < MIN_WORK or any(f < b and a < t for a, b in day.periods):
                    raise NoFit(f"{d}: unpassende Grenzen für Arbeit ohne Mac")
        for week, (work, weekend, target) in weeks(self.days, self.absences, self.history).items():
            lo, hi = week_limits(target)
            if not lo <= work <= work + weekend <= hi:
                raise NoFit(f"{week}: Wochenbudget überschritten")
        found = warnings(self.days)
        expected = expected_warnings(self.days)
        if found != expected:
            d = next(d for d in sorted(found.keys() | expected.keys()) if found.get(d) != expected.get(d))
            raise NoFit(f"{d}: {found.get(d)} statt {expected.get(d)}")
        if not no_break_ok(self.days):
            raise NoFit("Unpassender Tag ohne Pause")

    def report(self):
        def log(text):
            print(text, file=sys.stderr)

        log(f"Zeitraum {self.first:%d.%m.%Y} bis {self.last:%d.%m.%Y}, Startwert {self.seed}")
        for d, rules in self.history.items():
            label = f"ab {d:%d.%m.%Y}" if d != dt.date.min else "zu Beginn"
            log(f"Regeln {label}: {rules.weekly // H} Std./Woche, Mindestpause {rules.min_pause // M} Min.")
        for (year, kw), (work, weekend, target) in sorted(weeks(self.days, self.absences, self.history).items()):
            if target:
                total = work + weekend
                log(f"  KW {kw:2d}/{year}: {clock(total)[:5]} h von {clock(target)[:5]} h ({(total / target - 1) * 100:+.1f} %)")
        log(f"Zeitkonto am Ende: {signed_time(self.balance())} h")
        log(f"{len(self.absences)} Abwesenheiten:")
        for d, absence in sorted(self.absences.items()):
            log(f"  {date_cell(d)}  {absence_label(*absence)}")
        for d, sat in sorted(self.special_leave.items()):
            log(f"Sonderurlaub {d:%d.%m.%Y}, Samstagsarbeit {sat:%d.%m.%Y}: {clock(self.days[sat].work())[:5]} h")
        weekdays = [day for d, day in self.days.items() if d.weekday() < 5]
        away = sum(bool(day.blocks) for day in weekdays)
        log(f"Arbeit ohne Mac an {away} von {len(weekdays)} Werktagen.")
        log(f"Über 6 Std. ohne Pause an {len(no_break_days(self.days))} Werktagen.")
        log("Feste Testfälle:")
        cases = scenarios()
        for d, day in sorted(self.days.items()):
            if day.kind in cases:
                log(f"  {date_cell(d)}  {day.kind}")
        log("Erwartete Hinweise:")
        for d, found in sorted(expected_warnings(self.days).items()):
            log(f"  {date_cell(d)}  {', '.join(sorted(found))}")


def dataset(today, seed=SEED):
    first, last = period_for(today)
    reason = None
    for attempt in range(seed, seed + 100):
        try:
            days, _, absences, special_leave = generate(first, last, attempt)
            result = Dataset(first, last, attempt, days, absences, special_leave, rule_history(first))
            result.check()
            return result
        except NoFit as error:
            reason = error
    raise NoFit(f"Nach 100 Versuchen keine passenden Testdaten. Letzter Fehler: {reason}")


def main():
    ap = argparse.ArgumentParser(description="Testdaten für Tagwerk als Markdown erzeugen.")
    ap.add_argument("--today", type=dt.date.fromisoformat, default=dt.date.today(), help="Stichtag JJJJ-MM-TT")
    ap.add_argument("--seed", type=int, default=SEED, help="Startwert des Zufallsgenerators")
    args = ap.parse_args()
    try:
        data = dataset(args.today, args.seed)
    except NoFit as error:
        sys.exit(str(error))
    data.write(sys.stdout)
    data.report()


if __name__ == "__main__":
    main()

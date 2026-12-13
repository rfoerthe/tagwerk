"""Baut die Test-DB in einem leeren Ordner und prüft Daten und Tagwerk-Exporte."""

import argparse
import csv
import datetime as dt
import io
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
from collections import Counter
from contextlib import closing

import generate_testdata as g


class Mismatch(Exception):
    """Erwartung der Testdaten und tatsächlicher Tagwerk-Stand weichen ab."""


def compare(label, actual, expected):
    if actual != expected:
        raise Mismatch(f"{label}: erwartet {expected!r}, erhalten {actual!r}")


def tagwerk(binary, directory, *args):
    result = subprocess.run([str(binary), *args], env=dict(os.environ, TAGWERK_DIR=str(directory)),
                            capture_output=True, encoding="utf-8")
    if result.returncode or "Übersprungen:" in result.stderr:
        raise Mismatch(f"Tagwerk {args[0]}: {result.stderr.strip()}")
    return result.stdout


def configuration(data):
    # Markdown überträgt Tagesdaten, aber keine Einstellungen oder Regelstände.
    # Wie Db::save_settings die aktuellen Werte auch in settings ablegen.
    rules = [("" if d == dt.date.min else d.isoformat(), r.min_pause, r.weekly, *g.FRAME, 31, 0)
             for d, r in sorted(data.history.items())]
    current = rules[-1]
    settings = [("min_work_s", g.MIN_WORK), ("min_pause_s", current[1]), ("weekly_target_s", current[2]),
                ("frame_from_s", current[3]), ("frame_to_s", current[4]), ("workdays", current[5])]
    return rules, settings


def configure(db, data):
    rules, settings = configuration(data)
    with db:
        db.executemany("INSERT INTO work_rules (valid_from,min_pause_s,weekly_target_s,frame_from_s,"
                       "frame_to_s,workdays,free_days_count) VALUES (?,?,?,?,?,?,?)", rules)
        db.executemany("INSERT INTO settings (key,value) VALUES (?,?)", settings)


def check_database(db, data):
    """Prüft auch unsichtbare Angaben, die in der CSV fehlen können."""
    compare("SQLite-Integrität", db.execute("PRAGMA integrity_check").fetchall(), [("ok",)])

    def rows(table, columns, expected):
        stored = Counter(db.execute(f"SELECT {columns} FROM {table}"))
        wanted = Counter(expected)
        if stored != wanted:
            raise Mismatch(f"{table}: fehlt {list((wanted - stored))[:2]}, unerwartet {list((stored - wanted))[:2]}")

    rules, settings = configuration(data)
    rows("settings", "key,value", settings)
    rows("work_rules", "valid_from,min_pause_s,weekly_target_s,frame_from_s,frame_to_s,workdays,free_days_count", rules)
    for table, field, columns in [("periods", "periods", "date,idx,from_s,to_s"),
                                  ("breaks", "breaks", "date,idx,from_s,to_s"),
                                  ("work_blocks", "blocks", "date,idx,from_s,to_s,note")]:
        rows(table, columns, ((str(d), i, *span) for d, day in data.days.items()
                              for i, span in enumerate(getattr(day, field))))
    rows("day_marks", "date,start_s,end_s",
         ((str(d), day.start, day.end) for d, day in data.days.items()
          if day.start is not None or day.end is not None))
    kinds = {g.VACATION: 1, g.SICK: 2, g.HOLIDAY: 3, g.TIME_OFF: 4, g.SPECIAL_LEAVE: 5}
    rows("absences", "date,kind,half",
         ((str(d), kinds[kind], int(half)) for d, (kind, half) in data.absences.items()))
    rows("auto_counting", "date,counts",
         ((str(d), int(day.counting == g.COUNTED_FREE_DAY)) for d, day in data.days.items() if day.counting))


def warning_kind(text):
    # Neue oder doppelte Hinweise dürfen nicht still verschwinden.
    for fragment, kind in [
        ("30 Min. Pause", "Pause 30 Min."), ("45 Min. Pause", "Pause 45 Min."),
        ("ohne Pause", "über 6 Std. am Stück"), ("mehr als 10 Std. am Tag", "über 10 Std."),
        ("Ruhezeit nur", "Ruhezeit"), ("Uhr außerhalb des Arbeitszeitrahmens", "außerhalb Rahmen"),
        ("Arbeit am Wochenende", "Wochenende"),
    ]:
        if fragment in text:
            return kind
    raise Mismatch(f"Unbekannter Hinweis: {text}")


def check_csv(text, data):
    rows = list(csv.DictReader(io.StringIO(text.lstrip("\ufeff")), delimiter=";"))
    compare("Tage im CSV", [r["Datum"] for r in rows], [d.strftime("%d.%m.%Y") for d in data.dates])
    expected = g.expected_warnings(data.days)
    count = 0
    for date, row in zip(data.dates, rows):
        day = data.days.get(date)
        actual = day.unframed() if day else []
        target = g.target_on(data.history, data.absences, date)
        work = day.work() if day else 0
        balance = ""
        if target or (day and day.spans() and date.weekday() < 5):
            balance = g.signed_time(work - target)
        corrected = date in data.absences or (day and (day.start is not None or day.end is not None
                                                        or day.blocks or day.breaks))
        fields = {
            "Beginn": g.clock(actual[0][0])[:5] if actual else "",
            "Ende": g.clock(actual[-1][1])[:5] if actual else "",
            "Arbeitszeit": g.signed_time(work)[1:],
            "Pausen": g.signed_time(day.pause() if day else 0)[1:],
            "Soll": g.signed_time(target)[1:],
            "Saldo": balance,
            "Abwesenheit": g.absence_label(*data.absences[date]) if date in data.absences else "",
            "Korrigiert": "ja" if corrected else "nein",
        }
        for field, value in fields.items():
            compare(f"{date} {field}", row[field], value)
        notices = [warning_kind(t) for t in row["Hinweise"].split(" | ") if t]
        compare(f"{date} Hinweise", sorted(notices), sorted(expected.get(date, ())))
        count += len(notices)
    return count


def verify(binary, directory, data):
    with closing(sqlite3.connect(directory / "tagwerk.db")) as db:
        check_database(db, data)
    args = ("--export", "--from", str(data.first), "--to", str(data.last), "--format")
    csv_text = tagwerk(binary, directory, *args, "csv")
    notices = check_csv(csv_text, data)
    md = tagwerk(binary, directory, *args, "md")
    summary = next((line for line in md.splitlines() if line.startswith("| **Summe:")), "")
    balance = g.signed_time(data.balance()).replace("-", "−")
    if not summary.endswith(f"**{balance} h** |"):
        raise Mismatch(f"Zeitkonto: {balance} h erwartet, Summenzeile {summary!r}")
    # Neuer, leerer Datenordner. Die Korrekturen müssen ohne Informationsverlust
    # über Markdown zurückkommen, auch der unter einer Pause liegende Termin.
    with tempfile.TemporaryDirectory() as tmp:
        other = Path(tmp)
        source = other / "export.md"
        source.write_text(md, encoding="utf-8")
        tagwerk(binary, other, "--import", str(source))
        with closing(sqlite3.connect(other / "tagwerk.db")) as db:
            configure(db, data)
            check_database(db, data)
        if tagwerk(binary, other, *args, "csv") != csv_text:
            raise Mismatch("CSV hat sich nach dem Markdown-Reimport geändert.")
    print(f"Geprüft: {len(data.dates)} Tage, {notices} Hinweise, Zeitkonto {balance} h. "
          "Alle acht Tabellen und der CSV-Export stimmen nach dem Reimport überein.")


def build(binary, directory, today, seed):
    data = g.dataset(today, seed)
    data.report()
    source = directory / "testdaten.md"
    with source.open("x", encoding="utf-8") as out:
        data.write(out)
    tagwerk(binary, directory, "--import", str(source))
    with closing(sqlite3.connect(directory / "tagwerk.db")) as db:
        configure(db, data)
    verify(binary, directory, data)


def check_existing(binary, directory, original):
    text = (original / "testdaten.md").read_text(encoding="utf-8")
    header = re.match(r"# Tagwerk – Testdaten .* bis (\d{2}\.\d{2}\.\d{4})\n\n.*\(Startwert (\d+)\)", text)
    if not header:
        raise Mismatch("Zeitraum oder Startwert fehlt in testdaten.md.")
    today = dt.datetime.strptime(header[1], "%d.%m.%Y").date() + dt.timedelta(days=1)
    data = g.dataset(today, int(header[2]))
    expected = io.StringIO()
    data.write(expected)
    if text != expected.getvalue():
        raise Mismatch("Markdown-Quelle entspricht nicht mehr der Generierung mit diesem Startwert.")
    # Tagwerk wechselt beim Öffnen in den WAL-Modus. Nur die Kopie öffnen.
    uri = (original / "tagwerk.db").resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as src, closing(sqlite3.connect(directory / "tagwerk.db")) as dst:
        src.backup(dst)
    verify(binary, directory, data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    parser.add_argument("--dir", required=True, type=Path, help="Leerer temporärer Ordner")
    parser.add_argument("--check", type=Path, help="Vorhandene Testdaten in einer Kopie prüfen")
    args = parser.parse_args()
    if any(args.dir.iterdir()):
        parser.error("Das Arbeitsverzeichnis muss leer sein.")
    try:
        if args.check:
            check_existing(args.bin.resolve(), args.dir.resolve(), args.check.resolve())
        else:
            build(args.bin.resolve(), args.dir.resolve(), dt.date.today(), g.SEED)
    except (Mismatch, g.NoFit, sqlite3.Error, OSError, KeyError) as error:
        sys.exit(f"Testdatenprüfung fehlgeschlagen: {error}")


if __name__ == "__main__":
    main()

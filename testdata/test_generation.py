"""Regressionstests mit dem echten Debug-Binary aus testdata/testdb.sh."""

import contextlib
import datetime as dt
import io
from pathlib import Path
import sqlite3
import tempfile
import unittest

import generate_testdata as g
import verify_testdata as verify


BINARY = Path(__file__).resolve().parents[1] / "target/debug/Tagwerk"


class TestGeneration(unittest.TestCase):
    def test_calendar_and_budget(self):
        for today in (dt.date(2024, 3, 1), dt.date(2025, 1, 1), dt.date(2026, 12, 13)):
            for seed in (g.SEED, 1, 42):
                with self.subTest(today=today, seed=seed):
                    data = g.dataset(today, seed)
                    self.assertLess(max(data.dates), today)
                    self.assertEqual(len(data.special_leave), 3)
                    self.assertEqual(len(data.history), 3)
                    for work, weekend, target in g.weeks(data.days, data.absences, data.history).values():
                        self.assertGreaterEqual(100 * work, 92 * target)
                        self.assertLessEqual(100 * (work + weekend), 108 * target)

    def test_actual_hours_and_display_minutes(self):
        d = dt.date(2025, 6, 2)
        days = {
            d: g.Day([(13 * g.H, 17 * g.H), (18 * g.H, 23 * g.H)]),
            d + dt.timedelta(days=1): g.Day([(9 * g.H, 16 * g.H), (17 * g.H, 18 * g.H)]),
        }
        self.assertEqual(g.warnings(days), {
            d: {"außerhalb Rahmen"},
            d + dt.timedelta(days=1): {"Ruhezeit", "über 6 Std. am Stück"},
        })
        self.assertEqual(g.shown([(59, 61), (125, 179)]), 60)
        self.assertEqual(g.warnings({d: g.scenarios()["actual_threshold"]})[d],
                         {"Pause 45 Min.", "außerhalb Rahmen"})

    def test_pause_fixtures_keep_original_lock_and_cover_distinct_corrections(self):
        data = g.dataset(dt.date(2026, 12, 13))
        cases = {day.kind: day for day in data.days.values()}
        auto = cases["automatic_pause"]
        self.assertEqual((auto.periods[0][1] % 60, auto.periods[1][0] % 60), (37, 12))
        self.assertEqual((auto.pause(), auto.work()), (g.H, 8 * g.H))
        mixed = cases["mixed_pause"]
        self.assertEqual(mixed.blocks[0][2], "Meeting")
        self.assertEqual(mixed.breaks[0][1], mixed.blocks[0][1])
        self.assertEqual(mixed.pause(), 75 * g.M)
        shorter = cases["shortened_pause"]
        self.assertEqual(shorter.periods[1][0] - shorter.periods[0][1], g.H)
        self.assertEqual(shorter.pause(), 30 * g.M)
        self.assertEqual(len(shorter.blocks), 2)

    def test_partial_import_is_an_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "conflict.md"
            path.write_text(
                "## Korrekturen\n"
                "| 02.06.2025 | Arbeit ohne Mac | 11:00 | 14:00 | Meeting |\n"
                "| 02.06.2025 | Arbeit ohne Mac | 12:00 | 12:30 | Telefonat |\n"
                "## Erfasste Perioden\n"
                "| 03.06.2025 | 08:00 | 12:00 |\n", encoding="utf-8")
            with self.assertRaisesRegex(verify.Mismatch, "Übersprungen"):
                verify.tagwerk(BINARY, tmp, "--import", str(path))

    def test_recheck_detects_changed_source_and_missing_pause(self):
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as copy:
            base = Path(tmp)
            with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
                verify.build(BINARY, base, dt.date(2025, 1, 1), g.SEED)
            source = base / "testdaten.md"
            original = source.read_bytes()
            source.write_bytes(original + b"\n")
            with self.assertRaisesRegex(verify.Mismatch, "Markdown-Quelle"):
                verify.check_existing(BINARY, Path(copy), base)
            source.write_bytes(original)
            with contextlib.closing(sqlite3.connect(base / "tagwerk.db")) as db, db:
                db.execute("DELETE FROM breaks")
            with self.assertRaisesRegex(verify.Mismatch, "breaks"):
                verify.check_existing(BINARY, Path(copy), base)

    def test_wrong_warning_or_balance_is_an_error(self):
        data = g.dataset(dt.date(2025, 1, 1))
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            path = base / "days.md"
            with path.open("w", encoding="utf-8") as out:
                data.write(out)
            verify.tagwerk(BINARY, base, "--import", str(path))
            with contextlib.closing(sqlite3.connect(base / "tagwerk.db")) as db:
                verify.configure(db, data)
            text = verify.tagwerk(BINARY, base, "--export", "--from", str(data.first),
                                  "--to", str(data.last), "--format", "csv")
            verify.check_csv(text, data)
            with self.assertRaisesRegex(verify.Mismatch, "Hinweise"):
                verify.check_csv(text.replace("45 Min. Pause", "30 Min. Pause", 1), data)
            with self.assertRaisesRegex(verify.Mismatch, "Saldo"):
                verify.check_csv(text.replace(";-7:48;", ";-7:47;", 1), data)


if __name__ == "__main__":
    unittest.main()

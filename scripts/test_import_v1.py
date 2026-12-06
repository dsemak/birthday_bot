"""Tests of scripts/import-v1.py: python3 -m unittest scripts/test_import_v1.py"""

import datetime
import hashlib
import importlib.util
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from zoneinfo import ZoneInfo

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCRIPT = os.path.join(ROOT, "scripts", "import-v1.py")
MIGRATION = os.path.join(ROOT, "migrations", "0001_init.sql")
FIXTURES = os.path.join(ROOT, "testdata", "import_v1")

# The table as sqlx creates it; the checksum is SHA-384 of the migration SQL.
SQLX_MIGRATIONS = """
CREATE TABLE _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
"""


def load_script():
    spec = importlib.util.spec_from_file_location("import_v1", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def moscow_today():
    return datetime.datetime.now(ZoneInfo("Europe/Moscow")).date()


class ImportV1Test(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.tmp.name, "bot.sqlite")
        with open(MIGRATION, "rb") as f:
            sql = f.read()
        conn = sqlite3.connect(self.db)
        conn.executescript(sql.decode("utf-8"))
        conn.executescript(SQLX_MIGRATIONS)
        conn.execute(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) "
            "VALUES (1, 'init', 1, ?, 0)",
            (hashlib.sha384(sql).digest(),),
        )
        conn.commit()
        conn.close()

    def tearDown(self):
        self.tmp.cleanup()

    def reset(self):
        self.tearDown()
        self.setUp()

    def run_script(self, fixture, *flags, db=None):
        return subprocess.run(
            [sys.executable, SCRIPT, "--db", db or self.db, "--file", os.path.join(FIXTURES, fixture), *flags],
            capture_output=True,
            text=True,
            timeout=60,
        )

    def query(self, sql, *params):
        conn = sqlite3.connect(self.db)
        try:
            return conn.execute(sql, params).fetchall()
        finally:
            conn.close()

    def assert_imported(self, result):
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_states_and_default_waiting_policy(self):
        result = self.run_script("states.json")
        self.assert_imported(result)
        chats = self.query(
            "SELECT chat_id, kind, status, notifications_enabled, timezone, notify_minute, "
            "feb29_policy, language, template, origin FROM chats ORDER BY chat_id"
        )
        self.assertEqual(
            chats,
            [
                (-1001000000001, "supergroup", "active", 0, "Europe/Moscow", 600, "feb28", "ru", None, "legacy"),
                (-42, "group", "active", 0, "Europe/Moscow", 600, "feb28", "ru", None, "legacy"),
                (101, "private", "active", 1, "Europe/Moscow", 600, "feb28", "ru", None, "legacy"),
                (102, "private", "active", 1, "Europe/Moscow", 600, "feb28", "ru", None, "legacy"),
                (103, "private", "active", 0, "Europe/Moscow", 600, "feb28", "ru", None, "legacy"),
            ],
        )
        self.assertEqual(self.query("SELECT COUNT(*) FROM notify_offsets WHERE days_before = 0"), [(5,)])
        rows = self.query(
            "SELECT chat_id, name, name_key, day, month, year, source, username, status, "
            "review_reason, warnings, date_set_at, created_by FROM birthdays ORDER BY id"
        )
        self.assertEqual(
            rows,
            [
                (101, "Test Alpha", "test alpha", 5, 3, None, "legacy", "alpha_user", "ok", None, None, 0, None),
                (101, "Test Beta", "test beta", 17, 11, 1990, "legacy", None, "ok", None, None, 0, None),
                (-1001000000001, "Test Gamma", "test gamma", 29, 2, None, "legacy", None, "ok", None, None, 0, None),
                (102, "Test Delta", "test delta", 1, 1, None, "legacy", None, "ok", None, None, 0, None),
            ],
        )
        self.assertIn(
            "chats: 5 (Active 1, Disabled 1, WaitingJson 1, WaitingBirthday 1, WaitingRemoving 1)",
            result.stdout,
        )
        self.assertIn("chats with reminders on: 2", result.stdout)

    def test_waiting_policies(self):
        for policy, enabled in (("enable", [-42, 101, 102, 103]), ("disable", [101])):
            with self.subTest(policy=policy):
                self.reset()
                self.assert_imported(self.run_script("states.json", "--waiting-policy", policy))
                rows = self.query("SELECT chat_id FROM chats WHERE notifications_enabled = 1 ORDER BY chat_id")
                self.assertEqual([r[0] for r in rows], enabled)

    def test_needs_review_and_exact_duplicate(self):
        result = self.run_script("review.json")
        self.assert_imported(result)
        rows = self.query(
            "SELECT name, day, month, year, username, status, review_reason, warnings "
            "FROM birthdays ORDER BY id"
        )
        self.assertEqual(
            rows,
            [
                ("Test Epsilon", None, None, None, None, "needs_review", "date_invalid", None),
                ("(без имени)", 2, 2, None, None, "needs_review", "name_empty", None),
                ("Test Zeta", 3, 3, None, None, "ok", None, "year_future,username_invalid"),
                ("Test Eta", 4, 4, None, None, "ok", None, None),
                ("see t.me", None, None, None, None, "needs_review", "name_charset", None),
            ],
        )
        self.assertIn("records: 6 (ok 2, needs_review 3, exact duplicates 1)", result.stdout)
        self.assertIn("needs_review by reason: date_invalid 1, name_charset 1, name_empty 1", result.stdout)
        self.assertIn("warnings: username_invalid 1, year_future 1", result.stdout)

    def test_structural_errors_exit_2_without_writing(self):
        for fixture in ("unknown_state.json", "duplicate_chat_key.json", "record_name_not_string.json"):
            with self.subTest(fixture=fixture):
                result = self.run_script(fixture)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("$.map", result.stderr)
                self.assertNotIn("Test", result.stderr)
                self.assertNotIn("Sleeping", result.stderr)
                self.assertEqual(self.query("SELECT COUNT(*) FROM chats"), [(0,)])

    def test_every_structural_fixture_exits_2(self):
        directory = os.path.join(FIXTURES, "structure")
        for name in sorted(os.listdir(directory)):
            with self.subTest(fixture=name):
                result = self.run_script(os.path.join("structure", name))
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("$", result.stderr)
                self.assertEqual(self.query("SELECT COUNT(*) FROM chats"), [(0,)])

    def test_structural_error_names_the_path(self):
        self.assertIn('$.map["301"][0]', self.run_script("unknown_state.json").stderr)
        self.assertIn('$.map["401"]', self.run_script("duplicate_chat_key.json").stderr)
        self.assertIn(
            '$.map["501"][1].birthdays[0].name', self.run_script("record_name_not_string.json").stderr
        )

    def test_non_empty_database_exits_3(self):
        self.assert_imported(self.run_script("states.json"))
        result = self.run_script("review.json")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertEqual(self.query("SELECT COUNT(*) FROM chats"), [(5,)])

    def test_missing_or_unmigrated_database_exits_3(self):
        missing = os.path.join(self.tmp.name, "missing.sqlite")
        self.assertEqual(self.run_script("states.json", db=missing).returncode, 3)
        self.assertFalse(os.path.exists(missing))
        conn = sqlite3.connect(self.db)
        conn.execute("DELETE FROM _sqlx_migrations")
        conn.commit()
        conn.close()
        self.assertEqual(self.run_script("states.json").returncode, 3)

    def test_dry_run_writes_nothing(self):
        dry = self.run_script("review.json", "--dry-run")
        self.assert_imported(dry)
        self.assertIn("dry run", dry.stdout)
        self.assertEqual(self.query("SELECT COUNT(*) FROM chats"), [(0,)])
        self.assertEqual(self.query("SELECT COUNT(*) FROM birthdays"), [(0,)])
        real = self.run_script("review.json")
        self.assert_imported(real)
        self.assertEqual(dry.stdout.splitlines()[1:], real.stdout.splitlines()[1:])

    def test_last_processed_date(self):
        for flags, delta in (((), 1), (("--already-sent-today",), 0)):
            with self.subTest(flags=flags):
                self.reset()
                before = moscow_today()
                self.assert_imported(self.run_script("states.json", *flags))
                after = moscow_today()
                dates = {r[0] for r in self.query("SELECT last_processed_date FROM chats")}
                expected = {(d - datetime.timedelta(days=delta)).isoformat() for d in (before, after)}
                self.assertEqual(len(dates), 1)
                self.assertTrue(dates <= expected, (dates, expected))

    def test_output_has_no_personal_data(self):
        for fixture in ("states.json", "review.json"):
            with self.subTest(fixture=fixture):
                self.reset()
                result = self.run_script(fixture)
                self.assert_imported(result)
                with open(os.path.join(FIXTURES, fixture), encoding="utf-8") as f:
                    backup = json.load(f)
                output = result.stdout + result.stderr
                for _, chat in backup["map"].values():
                    for record in chat["birthdays"]:
                        for field in ("name", "date", "username"):
                            value = record[field].strip()
                            if len(value) >= 4:
                                self.assertNotIn(value, output)


class RulesTest(unittest.TestCase):
    """The soft v1 profile mirrors src/domain (name, date, username)."""

    @classmethod
    def setUpClass(cls):
        cls.m = load_script()

    def test_names(self):
        classify = self.m.classify_name
        self.assertEqual(classify(" Иван\nПетров "), ("Иван Петров", None, None))
        self.assertEqual(classify(" \n ")[1], "name_empty")
        for bad in ("a/b", "a@b", "example.com", "Ив​ан", "é" * 1 + "́" * 16):
            self.assertEqual(classify(bad)[1], "name_charset", repr(bad))
        for fine in ("И.И. Петров", "Мама ❤️", "👨‍👩‍👧 Семья", "🇷🇺 Флаг", "O'Brien"):
            self.assertEqual(classify(fine)[1:], (None, None), repr(fine))
        self.assertEqual(classify("я" * 65)[2], "name_long")
        self.assertEqual(classify("я" * 256)[1:], (None, "name_long"))
        self.assertEqual(classify("я" * 257)[1], "name_too_long")
        self.assertEqual(classify("👨‍👩‍👧" * 64)[1:], (None, None))
        self.assertEqual(self.m.name_key("  Иван   ПЕТРОВ "), "иван петров")

    def test_hidden_characters_and_links(self):
        classify = self.m.classify_name
        for bad in (
            "example\u0301.com", "t\u0301.me", "example\u200d.com", "a\u200c.com",
            "\u3164", "Иван \u3164", "\uffa0", "Иван\u115f", "Ан\u200dна", "Ан\u200cна",
            "Anna\u200d", "Ан\u034fна", "Anna\U000e0041", "Иван\U000e0001", "Иван\ufe01",
            "Иван\ufe0f", "1\ufe0f", "Иван\U000e0100", "Иван\xad", "🏴\U000e0067\U000e0062",
            "Иван\x07", "И\u202eв",
        ):
            self.assertEqual(classify(bad)[1], "name_charset", repr(bad))
        for fine in ("می\u200cخواهم", "क्\u200dष", "👨\u200d👩\u200d👧", "葛\U000e0100城", "a_b", "Иван!"):
            self.assertEqual(classify(fine)[1], None, repr(fine))
        self.assertEqual(classify("a" + "\u0301" * 15)[1], None)
        self.assertEqual(classify("a" + "\u0301" * 16)[1], "name_charset")

    def test_dates(self):
        classify = self.m.classify_date
        self.assertEqual(classify("25-09", 2026), (25, 9, None, None, None))
        self.assertEqual(classify(" 25.09.1990 ", 2026), (25, 9, 1990, None, None))
        self.assertEqual(classify("25/09/2030", 2026), (25, 9, None, None, "year_future"))
        self.assertEqual(classify("29-02-2023", 2026), (29, 2, None, None, "year_invalid"))
        self.assertEqual(classify("01-01-1850", 2026), (1, 1, None, None, "year_invalid"))
        self.assertEqual(classify("  ", 2026)[3], "date_empty")
        for bad in ("12-25", "31-04", "00-01", "1-2-3-4", "01.01-1990", "٠١-٠١", "0101", "1-1-90", "a-b"):
            self.assertEqual(classify(bad, 2026)[3], "date_invalid", bad)

    def test_usernames(self):
        classify = self.m.classify_username
        self.assertEqual(classify(" "), (None, None))
        self.assertEqual(classify("@"), (None, None))
        self.assertEqual(classify("@ivan_petrov"), ("ivan_petrov", None))
        for bad in ("ivan", "a" * 33, "ivan petrov", "иван_петров", "@@ivan_"):
            self.assertEqual(classify(bad), (None, "username_invalid"), bad)


if __name__ == "__main__":
    unittest.main()

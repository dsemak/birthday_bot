#!/usr/bin/env python3
"""Import a v1 backup.json into an empty v2 database.

The database must already be created by `birthday_bot migrate`. Everything is
written in one transaction; `--dry-run` rolls it back. Output and error
messages carry numbers, codes and JSON paths only, never names, dates or
usernames from the file.

Exit codes: 0 success, 1 I/O or database error, 2 invalid command line or
file structure, 3 database missing, not migrated or not empty.
"""

import argparse
import calendar
import datetime
import json
import os
import sqlite3
import sys
import time
import unicodedata
import urllib.parse
from collections import Counter
from zoneinfo import ZoneInfo

EXIT_FAILURE = 1
EXIT_USAGE = 2
EXIT_DB = 3

MAX_FILE_BYTES = 64 * 1024 * 1024
STATES = ("Active", "Disabled", "WaitingJson", "WaitingBirthday", "WaitingRemoving")
WAITING_POLICIES = ("enable-if-nonempty", "enable", "disable")

# v1 sent at 10:00 Moscow time; imported chats keep that.
LEGACY_TZ = "Europe/Moscow"
LEGACY_NOTIFY_MINUTE = 600
SUPERGROUP_ID_BOUND = -1_000_000_000_000
EMPTY_NAME_PLACEHOLDER = "(без имени)"

NAME_MAX_GRAPHEMES = 64
LEGACY_NAME_MAX_GRAPHEMES = 256
NAME_MAX_CHARS_PER_GRAPHEME = 16
USERNAME_MIN_LEN, USERNAME_MAX_LEN = 5, 32
YEAR_MIN = 1900
I64_MIN, I64_MAX = -(2**63), 2**63 - 1

# Unicode White_Space, as used by Rust `str::trim` and `split_whitespace`
# (Python's `str.split()` also splits on U+001C..U+001F).
WHITESPACE = frozenset(
    "\t\n\x0b\x0c\r \x85\xa0       "
    "         　"
)

ZWJ, ZWNJ, KEYCAP = "‍", "‌", "⃣"
BLACK_FLAG, CANCEL_TAG = "\U0001f3f4", "\U000e007f"

# Copies of the tables in src/domain/text.rs.
ALWAYS_INVISIBLE = (
    (0xAD, 0xAD), (0x34F, 0x34F), (0x61C, 0x61C), (0x115F, 0x1160),
    (0x17B4, 0x17B5), (0x180B, 0x180F), (0x200B, 0x200B), (0x200E, 0x200F),
    (0x202A, 0x202E), (0x2060, 0x206F), (0x3164, 0x3164), (0xFE00, 0xFE0D),
    (0xFEFF, 0xFEFF), (0xFFA0, 0xFFA0), (0xFFF0, 0xFFFB), (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A), (0xE0000, 0xE001F), (0xE0080, 0xE00FF),
    (0xE01F0, 0xE0FFF),
)
LATIN_GREEK_CYRILLIC = (
    (0x0000, 0x02AF), (0x0370, 0x052F), (0x1C80, 0x1C8F), (0x1D00, 0x1DBF),
    (0x1E00, 0x1FFF), (0x2C60, 0x2C7F), (0x2DE0, 0x2DFF), (0xA640, 0xA69F),
    (0xA720, 0xA7FF), (0xAB30, 0xAB6F), (0xFB00, 0xFB06), (0xFF21, 0xFF5A),
)
CJK_IDEOGRAPHS = ((0x3400, 0x4DBF), (0x4E00, 0x9FFF), (0xF900, 0xFAFF), (0x20000, 0x3FFFF))
EXTENDED_PICTOGRAPHIC = (
    (0x00A9, 0x00A9), (0x00AE, 0x00AE), (0x203C, 0x203C), (0x2049, 0x2049),
    (0x2122, 0x2122), (0x2139, 0x2139), (0x2194, 0x2199), (0x21A9, 0x21AA),
    (0x231A, 0x231B), (0x2328, 0x2328), (0x2388, 0x2388), (0x23CF, 0x23CF),
    (0x23E9, 0x23F3), (0x23F8, 0x23FA), (0x24C2, 0x24C2), (0x25AA, 0x25AB),
    (0x25B6, 0x25B6), (0x25C0, 0x25C0), (0x25FB, 0x25FE), (0x2600, 0x2605),
    (0x2607, 0x2612), (0x2614, 0x2685), (0x2690, 0x2705), (0x2708, 0x2712),
    (0x2714, 0x2714), (0x2716, 0x2716), (0x271D, 0x271D), (0x2721, 0x2721),
    (0x2728, 0x2728), (0x2733, 0x2734), (0x2744, 0x2744), (0x2747, 0x2747),
    (0x274C, 0x274C), (0x274E, 0x274E), (0x2753, 0x2755), (0x2757, 0x2757),
    (0x2763, 0x2767), (0x2795, 0x2797), (0x27A1, 0x27A1), (0x27B0, 0x27B0),
    (0x27BF, 0x27BF), (0x2934, 0x2935), (0x2B05, 0x2B07), (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50), (0x2B55, 0x2B55), (0x3030, 0x3030), (0x303D, 0x303D),
    (0x3297, 0x3297), (0x3299, 0x3299), (0x1F000, 0x1F0FF), (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F), (0x1F16C, 0x1F171), (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E), (0x1F191, 0x1F19A), (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F), (0x1F21A, 0x1F21A), (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A), (0x1F23C, 0x1F23F), (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D), (0x1F546, 0x1F64F), (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F), (0x1F7D5, 0x1F7FF), (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F), (0x1F85A, 0x1F85F), (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF), (0x1F90C, 0x1F93A), (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF), (0x1FC00, 0x1FFFD),
)


class StructureError(Exception):
    """The file is not a v1 backup; the message names a JSON path only."""

    def __init__(self, path, problem):
        super().__init__(f"{path}: {problem}")


class DbNotReady(Exception):
    """The database is missing, not migrated or not empty."""


class Obj(list):
    """A JSON object as a list of (key, value) pairs: keeps duplicate keys."""


def in_ranges(c, ranges):
    cp = ord(c)
    return any(lo <= cp <= hi for lo, hi in ranges)


# --- text rules (mirror src/domain/name.rs and src/domain/text.rs) -----------


def trim(s):
    start, end = 0, len(s)
    while start < end and s[start] in WHITESPACE:
        start += 1
    while end > start and s[end - 1] in WHITESPACE:
        end -= 1
    return s[start:end]


def normalize_whitespace(s):
    words, word = [], []
    for c in s:
        if c in WHITESPACE:
            if word:
                words.append("".join(word))
                word = []
        else:
            word.append(c)
    if word:
        words.append("".join(word))
    return " ".join(words)


def name_key(name):
    # Python's lower() and Rust's to_lowercase() both use the full Unicode
    # mapping; they can differ only where their Unicode versions differ.
    return normalize_whitespace(name).lower()


def is_pictographic(c):
    return in_ranges(c, EXTENDED_PICTOGRAPHIC)


def is_regional_indicator(c):
    return "\U0001f1e6" <= c <= "\U0001f1ff"


# Grapheme_Cluster_Break values that unicodedata does not expose.
SPACING_MARKS_LO = "\u0e33\u0eb3"  # Thai and Lao SARA AM
PREPEND = (
    (0x0600, 0x0605), (0x06DD, 0x06DD), (0x070F, 0x070F), (0x0890, 0x0891),
    (0x08E2, 0x08E2), (0x0D4E, 0x0D4E), (0x110BD, 0x110BD), (0x110CD, 0x110CD),
    (0x111C2, 0x111C3), (0x1193F, 0x1193F), (0x11941, 0x11941), (0x11A3A, 0x11A3A),
    (0x11A84, 0x11A89), (0x11D46, 0x11D46), (0x11F02, 0x11F02),
)


def hangul_type(c):
    cp = ord(c)
    if 0x1100 <= cp <= 0x115F or 0xA960 <= cp <= 0xA97C:
        return "L"
    if 0x1160 <= cp <= 0x11A7 or 0xD7B0 <= cp <= 0xD7C6:
        return "V"
    if 0x11A8 <= cp <= 0x11FF or 0xD7CB <= cp <= 0xD7FB:
        return "T"
    if 0xAC00 <= cp <= 0xD7A3:
        return "LV" if (cp - 0xAC00) % 28 == 0 else "LVT"
    return None


def extends_cluster(cluster, c):
    """Approximation of extended grapheme clusters (UAX #29) without a
    library. Breaks are taken from unicodedata categories plus the small
    tables above; the Unicode versions of Python and of the Rust crate may
    differ, so exotic names can be split differently."""
    last = cluster[-1]
    if unicodedata.category(c) in ("Mn", "Me", "Mc") or c in SPACING_MARKS_LO:
        return True
    if c in (ZWJ, ZWNJ) or "\U0001f3fb" <= c <= "\U0001f3ff" or "\U000e0020" <= c <= "\U000e007f":
        return True
    if in_ranges(last, PREPEND) and not is_control(c) and c not in WHITESPACE:
        return True
    pair = (hangul_type(last), hangul_type(c))
    if pair[0] == "L" and pair[1] in ("L", "V", "LV", "LVT"):
        return True
    if pair[0] in ("LV", "V") and pair[1] in ("V", "T"):
        return True
    if pair[0] in ("LVT", "T") and pair[1] == "T":
        return True
    if last == ZWJ and is_pictographic(c) and is_pictographic(cluster[0]):
        return True
    return len(cluster) == 1 and is_regional_indicator(cluster) and is_regional_indicator(c)


def graphemes(s):
    clusters = []
    for c in s:
        if clusters and extends_cluster(clusters[-1], c):
            clusters[-1] += c
        else:
            clusters.append(c)
    return clusters


def is_control(c):
    return unicodedata.category(c) == "Cc"


def is_alphanumeric(c):
    # Rust: Alphabetic or Numeric; isalpha() misses Other_Alphabetic marks,
    # which never start a cluster here.
    return c.isalpha() or unicodedata.category(c) in ("Nd", "Nl", "No")


def looks_like_link(name):
    bases = [g[0] for g in graphemes(name)]
    return any(
        is_alphanumeric(a) and dot == "." and is_alphanumeric(b) and is_alphanumeric(c)
        for a, dot, b, c in zip(bases, bases[1:], bases[2:], bases[3:])
    )


def uses_joiners(c):
    return c.isalpha() and not in_ranges(c, LATIN_GREEK_CYRILLIC)


def grapheme_has_hidden(g):
    base = g[0]
    context_invisible = (ZWJ, ZWNJ, "︎", "️")

    def is_context(c):
        return c in context_invisible or "\U000e0020" <= c <= "\U000e007f" or "\U000e0100" <= c <= "\U000e01ef"

    if in_ranges(base, ALWAYS_INVISIBLE) or is_context(base):
        return True
    pictographic = is_pictographic(base)
    joiners = uses_joiners(base)
    keycap = (base.isascii() and (base.isdigit() or base in "#*")) and KEYCAP in g
    flag_tags = base == BLACK_FLAG and g.endswith(CANCEL_TAG)
    for c in g[1:]:
        if in_ranges(c, ALWAYS_INVISIBLE):
            return True
        if c == ZWJ and not (pictographic or joiners):
            return True
        if c == ZWNJ and not joiners:
            return True
        if c in ("︎", "️") and not (pictographic or keycap):
            return True
        if "\U000e0020" <= c <= "\U000e007f" and not flag_tags:
            return True
        if "\U000e0100" <= c <= "\U000e01ef" and not in_ranges(base, CJK_IDEOGRAPHS):
            return True
    return False


def classify_name(raw):
    """Soft v1 name profile: (name, review_reason, warning)."""
    name = normalize_whitespace(raw)
    if not name:
        return EMPTY_NAME_PLACEHOLDER, "name_empty", None
    dangerous = (
        any(is_control(c) or in_ranges(c, ALWAYS_INVISIBLE) or c in "/@" for c in name)
        or looks_like_link(name)
    )
    clusters = graphemes(name)
    if not dangerous:
        dangerous = any(grapheme_has_hidden(g) or len(g) > NAME_MAX_CHARS_PER_GRAPHEME for g in clusters)
    if dangerous:
        return name, "name_charset", None
    if len(clusters) > LEGACY_NAME_MAX_GRAPHEMES:
        return name, "name_too_long", None
    if len(clusters) > NAME_MAX_GRAPHEMES:
        return name, None, "name_long"
    return name, None, None


# --- date and username (mirror src/domain/date.rs and username.rs) -----------


def parse_digits(s, min_len, max_len):
    if min_len <= len(s) <= max_len and all(c in "0123456789" for c in s):
        return int(s)
    return None


def classify_date(raw, current_year):
    """Soft v1 date profile: (day, month, year, review_reason, warning)."""
    s = trim(raw)
    if not s:
        return None, None, None, "date_empty", None
    invalid = (None, None, None, "date_invalid", None)
    if any(unicodedata.category(c) in ("Nd", "Nl", "No") and c not in "0123456789" for c in s):
        return invalid
    sep = next((c for c in s if c not in "0123456789"), None)
    if sep not in (".", "-", "/"):
        return invalid
    parts = s.split(sep)
    if len(parts) not in (2, 3):
        return invalid
    day, month = parse_digits(parts[0], 1, 2), parse_digits(parts[1], 1, 2)
    year = parse_digits(parts[2], 4, 4) if len(parts) == 3 else None
    if day is None or month is None or (len(parts) == 3 and year is None):
        return invalid
    if not 1 <= month <= 12 or not 1 <= day <= calendar.monthrange(2000, month)[1]:
        return invalid
    if year is None:
        return day, month, None, None, None
    if year < YEAR_MIN:
        return day, month, None, None, "year_invalid"
    if year > current_year:
        return day, month, None, None, "year_future"
    if (day, month) == (29, 2) and not calendar.isleap(year):
        return day, month, None, None, "year_invalid"
    return day, month, year, None, None


def classify_username(raw):
    """(username or None, warning or None)."""
    s = trim(raw)
    if s.startswith("@"):
        s = s[1:]
    if not s:
        return None, None
    valid = s.isascii() and all(c.isalnum() or c == "_" for c in s)
    if valid and USERNAME_MIN_LEN <= len(s) <= USERNAME_MAX_LEN:
        return s, None
    return None, "username_invalid"


def plan_record(raw, current_year):
    """The birthdays row of one v1 record; a name reason wins over a date
    reason, so a dangerous name is never published."""
    name, name_reason, name_warning = classify_name(raw["name"])
    day, month, year, date_reason, year_warning = classify_date(raw["date"], current_year)
    username, username_warning = classify_username(raw["username"])
    warnings = [w for w in (name_warning, year_warning, username_warning) if w]
    return {
        "name": name,
        "day": day,
        "month": month,
        "year": year,
        "username": username,
        "review_reason": name_reason or date_reason,
        "warnings": ",".join(warnings) or None,
    }


# --- v1 file structure --------------------------------------------------------


def reject_constant(name):
    raise ValueError(f"{name} is not valid JSON")


def load_backup(data):
    """Parses the file into [(chat_id, state, [record])], strictly."""
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as e:
        raise StructureError("$", f"file is not valid UTF-8 (byte {e.start})") from None
    try:
        root = json.loads(text, object_pairs_hook=Obj, parse_constant=reject_constant)
    except json.JSONDecodeError as e:
        raise StructureError("$", f"invalid JSON at line {e.lineno} column {e.colno}: {e.msg}") from None
    except (ValueError, RecursionError):
        raise StructureError("$", "invalid JSON") from None
    if not isinstance(root, Obj):
        raise StructureError("$", "expected an object")
    seen_map = False
    entries = None
    for index, (key, value) in enumerate(root):
        if key != "map":
            raise StructureError(f"$[#{index}]", "unknown top-level field (only `map` is expected)")
        if seen_map:
            raise StructureError("$.map", "field `map` is repeated")
        seen_map, entries = True, value
    if not seen_map:
        raise StructureError("$", "no field `map`")
    if not isinstance(entries, Obj):
        raise StructureError("$.map", "expected an object")
    chats, seen = [], set()
    for index, (key, value) in enumerate(entries):
        chat_id = parse_chat_key(key)
        if chat_id is None:
            raise StructureError(f"$.map[#{index}]", "chat key is not a decimal i64")
        path = f'$.map["{chat_id}"]'
        if chat_id in seen:
            raise StructureError(path, "chat key is repeated")
        seen.add(chat_id)
        chats.append(parse_chat(chat_id, value, path))
    return chats


def parse_chat_key(key):
    try:
        chat_id = int(key)
    except ValueError:
        return None
    if str(chat_id) != key or not I64_MIN <= chat_id <= I64_MAX:
        return None
    return chat_id


def parse_chat(chat_id, value, path):
    if not isinstance(value, list) or isinstance(value, Obj):
        raise StructureError(path, "expected an array [State, Birthdays]")
    if len(value) != 2:
        raise StructureError(path, f"expected exactly 2 elements, not {len(value)}")
    state, birthdays = value
    if not isinstance(state, str):
        raise StructureError(f"{path}[0]", "expected a string")
    if state not in STATES:
        raise StructureError(f"{path}[0]", "unknown state (expected one of " + ", ".join(STATES) + ")")
    return chat_id, state, parse_birthdays(birthdays, f"{path}[1]")


def parse_birthdays(value, path):
    if not isinstance(value, Obj):
        raise StructureError(path, 'expected an object {"birthdays": [...]}')
    items, seen = None, False
    for index, (key, item) in enumerate(value):
        if key != "birthdays":
            raise StructureError(f"{path}[#{index}]", "unknown field (only `birthdays` is expected)")
        if seen:
            raise StructureError(f"{path}.birthdays", "field `birthdays` is repeated")
        seen, items = True, item
    if not seen:
        raise StructureError(path, "no field `birthdays`")
    if not isinstance(items, list) or isinstance(items, Obj):
        raise StructureError(f"{path}.birthdays", "expected an array")
    return [parse_record(item, f"{path}.birthdays[{i}]") for i, item in enumerate(items)]


def parse_record(value, path):
    if not isinstance(value, Obj):
        raise StructureError(path, "expected a record object")
    record, seen = {}, set()
    for index, (key, item) in enumerate(value):
        if key in seen:
            raise StructureError(f"{path}[#{index}]", "record field is repeated")
        seen.add(key)
        if key not in ("name", "date", "username"):
            continue  # v1 ignored unknown fields
        if not isinstance(item, str):
            raise StructureError(f"{path}.{key}", "expected a string")
        try:
            item.encode("utf-8")
        except UnicodeEncodeError:
            raise StructureError(f"{path}.{key}", "string contains a lone surrogate") from None
        record[key] = item
    for field in ("name", "date", "username"):
        if field not in record:
            raise StructureError(path, f"no field `{field}`")
    return record


# --- mapping and writing ------------------------------------------------------


def chat_kind(chat_id):
    if chat_id > 0:
        return "private"
    return "supergroup" if chat_id <= SUPERGROUP_ID_BOUND else "group"


def notifications_enabled(state, policy, raw_records):
    if state == "Active":
        return True
    if state == "Disabled":
        return False
    if policy == "enable-if-nonempty":
        return raw_records > 0
    return policy == "enable"


def open_db(path):
    """Opens an existing database read-write; never creates it."""
    if not os.path.isfile(path):
        raise DbNotReady("database file not found; run `birthday_bot migrate` first")
    uri = "file:" + urllib.parse.quote(os.path.abspath(path)) + "?mode=rw"
    conn = sqlite3.connect(uri, uri=True, isolation_level=None, timeout=5.0)
    conn.execute("PRAGMA foreign_keys=ON")
    return conn


def check_db(conn):
    has_table = conn.execute(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'"
    ).fetchone()
    migrated = has_table and conn.execute(
        "SELECT 1 FROM _sqlx_migrations WHERE version = 1 AND success = 1"
    ).fetchone()
    if not migrated:
        raise DbNotReady("database is not migrated; run `birthday_bot migrate` first")
    if conn.execute("SELECT EXISTS (SELECT 1 FROM chats)").fetchone()[0]:
        raise DbNotReady("database already has chats; the import needs an empty database")


def write_import(conn, chats, args, now):
    """Inserts every chat and record; returns the report counters."""
    stats = Counter()
    reasons, warnings = Counter(), Counter()
    local = datetime.datetime.fromtimestamp(now, ZoneInfo(LEGACY_TZ)).date()
    last_processed = local if args.already_sent_today else local - datetime.timedelta(days=1)
    for chat_id, state, records in chats:
        enabled = notifications_enabled(state, args.waiting_policy, len(records))
        conn.execute(
            "INSERT INTO chats (chat_id, kind, status, notifications_enabled, timezone, "
            "notify_minute, feb29_policy, language, template, last_processed_date, origin, "
            "created_at, updated_at) "
            "VALUES (?, ?, 'active', ?, ?, ?, 'feb28', 'ru', NULL, ?, 'legacy', ?, ?)",
            (chat_id, chat_kind(chat_id), int(enabled), LEGACY_TZ, LEGACY_NOTIFY_MINUTE,
             last_processed.isoformat(), now, now),
        )
        conn.execute("INSERT INTO notify_offsets (chat_id, days_before) VALUES (?, 0)", (chat_id,))
        stats["chats"] += 1
        stats[state] += 1
        stats["enabled"] += enabled
        seen = set()
        for raw in records:
            stats["records"] += 1
            key = (raw["name"], raw["date"], raw["username"])
            if key in seen:
                stats["duplicates"] += 1
                continue
            seen.add(key)
            row = plan_record(raw, local.year)
            status = "needs_review" if row["review_reason"] else "ok"
            conn.execute(
                "INSERT INTO birthdays (chat_id, name, name_key, day, month, year, source, "
                "username, notes, status, review_reason, warnings, date_set_at, created_by, "
                "created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?, 'legacy', ?, NULL, ?, ?, ?, 0, NULL, ?, ?)",
                (chat_id, row["name"], name_key(row["name"]), row["day"], row["month"],
                 row["year"], row["username"], status, row["review_reason"], row["warnings"],
                 now, now),
            )
            stats[status] += 1
            if row["review_reason"]:
                reasons[row["review_reason"]] += 1
            for code in (row["warnings"] or "").split(","):
                if code:
                    warnings[code] += 1
    stored = conn.execute("SELECT COUNT(*) FROM chats").fetchone()[0], conn.execute(
        "SELECT COUNT(*) FROM birthdays"
    ).fetchone()[0]
    if stored != (stats["chats"], stats["ok"] + stats["needs_review"]):
        raise sqlite3.DatabaseError("row counts do not match the file; transaction rolled back")
    return stats, reasons, warnings, last_processed


def format_codes(counter):
    return ", ".join(f"{code} {n}" for code, n in sorted(counter.items())) or "none"


def print_report(stats, reasons, warnings, last_processed, dry_run):
    by_state = ", ".join(f"{state} {stats[state]}" for state in STATES)
    print("dry run: rolled back, nothing written" if dry_run else "import committed")
    print(f"chats: {stats['chats']} ({by_state})")
    print(f"chats with reminders on: {stats['enabled']}")
    print(
        f"records: {stats['records']} (ok {stats['ok']}, needs_review {stats['needs_review']}, "
        f"exact duplicates {stats['duplicates']})"
    )
    print(f"needs_review by reason: {format_codes(reasons)}")
    print(f"warnings: {format_codes(warnings)}")
    print(f"last_processed_date: {last_processed.isoformat()}")


def read_file(path):
    with open(path, "rb") as f:
        data = f.read(MAX_FILE_BYTES + 1)
    if len(data) > MAX_FILE_BYTES:
        raise OSError(f"file is larger than {MAX_FILE_BYTES} bytes")
    return data


def run(args):
    try:
        data = read_file(args.file)
    except OSError as e:
        return fail(EXIT_FAILURE, f"cannot read the backup file: {e.strerror or e}")
    try:
        chats = load_backup(data)
    except StructureError as e:
        return fail(EXIT_USAGE, f"not a v1 backup: {e}")
    conn = None
    try:
        conn = open_db(args.db)
        conn.execute("BEGIN IMMEDIATE")
        check_db(conn)
        report = write_import(conn, chats, args, int(time.time()))
        conn.execute("ROLLBACK" if args.dry_run else "COMMIT")
    except DbNotReady as e:
        return fail(EXIT_DB, str(e))
    except sqlite3.Error as e:
        return fail(EXIT_FAILURE, f"database error: {e}")
    finally:
        if conn is not None:
            if conn.in_transaction:
                conn.execute("ROLLBACK")
            conn.close()
    print_report(*report, args.dry_run)
    return 0


def fail(code, message):
    print(f"import-v1: {message}", file=sys.stderr)
    return code


def parse_args(argv):
    parser = argparse.ArgumentParser(description="Import a v1 backup.json into an empty v2 database.")
    parser.add_argument("--db", required=True, metavar="PATH", help="v2 database created by `birthday_bot migrate`")
    parser.add_argument("--file", required=True, metavar="PATH", help="v1 backup.json (opened read-only)")
    parser.add_argument(
        "--waiting-policy",
        choices=WAITING_POLICIES,
        default="enable-if-nonempty",
        help="reminders for chats in a Waiting* state (default: enable-if-nonempty)",
    )
    parser.add_argument(
        "--already-sent-today",
        action="store_true",
        help="v1 already sent today's reminders: v2 starts with tomorrow",
    )
    parser.add_argument("--dry-run", action="store_true", help="roll back at the end and only print the numbers")
    return parser.parse_args(argv)


if __name__ == "__main__":
    sys.exit(run(parse_args(sys.argv[1:])))

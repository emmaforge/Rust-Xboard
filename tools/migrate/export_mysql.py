#!/usr/bin/env python3
"""mysqldump -> rust-xboard migration bundle (v2) transformer.

Reads a mysqldump file of the ORIGINAL PHP Xboard panel database and
produces a migration bundle directory (JSONL chunked files + manifest +
hashes + quarantine + report), as specified in
``docs/migration-bundle.md`` (v2 section).

Design (user decision, FINAL): **mysqldump + offline transformer**.
The operator dumps the original MySQL panel DB with mysqldump; this script
converts the dump locally into the bundle; the user uploads the bundle
himself at cutover. Nothing here ever talks to a live database, the live
panel container, or any credential store.

Usage:
    python3 export_mysql.py --dump panel.sql --out bundle-dir
    python3 export_mysql.py --dump panel.sql --out bundle-dir --resume old-bundle-dir
    python3 export_mysql.py --validate bundle-dir

Python 3 stdlib only, no dependencies.

Input requirements (see the v2 spec for the operator command):
  * The dump MUST include CREATE TABLE statements (default mysqldump
    behaviour). ``--no-create-info`` dumps are rejected: column lists are
    needed to detect schema drift and to map columns.
  * The dump is treated as a snapshot: kinds are exported from the one
    dump file, so foreign keys cannot dangle between kinds exported at
    different times.
  * ``--source-tz`` must match the time zone the dump's TIMESTAMP/DATETIME
    strings were printed in (normally the panel server's time zone;
    default Asia/Shanghai). Unix-integer columns are unaffected.

Output layout (see the v2 spec for the exact contract):
    <out>/
      manifest.json            per-kind counts, per-file SHA-256, warnings
      report.json              human-readable review document (counts,
                               rewrites, orphans, quarantine reasons)
      bundle.json              small reference tables (v1 shape + new kinds)
      users.000001.jsonl       ... chunked JSONL, one record per line
      orders.000001.jsonl      ...
      quarantine.000001.jsonl  rows that could not be imported, with reason
      (plus <out>.tar.gz when --archive is given: the file the user uploads)

Secrets: the bundle contains password hashes, subscription tokens, gateway
secrets and SMTP credentials. This script never prints row contents.
Output directory is created mode 0700, files mode 0600. Delete the bundle
after a successful import. Never commit a real bundle.
"""

from __future__ import annotations

import argparse
import calendar
import copy
import hashlib
import json
import os
import re
import sys
import tarfile
import tempfile
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation, ROUND_HALF_UP
from itertools import chain
from pathlib import Path

try:
    from zoneinfo import ZoneInfo
except ImportError:  # pragma: no cover - Python < 3.9
    ZoneInfo = None  # type: ignore

TOOL_VERSION = "1.0.0"
BUNDLE_FORMAT_VERSION = 2
DEFAULT_CHUNK_ROWS = 50_000
DEFAULT_SOURCE_TZ = "Asia/Shanghai"

# Retention rule — the ORIGINAL panel's own pruning, exactly
# (app/Console/Commands/ResetLog.php, run daily as `reset:log`, and the
# machine heartbeat controller). This is the ONE canonical definition
# shared by the exporter, the importer (`crates/core/src/ops_cli.rs`)
# and the verifier (`tools/migrate/verify.py`): the exporter computes
# the exact cutoff epochs at export start (except `stat_users`,
# finalized after pass 1 anchored at the dump's latest `record_at`)
# and writes them into the manifest as `retention_cutoffs`; the
# importer and verifier consume those epochs verbatim and never
# recompute them from a different anchor. Cutoffs are calendar
# months on the Asia/Shanghai wall clock
# (day-clamped, matching `sub_calendar_months` in the importer
# (`crates/core/src/ops_cli.rs`) — 2026-03-31 minus 2 months is
# 2026-01-31), NOT day counts: the
# original deletes with PHP `strtotime('-2 month')` /
# `strtotime('-3 month')` (app timezone Asia/Shanghai).
#   * mail logs: NO retention in the original (never deleted) -> keep all.
#   * v2_stat (aggregate): NO retention in the original (ResetLog never
#     touches it) -> keep all. The importer also imports it in full.
#   * stat_user / stat_server: panel deletes rows older than 2 months.
#     EXCEPTION (user decision 2026-12-10, "只留最近一周的"): stat_user
#     keeps ONLY the most recent 7 days of history (DEFAULT_STAT_USER_DAYS
#     below), anchored at the dump's latest record_at — older rows are
#     deliberately dropped as retention policy, not accidental loss.
#     stat_servers keeps the original 2-month rule.
#   * admin audit log: panel deletes rows older than 3 months.
#   * machine load history: the heartbeat controller keeps ~24h
#     (`recorded_at < now()->subDay()`).
# The --*-days flags are explicit operator OVERRIDES (0 = keep all) for
# panels where ResetLog never ran; when one is passed, that kind's
# cutoff is days-from-export-start instead, and the override is
# recorded in the manifest so all three tools still agree. For
# stat_users the override window is instead days back from the dump's
# latest record_at (see finalize_stat_users_cutoff).
DEFAULT_STAT_MONTHS = 2
# stat_users retention window in days (user decision 2026-12-10: keep
# only the most recent 7 days of v2_stat_user history). Anchored at the
# dump's latest record_at, not at export time.
DEFAULT_STAT_USER_DAYS = 7
DEFAULT_AUDIT_LOG_MONTHS = 3
DEFAULT_LOAD_HISTORY_HOURS = 24
DEFAULT_MAIL_LOG_DAYS = 0

# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------

ZERO_DATE = "0000-00-00 00:00:00"


class Quarantine(Exception):
    """Raised by a row transformer when the row cannot be imported at all.

    The row is written to quarantine.jsonl with the reason instead of
    aborting the whole export.
    """


class DumpError(Exception):
    """The dump is unusable (missing CREATE TABLE, unreadable, ...)."""


class Report:
    """Warning / review counters. Only counts and row ids are stored here
    -- never row contents (the bundle is a full-database secret)."""

    def __init__(self) -> None:
        self.warnings: dict[str, int] = {}
        self.warning_examples: dict[str, list] = {}
        self.review: list[dict] = []  # {code, count, detail}

    def warn(self, category: str, row_id=None, example=None) -> None:
        self.warnings[category] = self.warnings.get(category, 0) + 1
        if row_id is not None:
            ex = self.warning_examples.setdefault(category, [])
            if len(ex) < 10 and row_id not in ex:
                ex.append(row_id)
        elif example is not None:
            ex = self.warning_examples.setdefault(category, [])
            if len(ex) < 10 and example not in ex:
                ex.append(example)

    def add_review(self, code: str, count: int, detail: str) -> None:
        self.review.append({"code": code, "count": count, "detail": detail})

    def to_dict(self) -> dict:
        return {
            "warnings": dict(sorted(self.warnings.items())),
            "warning_examples": self.warning_examples,
            "review": self.review,
        }


# ---------------------------------------------------------------------------
# MySQL dump parsing
# ---------------------------------------------------------------------------

# A MySQL single-quoted string literal, with backslash escapes AND
# doubled-quote escapes ('' inside a literal is one quote -- the form
# NO_BACKSLASH_ESCAPES dumps use; D-M31).
_STR_RE = re.compile(r"'((?:\\.|''|[^'\\])*)'")
# A string literal with an optional MySQL introducer prefix:
# _utf8mb4'...', _binary'...', N'...', X'hex', b'bits' (D-M31).
_LIT_RE = re.compile(
    r"(?:_([A-Za-z0-9]+)|([NnXxBb]))?'((?:\\.|''|[^'\\])*)'")
_CREATE_RE = re.compile(
    r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?"
    r"(?:`?([\w$]+)`?\.)?`?([\w$]+)`?\s*\(", re.I
)
_INSERT_RE = re.compile(
    r"(?:INSERT|REPLACE)\s+INTO\s+(?:`?([\w$]+)`?\.)?`?([\w$]+)`?\s*"
    r"(?:\(([^)]*)\))?\s*VALUES\s*(.*)$",
    re.I | re.S,
)
_COLUMN_DEF_RE = re.compile(
    r"(?:`([^`]+)`|([A-Za-z_][\w$]*))\s+([A-Za-z]+)")
_COLUMN_DEF_KEYWORDS = frozenset({
    "primary", "key", "index", "unique", "constraint", "foreign",
    "check", "fulltext", "spatial",
})

_ESCAPES = {
    "0": "\0",
    "b": "\b",
    "n": "\n",
    "r": "\r",
    "t": "\t",
    "Z": "\x1a",
    "\\": "\\",
    "'": "'",
    '"': '"',
}


def unescape_mysql_string(body: str) -> str:
    """Unescape the inside of a MySQL single-quoted literal.

    mysqldump escapes: \\0 \\b \\n \\r \\t \\Z \\\\ \\' \\". A backslash
    followed by any other character yields that character literally
    (MySQL rule), so ``\\%`` -> ``%``.
    """

    def _sub(m: re.Match) -> str:
        if m.group(0) == "''":
            return "'"
        ch = m.group(1)
        return _ESCAPES.get(ch, ch)

    return re.sub(r"\\(.)|''", _sub, body, flags=re.S)


def parse_mysql_literal(token: str):
    """Parse one value token from an INSERT tuple.

    Returns None / int / Decimal / str / bytes. Bare tokens (TRUE, FALSE,
    DEFAULT, CURRENT_TIMESTAMP, ...) are returned as their literal text;
    mysqldump does not emit them for the tables we read, and the caller
    counts them via the parser's ``bare_token_count``.
    """
    t = token.strip()
    if t == "" :
        return ""
    if t.upper() == "NULL":
        return None
    lit = _LIT_RE.fullmatch(t)
    if lit is not None:
        charset, prefix, body = lit.group(1), lit.group(2), lit.group(3)
        if prefix is not None and prefix.lower() == "x":
            try:
                return bytes.fromhex(body)
            except ValueError:
                return t
        if prefix is not None and prefix.lower() == "b":
            try:
                return int(body, 2) if body else 0
            except ValueError:
                return t
        value = unescape_mysql_string(body)
        if charset is not None and charset.lower() == "binary":
            return value.encode("utf-8", errors="replace")
        return value
    if len(t) > 2 and t[:2].lower() == "0x":
        try:
            return bytes.fromhex(t[2:])
        except ValueError:
            return t
    try:
        return int(t)
    except ValueError:
        pass
    try:
        return Decimal(t)
    except InvalidOperation:
        pass
    return t


def _match_literal(text: str, i: int):
    """Match a (possibly introducer-prefixed) string literal at ``i``.

    An introducer (``_utf8mb4'...'``, ``N'...'``) is only recognised at
    a token boundary so an identifier ending in n/x/b is not mistaken
    for one."""
    if text[i] == "'":
        return _STR_RE.match(text, i)
    if i == 0 or text[i - 1] in "(, \t\r\n":
        return _LIT_RE.match(text, i)
    return None


def _split_tuples(values_text: str):
    """Yield the inner text of each top-level ``(...)`` tuple in VALUES."""
    depth = 0
    start = None
    i = 0
    n = len(values_text)
    while i < n:
        ch = values_text[i]
        if ch == "'" or ch == "_" or ch in "NnXxBb":
            m = _match_literal(values_text, i)
            if m is not None:
                i = m.end()
                continue
            if ch == "'":
                raise DumpError("unterminated string literal in INSERT VALUES")
        if ch == "(":
            if depth == 0:
                start = i + 1
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0 and start is not None:
                yield values_text[start:i]
                start = None
            elif depth < 0:
                raise DumpError("unbalanced parentheses in INSERT VALUES")
        i += 1
    if depth != 0:
        raise DumpError("unbalanced parentheses in INSERT VALUES")


def _split_values(tuple_text: str) -> list[str]:
    """Split one tuple's inner text on top-level commas."""
    parts: list[str] = []
    start = 0
    i = 0
    n = len(tuple_text)
    while i < n:
        ch = tuple_text[i]
        if ch == "'" or ch == "_" or ch in "NnXxBb":
            m = _match_literal(tuple_text, i)
            if m is not None:
                i = m.end()
                continue
            if ch == "'":
                raise DumpError("unterminated string literal in INSERT tuple")
        if ch == ",":
            parts.append(tuple_text[start:i])
            start = i + 1
        i += 1
    parts.append(tuple_text[start:])
    return parts


def _parse_create_table(statement: str):
    """Return (table_name, [(column_name, type_word), ...]) or None."""
    m = _CREATE_RE.search(statement)
    if not m:
        return None
    table = m.group(2)
    # Body runs from the first '(' to its matching ')'.
    depth = 0
    start = m.end() - 1
    end = None
    i = start
    while i < len(statement):
        ch = statement[i]
        if ch == "'":
            sm = _STR_RE.match(statement, i)
            i = sm.end() if sm else i + 1
            continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                end = i
                break
        i += 1
    if end is None:
        raise DumpError(f"unbalanced parentheses in CREATE TABLE {table}")
    body = statement[start + 1 : end]
    columns: list[tuple[str, str]] = []
    for item in _split_values(body):
        item = item.strip()
        cm = _COLUMN_DEF_RE.match(item)
        if not cm:
            continue
        name = cm.group(1) or cm.group(2)
        # Unquoted column names are legal MySQL (D-M31); index/constraint
        # clauses start with a keyword instead of a column name.
        if cm.group(1) is None and name.lower() in _COLUMN_DEF_KEYWORDS:
            continue
        columns.append((name, cm.group(3).lower()))
    return table, columns


def _statement_complete(buf: str) -> bool:
    """True when buf ends with ';' outside any string literal."""
    s = buf.rstrip()
    if not s.endswith(";"):
        return False
    # Walk the buffer skipping quoted strings; an unmatched quote means
    # the statement continues on the next line.
    i = 0
    n = len(s)
    while i < n:
        if s[i] == "'":
            m = _STR_RE.match(s, i)
            if m is None:
                return False
            i = m.end()
        else:
            i += 1
    return True


_SKIP_LINE = (
    "--",
    "#",
    "/*!",
    "SET ",
    "LOCK TABLES",
    "UNLOCK TABLES",
    "START TRANSACTION",
    "COMMIT",
)

_USE_RE = re.compile(r"USE\s+`?([\w$]+)`?\s*;?$", re.I)


def _strip_on_duplicate_key(values_text: str) -> str:
    """Cut a trailing ``ON DUPLICATE KEY UPDATE ...`` clause (D-M31):
    the VALUES tuples before it are ordinary rows."""
    depth = 0
    i = 0
    n = len(values_text)
    while i < n:
        ch = values_text[i]
        if ch == "'" or ch == "_" or ch in "NnXxBb":
            m = _match_literal(values_text, i)
            if m is not None:
                i = m.end()
                continue
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif depth == 0 and values_text[i:i + 2].upper() == "ON" \
                and re.match(r"ON\s+DUPLICATE\s+KEY\s+UPDATE\b",
                             values_text[i:], re.I):
            return values_text[:i]
        i += 1
    return values_text


class DumpParser:
    """Streaming mysqldump reader.

    Yields events: ("create", table, columns) and ("rows", table, row_dict)
    for each INSERT row. Tables whose rows are never needed are skipped
    without building row dicts (only counted).
    """

    def __init__(self, path: Path, report: Report) -> None:
        self.path = path
        self.report = report
        self.schemas: dict[str, list[tuple[str, str]]] = {}
        self.bare_token_count = 0
        self.decode_replacements = 0
        self.tables_seen: dict[str, int] = {}
        # Rows whose value count does not match the column list (a corrupt
        # dump). They are skipped, never misaligned, and counted here so
        # the manifest can reconcile source vs exported.
        self.malformed: dict[str, int] = {}
        # Database named by USE / schema-qualified statements. A dump
        # spanning two databases would silently merge same-named
        # tables (D-M31); the second database is a hard error.
        self.db_name: str | None = None

    def _note_db(self, db: str | None) -> None:
        if not db:
            return
        if self.db_name is None:
            self.db_name = db
        elif db != self.db_name:
            raise DumpError(
                f"dump spans multiple databases ({self.db_name!r} and "
                f"{db!r}); re-dump a single database")

    def _read_lines(self):
        with open(self.path, "rb") as fh:
            for raw in fh:
                try:
                    yield raw.decode("utf-8")
                except UnicodeDecodeError:
                    self.decode_replacements += 1
                    yield raw.decode("utf-8", errors="replace")

    def iter_statements(self):
        # Incremental scan (D-L4): track string state across lines and
        # scan each line once, instead of re-joining + re-scanning the
        # whole buffer per line (O(n^2) on a multi-MB INSERT).
        buf: list[str] = []
        in_str = False
        for line in self._read_lines():
            stripped = line.strip()
            if not buf and (
                not stripped or stripped.startswith(_SKIP_LINE)
            ):
                continue
            if not buf and stripped.upper().startswith("USE "):
                m = _USE_RE.match(stripped)
                if m:
                    self._note_db(m.group(1))
                continue
            if not buf and stripped.startswith("DROP TABLE"):
                continue
            buf.append(line)
            i = 0
            n = len(line)
            while i < n:
                ch = line[i]
                if in_str:
                    if ch == "\\":
                        i += 2
                        continue
                    if ch == "'":
                        if i + 1 < n and line[i + 1] == "'":
                            i += 2  # doubled-quote escape
                            continue
                        in_str = False
                    i += 1
                elif ch == "'":
                    in_str = True
                    i += 1
                else:
                    i += 1
            if not in_str and stripped.endswith(";"):
                stmt = "".join(buf).strip()
                buf = []
                if stmt.endswith(";"):
                    stmt = stmt[:-1]
                yield stmt
        if buf:
            raise DumpError("dump ends mid-statement (unterminated quote?)")

    def iter_events(self, wanted: set[str] | None = None):
        """Yield ("create", table, columns) / ("rows", table, row_dict).

        ``wanted`` limits which tables get row dicts; other tables are
        only counted (row counts still land in ``tables_seen``).
        """
        for stmt in self.iter_statements():
            upper = stmt[:24].upper()
            if upper.startswith("CREATE TABLE"):
                parsed = _parse_create_table(stmt)
                if parsed is None:
                    continue
                cm = _CREATE_RE.search(stmt)
                if cm is not None:
                    self._note_db(cm.group(1))
                table, columns = parsed
                self.schemas[table] = columns
                yield ("create", table, columns)
                continue
            if upper.startswith("INSERT INTO") or upper.startswith("REPLACE INTO"):
                m = _INSERT_RE.match(stmt)
                if not m:
                    # INSERT ... SELECT / SET forms carry rows this
                    # parser cannot read; warn loudly (counted in the
                    # report) instead of silently dropping them.
                    self.report.warn("unparsed_insert_statement")
                    continue
                self._note_db(m.group(1))
                table = m.group(2)
                collist = m.group(3)
                if collist is not None:
                    columns = [
                        c.strip().strip("`").strip('"')
                        for c in collist.split(",")
                    ]
                else:
                    cols = self.schemas.get(table)
                    if cols is None:
                        raise DumpError(
                            f"INSERT into `{table}` has no column list and no "
                            "CREATE TABLE was seen for it -- re-dump with "
                            "CREATE TABLE statements (do not use --no-create-info)"
                        )
                    columns = [c for c, _ in cols]
                values_text = _strip_on_duplicate_key(m.group(4))
                n_rows = 0
                for raw_tuple in _split_tuples(values_text):
                    n_rows += 1
                    if wanted is not None and table not in wanted:
                        continue
                    values = _split_values(raw_tuple)
                    if len(values) != len(columns):
                        self.report.warn(
                            "row_shape_mismatch", example=table
                        )
                        self.malformed[table] = \
                            self.malformed.get(table, 0) + 1
                        continue
                    row = {}
                    for col, tok in zip(columns, values):
                        val = parse_mysql_literal(tok)
                        tok_s = tok.strip()
                        if isinstance(val, str) and tok_s.upper() != "NULL" \
                                and _LIT_RE.fullmatch(tok_s) is None \
                                and not tok_s.lower().startswith("0x"):
                            self.bare_token_count += 1
                        row[col] = val
                    yield ("rows", table, row)
                self.tables_seen[table] = self.tables_seen.get(table, 0) + n_rows
                continue
            # Anything else (ALTER, etc.) is ignored.

# ---------------------------------------------------------------------------
# Value conversions (MySQL -> bundle)
# ---------------------------------------------------------------------------

_UNPARSEABLE = object()

# Legacy order/coupon period names (pre-2025-01-13) -> canonical period keys.
# Same map as database/migrations/2025_01_13_000000_convert_order_period_fields.php.
PERIOD_MAP = {
    "month_price": "monthly",
    "quarter_price": "quarterly",
    "half_year_price": "half_yearly",
    "year_price": "yearly",
    "two_year_price": "two_yearly",
    "three_year_price": "three_yearly",
    "onetime_price": "onetime",
    "reset_price": "reset_traffic",
}
CANONICAL_PERIODS = frozenset(PERIOD_MAP.values())

# PG VARCHAR limits that are NARROWER than the MySQL column (or equal but
# worth enforcing against drifted/wider live columns). Values over the
# limit are truncated and reported, never silently dropped.
PG_LIMITS = {
    ("coupons", "code"): 64,
    ("orders", "trade_no"): 36,
    ("orders", "callback_no"): 255,
    ("notices", "img_url"): 512,
    ("knowledge", "language"): 16,
    ("gift_card_templates", "theme_color"): 16,
    ("users", "email"): 64,
    ("mail_logs", "email"): 64,
    ("tickets", "subject"): 255,
    ("server_machines", "token"): 64,
    ("payments", "uuid"): 36,
    ("gift_card_codes", "code"): 32,
    ("invite_codes", "code"): 32,
    ("subscribe_logs", "ip"): 45,
    ("subscribe_abuse", "action_taken"): 32,
}


I64_MIN = -(2 ** 63)
I64_MAX = 2 ** 63 - 1


def _check_i64(n: int, field: str) -> int:
    """PG BIGINT range gate (D-M36): an out-of-range value quarantines
    the row instead of aborting the whole import transaction."""
    if n < I64_MIN or n > I64_MAX:
        raise Quarantine(f"integer_out_of_range_{field}")
    return n


def as_int(value, ctx, row_id, field):
    """Coerce an int-ish MySQL value to int, or None.

    Fractional decimals are rounded half-up and warned about (money and
    counters must be integers; a fraction here means corrupt data).
    Values outside PG BIGINT range raise Quarantine (D-M36).
    """
    if value is None:
        return None
    if isinstance(value, bool):
        return int(value)
    if isinstance(value, int):
        return _check_i64(value, field)
    if isinstance(value, Decimal):
        if not value.is_finite():
            raise Quarantine(f"non_finite_{field}")
        try:
            if value == value.to_integral_value():
                return _check_i64(int(value), field)
            ctx.report.warn("fractional_integer", row_id)
            return _check_i64(
                int(value.quantize(Decimal("1"), rounding=ROUND_HALF_UP)),
                field)
        except InvalidOperation:
            raise Quarantine(f"integer_out_of_range_{field}")
    if isinstance(value, bytes):
        value = value.decode("utf-8", errors="replace")
    if isinstance(value, str):
        s = value.strip()
        if s == "":
            return None
        try:
            return _check_i64(int(s), field)
        except ValueError:
            try:
                d = Decimal(s)
            except InvalidOperation:
                ctx.report.warn("non_numeric_integer", row_id)
                return None
            if not d.is_finite():
                raise Quarantine(f"non_finite_{field}")
            try:
                if d == d.to_integral_value():
                    return _check_i64(int(d), field)
                ctx.report.warn("fractional_integer", row_id)
                return _check_i64(
                    int(d.quantize(Decimal("1"), rounding=ROUND_HALF_UP)),
                    field)
            except InvalidOperation:
                raise Quarantine(f"integer_out_of_range_{field}")
    ctx.report.warn("non_numeric_integer", row_id)
    return None


def _nonneg(rec: dict, *fields: str) -> dict:
    """Quarantine a transformed record carrying a negative money /
    traffic / counter value (D-M36): PG CHECK constraints would
    otherwise abort the entire import for one bad row."""
    for field in fields:
        v = rec.get(field)
        if isinstance(v, int) and not isinstance(v, bool) and v < 0:
            raise Quarantine(f"negative_{field}")
    return rec


def as_bool(value):
    """MySQL tinyint(1) / int 0/1 -> bool. None stays None."""
    if value is None:
        return None
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, Decimal)):
        return value != 0
    if isinstance(value, str):
        s = value.strip().lower()
        if s in ("1", "true", "yes", "on"):
            return True
        if s in ("0", "false", "no", "off", ""):
            return False
    return bool(value)


def _parse_datetime_string(s: str, tz) -> int | None:
    """'YYYY-MM-DD HH:MM:SS[.ffffff]' in the source TZ -> unix seconds."""
    s = s.strip()
    if s in ("", ZERO_DATE, "0000-00-00"):
        return None
    for fmt in ("%Y-%m-%d %H:%M:%S.%f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"):
        try:
            dt = datetime.strptime(s, fmt)
            break
        except ValueError:
            continue
    else:
        return None
    if ZoneInfo is None:
        return int(dt.replace(tzinfo=timezone.utc).timestamp())
    return int(dt.replace(tzinfo=tz).timestamp())


def _datetime_tz(ctx, field: str):
    """Time zone for a DATETIME/TIMESTAMP string column.

    mysqldump prints TIMESTAMP columns in UTC and DATETIME columns in
    the session time zone (--source-tz); parsing both with the source
    TZ shifted every TIMESTAMP value by +8h (blocker-4). The column
    type comes from the dump's CREATE TABLE, threaded via
    ctx.current_table. When the type is unknown (no schema — e.g. a
    unit test calling as_unix directly, or a pass-1 row before any
    CREATE TABLE) the old behaviour (source-tz) is kept.
    """
    if ctx is not None:
        table = getattr(ctx, "current_table", None)
        if table is not None:
            col_type = ctx.schemas.get(table, {}).get(field)
            if col_type == "timestamp":
                return timezone.utc
        tz = getattr(ctx, "tz", None)
        if tz is not None:
            return tz
    return timezone.utc


def as_unix(value, ctx, row_id, field):
    """MySQL timestamp (unix int, or DATETIME/TIMESTAMP string) -> unix int.

    Bundle convention (v1 spec): 0 / NULL / missing means "unknown" and is
    emitted as JSON null; created_at/updated_at fall back to NOW() in the
    importer. '0000-00-00 00:00:00' is the same as NULL, and is warned
    about (it usually means the panel wrote a zero date, not a real time).
    String values: TIMESTAMP columns parse as UTC, DATETIME columns
    parse with --source-tz (see _datetime_tz); integer values are
    already unix seconds and are unaffected.
    """
    if value is None:
        return None
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        if value <= 0:
            if value < 0:
                ctx.report.warn("negative_timestamp", row_id)
            return None
        return value
    if isinstance(value, Decimal):
        iv = int(value)
        if iv <= 0:
            if iv < 0:
                ctx.report.warn("negative_timestamp", row_id)
            return None
        return iv
    if isinstance(value, bytes):
        value = value.decode("utf-8", errors="replace")
    if isinstance(value, str):
        s = value.strip()
        if s in ("", ZERO_DATE, "0000-00-00"):
            ctx.report.warn("zero_date", row_id)
            return None
        if re.fullmatch(r"-?\d+", s):
            iv = int(s)
            return iv if iv != 0 else None
        ts = _parse_datetime_string(s, _datetime_tz(ctx, field))
        if ts is None:
            ctx.report.warn("bad_timestamp", row_id)
        return ts
    ctx.report.warn("bad_timestamp", row_id)
    return None


def as_decimal(value):
    """MySQL DECIMAL/float-ish value -> Decimal, or None."""
    if value is None:
        return None
    if isinstance(value, Decimal):
        return value
    if isinstance(value, (int, float)):
        return Decimal(str(value))
    if isinstance(value, bytes):
        value = value.decode("utf-8", errors="replace")
    if isinstance(value, str):
        try:
            return Decimal(value.strip())
        except InvalidOperation:
            return None
    return None


def _clamp_warn(ctx, rid, field, value, lo, hi):
    """Round-7 D7-P2-3: exporter-side clamp mirrors importer;
    warn + count instead of silently emitting out-of-range."""
    if value is None:
        return None
    clamped = max(lo, min(hi, value))
    if clamped != value:
        ctx.report.warn(f"clamped_{field}", rid)
        ctx.bump("numeric_values_clamped")
    return clamped


def to_bps(dec_value: Decimal, scale: int) -> int:
    """Decimal rate/percent -> integer basis points, ROUND_HALF_UP."""
    if not dec_value.is_finite():
        raise Quarantine("non_finite_rate")
    try:
        return _check_i64(
            int((dec_value * scale).quantize(
                Decimal("1"), rounding=ROUND_HALF_UP)), "rate_bps")
    except InvalidOperation:
        raise Quarantine("integer_out_of_range_rate_bps")


def clip_str(value, max_len: int, ctx, row_id, field):
    """Truncate a string to the PG limit, warning once per row."""
    if value is None:
        return None
    if not isinstance(value, str):
        value = str(value)
    if len(value) > max_len:
        ctx.report.warn(f"truncated_{field}", row_id)
        return value[:max_len]
    return value


def parse_json_cell(value):
    """Parse a MySQL JSON/TEXT cell holding JSON.

    Returns the parsed value, None for SQL NULL, or the _UNPARSEABLE
    sentinel for empty/invalid JSON text.
    """
    if value is None:
        return None
    if isinstance(value, (dict, list, bool, int, float, Decimal)):
        return value
    if isinstance(value, bytes):
        value = value.decode("utf-8", errors="replace")
    if isinstance(value, str):
        s = value.strip()
        if s == "":
            return _UNPARSEABLE
        try:
            return json.loads(s)
        except (ValueError, TypeError):
            return _UNPARSEABLE
    return _UNPARSEABLE


def json_array(value, ctx, row_id, field):
    """Rule J1 (typed array field): parse-or-empty-list.

    NULL -> []. Invalid JSON or a non-list JSON value -> [] + warning.
    A bare JSON number (legacy scalar group_id stored in a JSON column,
    e.g. group_ids = 3) is wrapped as [n].
    """
    if value is None:
        return []
    parsed = parse_json_cell(value)
    if parsed is _UNPARSEABLE:
        ctx.report.warn(f"bad_json_{field}", row_id)
        return []
    if isinstance(parsed, list):
        return parsed
    if isinstance(parsed, (int, Decimal)) and not isinstance(parsed, bool):
        return [int(parsed)]
    ctx.report.warn(f"bad_json_{field}", row_id)
    return []


def json_free(value, ctx, row_id, field):
    """Rule J2 (nullable free-form JSONB): parse-or-verbatim-string.

    NULL -> None. Invalid JSON -> the original string kept verbatim as a
    JSON string (a JSONB column accepts a string scalar, so no data is
    lost) + warning.
    """
    if value is None:
        return None
    parsed = parse_json_cell(value)
    if parsed is _UNPARSEABLE:
        ctx.report.warn(f"bad_json_{field}", row_id)
        return value.decode("utf-8", errors="replace") if isinstance(value, bytes) else str(value)
    return parsed


def json_object_default(value, ctx, row_id, field, default):
    """Rule J3 (NOT NULL free-form JSONB with a default): parse-or-default.

    NULL or invalid JSON -> ``default`` + warning.
    """
    if value is None:
        return default
    parsed = parse_json_cell(value)
    if parsed is _UNPARSEABLE:
        ctx.report.warn(f"bad_json_{field}", row_id)
        return default
    return parsed


def normalize_period(raw, ctx, row_id):
    """Legacy period name -> canonical key, or None when unknown."""
    if raw is None:
        return None
    s = str(raw).strip()
    if s in CANONICAL_PERIODS:
        return s
    if s in PERIOD_MAP:
        return PERIOD_MAP[s]
    return None


PRICE_PERIODS = frozenset((
    "monthly", "quarterly", "half_yearly", "yearly", "two_yearly",
    "three_yearly", "onetime", "reset_traffic",
))


def parse_prices_json(value, ctx, rid):
    """Plan `prices` TEXT JSON (yuan-decimal strings, new period keys)
    -> {period: integer cents}, the importer contract
    (LegacyPlanRecord.prices: BTreeMap<String, i64>).

    NULL entries stay absent (None semantics: the importer merges
    legacy columns under explicit entries, so an absent key means "no
    price for this period", not "free"). Unknown period keys are
    skipped + warned. An unparseable value is skipped + warned and
    counted in ctx.source_money_unparseable so the verifier can fail
    the prices check instead of silently losing money. Returns None
    when the cell is NULL or holds no usable price.
    """
    if value is None:
        return None
    parsed = parse_json_cell(value)
    if parsed is _UNPARSEABLE or not isinstance(parsed, dict):
        ctx.report.warn("bad_prices_json", rid)
        ctx.source_money_unparseable += 1
        return None
    out = {}
    for key, raw in parsed.items():
        if key not in PRICE_PERIODS:
            ctx.report.warn("unknown_price_period", rid)
            continue
        if raw is None:
            continue
        dec = as_decimal(raw)
        if dec is None:
            ctx.report.warn("bad_price_value", rid)
            ctx.source_money_unparseable += 1
            continue
        cents = to_bps(dec, 100)
        out[key] = cents
        ctx.source_money[f"prices.{key}"] = (
            ctx.source_money.get(f"prices.{key}", 0) + cents)
    return out or None


# ---------------------------------------------------------------------------
# Export context (shared state across the two passes)
# ---------------------------------------------------------------------------

TABLE_TO_KIND = {
    "v2_settings": "settings",
    "v2_server_group": "server_groups",
    "v2_server_route": "server_routes",
    "v2_server_machine": "server_machines",
    "v2_plan": "plans",
    "v2_server": "servers",
    "v2_payment": "payments",
    "v2_coupon": "coupons",
    "v2_gift_card_template": "gift_card_templates",
    "v2_invite_code": "invite_codes",
    "v2_notice": "notices",
    "v2_knowledge": "knowledge",
    "v2_mail_templates": "mail_templates",
    "v2_subscribe_templates": "subscribe_templates",
    "v2_user": "users",
    "v2_order": "orders",
    "v2_commission_log": "commission_logs",
    "v2_gift_card_code": "gift_card_codes",
    "v2_gift_card_usage": "gift_card_usages",
    "v2_ticket": "tickets",
    "v2_ticket_message": "ticket_messages",
    "v2_mail_log": "mail_logs",
    "v2_stat": "stats",
    "v2_stat_user": "stat_users",
    "v2_stat_server": "stat_servers",
    "v2_traffic_reset_logs": "traffic_reset_logs",
    "v2_server_machine_load_history": "machine_load_history",
    "v2_admin_audit_log": "admin_audit_logs",
    "v2_subscribe_log": "subscribe_logs",
    "v2_subscribe_abuse": "subscribe_abuse",
    "personal_access_tokens": "access_tokens",
}

# Tables we read rows from (everything else is only counted).
WANTED_TABLES = set(TABLE_TO_KIND) | {
    "v2_log",          # dropped with a report (pre-2026-03-11 shape)
    "v2_plugins",      # skipped by user decision (counted only)
    "v2_server_hysteria", "v2_server_shadowsocks", "v2_server_trojan",
    "v2_server_vless", "v2_server_vmess",  # legacy per-type tables
    "failed_jobs",     # transient queue state, ignored
    "migrations",      # Laravel bookkeeping, ignored (counted only)
}

# Small reference tables that live in bundle.json (v1 shape + new kinds).
BUNDLE_JSON_KINDS = {
    "settings", "server_groups", "server_routes", "server_machines",
    "plans", "servers", "payments", "coupons", "gift_card_templates",
    "invite_codes", "notices", "knowledge", "mail_templates",
    "subscribe_templates",
}

# Everything else goes to chunked JSONL files. File names use the exact
# LegacyMigrationBundle field names, so the Step 3 reader can merge each
# line into the matching Vec.
JSONL_KINDS = [
    "users", "orders", "commission_logs", "gift_card_codes",
    "gift_card_usages", "tickets", "ticket_messages", "mail_logs",
    "stats", "stat_users", "stat_servers", "traffic_reset_logs",
    "machine_load_history", "admin_audit_logs", "access_tokens",
    "subscribe_logs", "subscribe_abuse",
]

# User decision 2026-12-10: subscribe fetch/abuse history is NOT
# migrated (the importer has no such kinds and aborts on them). Every
# row of these kinds is dropped_other with this reason on a fresh
# export -- and a resumed pre-decision bundle must not carry its old
# subscribe files/counts forward either (BJ-L3).
SUBSCRIBE_DROP_KINDS = frozenset({"subscribe_logs", "subscribe_abuse"})
SUBSCRIBE_DROP_REASON = "user_decision_no_subscribe_history"


class Opts:
    def __init__(self, args) -> None:
        self.dump: Path = args.dump
        self.out: Path = args.out
        self.source_tz: str = args.source_tz
        self.chunk_rows: int = args.chunk_rows
        self.mail_log_days: int = args.mail_log_days
        self.load_history_days: int = args.load_history_days
        self.audit_log_days: int = args.audit_log_days
        self.stat_days: int = args.stat_days
        self.resume_dir: Path | None = args.resume
        self.archive: bool = args.archive
        self.override_admin_email: str | None = args.override_admin_email
        self.override_admin_password: str | None = (
            args.override_admin_password)
        self.override_admin_password_hash: str | None = (
            args.override_admin_password_hash)


class Ctx:
    """State shared by both passes and all row transformers."""

    def __init__(self, opts: Opts, report: Report) -> None:
        self.opts = opts
        self.report = report
        if ZoneInfo is None:
            raise DumpError("zoneinfo is unavailable (Python < 3.9)")
        self.tz = ZoneInfo(opts.source_tz)
        self.now = int(datetime.now(timezone.utc).timestamp())
        # Retention cutoffs — the ONE canonical definition (see the
        # module header): calendar months from export start, exactly the
        # original's ResetLog / heartbeat rules, except `stat_users`
        # (most recent 7 days, anchored at the dump's latest
        # `record_at`, finalized after pass 1). The exact epochs are
        # written into the manifest as `retention_cutoffs`; the importer
        # and verifier consume them verbatim. A --*-days flag overrides
        # its kind(s) only (`--stat-days` covers both stat kinds;
        # 0 = keep all). NOTE: the aggregate `v2_stat`
        # kind has NO cutoff — the original never deletes it and the
        # importer imports it in full.
        def _cutoff(canonical: int, days_override: int | None) -> int | None:
            if days_override is None:
                return canonical
            return None if days_override == 0 \
                else self.now - days_override * 86400

        self.cutoffs: dict[str, int | None] = {
            # stat_users is finalized after pass 1 (dump-anchored 7-day
            # window); see finalize_stat_users_cutoff(). It starts as
            # None (keep all) so a pass that never finalizes it cannot
            # silently drop rows.
            "stat_users": None,
            "stat_servers": _cutoff(
                sub_months(self.now, DEFAULT_STAT_MONTHS), opts.stat_days),
            "admin_audit_logs": _cutoff(
                sub_months(self.now, DEFAULT_AUDIT_LOG_MONTHS),
                opts.audit_log_days),
            "machine_load_history": _cutoff(
                self.now - DEFAULT_LOAD_HISTORY_HOURS * 3600,
                opts.load_history_days),
            "mail_logs": None if opts.mail_log_days in (None, 0)
                         else self.now - opts.mail_log_days * 86400,
        }
        # Human-readable record of the effective rule (manifest
        # `retention`); the machine-readable truth is `retention_cutoffs`.
        self.retention: dict = {
            "rule": "original ResetLog/heartbeat (calendar months from "
                    "export start; see docs/migration-bundle.md); "
                    "stat_users: most recent 7 days of dump data "
                    "(user retention policy 2026-12-10)",
            # stat_months now covers stat_servers only; stat_users has
            # its own window (stat_users_days).
            "stat_months": None if opts.stat_days is not None
                          else DEFAULT_STAT_MONTHS,
            "stat_users_days": opts.stat_days
                              if opts.stat_days is not None
                              else DEFAULT_STAT_USER_DAYS,
            "audit_log_months": None if opts.audit_log_days is not None
                               else DEFAULT_AUDIT_LOG_MONTHS,
            "load_history_hours": None
                                if opts.load_history_days is not None
                                else DEFAULT_LOAD_HISTORY_HOURS,
            "mail_log_days": opts.mail_log_days
                             if opts.mail_log_days is not None
                             else DEFAULT_MAIL_LOG_DAYS,
            "overrides_days": {
                k: v for k, v in (
                    ("stat_days", opts.stat_days),
                    ("audit_log_days", opts.audit_log_days),
                    ("load_history_days", opts.load_history_days),
                    ("mail_log_days", opts.mail_log_days),
                ) if v is not None
            },
        }
        # Id sets, built in pass 1 (ids are preserved 1:1, so these are
        # both the source ids and the target ids).
        self.ids: dict[str, set] = {
            k: set() for k in (
                "users", "plans", "server_groups", "servers", "payments",
                "coupons", "tickets", "gift_card_templates", "gift_card_codes",
                "server_machines", "server_routes",
            )
        }
        # Dedup / rewrite maps, built in pass 1 (first id wins).
        self.user_email: dict[str, int] = {}
        self.user_telegram: dict[int, int] = {}
        self.user_uuid: dict[str, int] = {}
        self.user_token: dict[str, int] = {}
        self.server_type_code: dict[tuple, int] = {}
        self.coupon_code: dict[str, int] = {}
        self.order_trade_no: dict[str, int] = {}
        # Clipped trade_nos carried by more than one order (D-M34):
        # commission logs referencing one are ambiguous.
        self.order_trade_no_dupes: set = set()
        self.order_callback: dict[tuple, int] = {}
        self.commission_key: dict[tuple, int] = {}
        self.gift_code: dict[str, int] = {}
        self.invite_code: dict[str, int] = {}
        self.payment_uuid: dict[str, int] = {}
        self.template_name: dict[str, int] = {}   # mail + subscribe templates
        self.pat_token: dict[str, int] = {}
        self.machine_token: dict[str, int] = {}
        # Per-kind tallies: source / exported / quarantined / dropped.
        self.counts: dict[str, dict[str, int]] = {}
        # Tables with no importer (dropped / skipped), with row counts.
        self.dropped_tables: dict[str, dict] = {}
        self.skipped_tables: dict[str, dict] = {}
        self.unmapped_tables: dict[str, int] = {}
        # Schema drift notes: columns present in the dump vs expected.
        self.schema_notes: list[str] = []
        # Extra counters that are not per-kind tallies (users without a
        # legacy id, regenerated uuids/tokens, ...).
        self.extra: dict[str, int] = {}
        # Rewrite audit trails (old -> new), for report.json.
        self.rewrites: dict[str, list] = {
            "coupon_codes": [], "callback_nos": [], "trade_nos": [],
            "user_uuids": [], "user_tokens": [],
        }
        self.orphans: dict[str, list] = {
            "orders_missing_plan": [], "orders_missing_user_quarantined": [],
        }
        # Resume fingerprint sets, filled by cmd_export from the old
        # bundle (empty for a fresh export): exported records without an
        # id, and quarantined raw rows, keyed by kind.
        self.resume_exported_fp: dict[str, set] = {}
        self.resume_quarantined_fp: dict[str, set] = {}
        # Dump CREATE TABLE schemas (table -> {column: type word}),
        # captured in pass 1; as_unix uses them to tell TIMESTAMP (UTC)
        # from DATETIME (--source-tz) columns.
        self.schemas: dict[str, dict[str, str]] = {}
        # Table currently being processed (pass 1 / pass 2); as_unix
        # resolves the column type for this table. None outside a pass.
        self.current_table: str | None = None
        # Plan `prices` source sums in integer cents, per period
        # ("prices.monthly" -> cents); the verifier compares the bundle
        # sums against these so a lost price fails loudly.
        self.source_money: dict[str, int] = {}
        # Plan prices values that could not be parsed (yuan -> cents);
        # the verifier fails the prices check when this is > 0.
        self.source_money_unparseable: int = 0
        # Dropped_other rows listed individually (kind -> [{id, reason,
        # ...}]), so the manifest shows which rows were dropped, not
        # just a total.
        self.dropped_other_rows: dict[str, list] = {}
        # stat_users: latest record_at seen in the dump (pass 1), the
        # anchor for the 7-day retention window.
        self.stat_users_max_record_at: int | None = None
        # stat_users aggregation (user decision 2026-12-10, option (a)):
        # retained detail rows are folded at export into one row per
        # (user_id, server_rate_bps, record_type, record_at) group,
        # summing u/d exactly, so the bundle satisfies the
        # v2_stat_user unique constraint by construction. The original
        # writes one row per traffic fetch but stamps them all with the
        # same day; the importer upserts per id and would abort the
        # whole transaction on the second row of a group (first real
        # import failed on exactly this). Group key -> aggregated
        # record state; stats are recorded in the manifest so the
        # verifier can prove totals were preserved.
        self.stat_users_agg: dict[tuple, dict] = {}
        self.stat_users_agg_input_rows: int = 0
        self.stat_users_agg_input_u: int = 0
        self.stat_users_agg_input_d: int = 0
        self.stat_users_agg_stats: dict | None = None
        # v2_subscribe_abuse user_ids seen (Rust UNIQUE on user_id).
        self.subscribe_abuse_user_ids: set = set()
        # Admin override (operator flags): primary admin user (lowest
        # id with is_admin=1) found in pass 1; the override (email +
        # bcrypt hash) is applied in transform_user.
        self.primary_admin_id: int | None = None
        self.primary_admin_email: str | None = None
        self.admin_users: list = []  # [(id, email)] for the report
        self.admin_override_email: str | None = opts.override_admin_email
        self.admin_override_hash: str | None = None  # bcrypt hash only
        self.admin_override: dict | None = None  # manifest record
        # True when an override was requested (either flag / env),
        # even if no admin user existed to apply it to.
        self.admin_override_requested: bool = False

    def finalize_stat_users_cutoff(self) -> None:
        """Set the stat_users retention cutoff after pass 1.

        User decision 2026-12-10 ("只留最近一周的"): keep only the most
        recent 7 days of v2_stat_user history. The window is anchored
        at the dump's latest record_at — not at export time — so a
        stale test dump still keeps its most recent week instead of
        dropping everything. --stat-days N overrides the window
        (0 = keep all); the window is N days back from the max
        record_at. stat_servers keeps the export-anchored 2-month rule.
        """
        days = (self.opts.stat_days if self.opts.stat_days is not None
                else DEFAULT_STAT_USER_DAYS)
        if days == 0 or self.stat_users_max_record_at is None:
            self.cutoffs["stat_users"] = None
            return
        self.cutoffs["stat_users"] = (self.stat_users_max_record_at
                                      - days * 86400)

    def stat_users_aggregate(self, rec: dict) -> None:
        """Fold one transformed stat_users record into its group.

        The group key is the target unique key (user_id,
        server_rate_bps, record_type, record_at) with the importer's
        normalizations: missing server_rate_bps defaults to 10_000 and
        a missing record_type defaults to "d" (the importer does the
        same: `unwrap_or(10_000)` and `validate_record_type`'s
        `unwrap_or("d")`). u/d are summed with exact Python ints;
        created_at takes the group's minimum, updated_at the group's
        maximum; the emitted id is the group's minimum id, and the
        server_rate / record_type come from that row.
        """
        key = (rec["user_id"], rec.get("server_rate_bps", 10_000),
               rec.get("record_type") or "d", rec["record_at"])
        u = rec.get("u") or 0
        d = rec.get("d") or 0
        self.stat_users_agg_input_rows += 1
        self.stat_users_agg_input_u += u
        self.stat_users_agg_input_d += d
        grp = self.stat_users_agg.get(key)
        if grp is None:
            self.stat_users_agg[key] = {
                "id": rec["id"],
                "user_id": rec["user_id"],
                "server_rate": rec.get("server_rate"),
                "server_rate_bps": rec.get("server_rate_bps"),
                "record_type": rec.get("record_type"),
                "record_at": rec["record_at"],
                "u": u,
                "d": d,
                "created_at": rec.get("created_at"),
                "updated_at": rec.get("updated_at"),
                "count": 1,
            }
            return
        grp["u"] += u
        grp["d"] += d
        grp["count"] += 1
        if rec["id"] < grp["id"]:
            grp["id"] = rec["id"]
            grp["server_rate"] = rec.get("server_rate")
            grp["server_rate_bps"] = rec.get("server_rate_bps")
            grp["record_type"] = rec.get("record_type")
        ca = rec.get("created_at")
        if ca is not None and (grp["created_at"] is None
                               or ca < grp["created_at"]):
            grp["created_at"] = ca
        ua = rec.get("updated_at")
        if ua is not None and (grp["updated_at"] is None
                               or ua > grp["updated_at"]):
            grp["updated_at"] = ua

    def flush_stat_users_agg(self, writer: "BundleWriter") -> None:
        """Emit one aggregated stat_users record per group, in min-id
        order, and record the aggregation in the manifest stats.

        `merged` counts the rows folded away (input rows minus emitted
        rows), so the tallies still reconcile: source == exported +
        quarantined + dropped_retention + dropped_other + malformed +
        resumed + merged.
        """
        groups = sorted(self.stat_users_agg.values(),
                        key=lambda g: g["id"])
        out_u = 0
        out_d = 0
        for grp in groups:
            rec: dict = {"id": grp["id"], "user_id": grp["user_id"]}
            if grp.get("server_rate") is not None:
                rec["server_rate"] = grp["server_rate"]
            if grp.get("server_rate_bps") is not None:
                rec["server_rate_bps"] = grp["server_rate_bps"]
            rec["u"] = grp["u"]
            rec["d"] = grp["d"]
            if grp.get("record_type") is not None:
                rec["record_type"] = grp["record_type"]
            rec["record_at"] = grp["record_at"]
            if grp.get("created_at") is not None:
                rec["created_at"] = grp["created_at"]
            if grp.get("updated_at") is not None:
                rec["updated_at"] = grp["updated_at"]
            out_u += grp["u"]
            out_d += grp["d"]
            writer.write_record("stat_users", rec, grp["id"])
        n_out = len(groups)
        self.count("stat_users", "exported", n_out)
        self.count("stat_users", "merged",
                   self.stat_users_agg_input_rows - n_out)
        self.stat_users_agg_stats = {
            "input_rows": self.stat_users_agg_input_rows,
            "output_rows": n_out,
            "merged": self.stat_users_agg_input_rows - n_out,
            "groups": n_out,
            "input_u": self.stat_users_agg_input_u,
            "input_d": self.stat_users_agg_input_d,
            "output_u": out_u,
            "output_d": out_d,
            "max_group_rows": max((g["count"] for g in groups),
                                  default=0),
        }

    def drop_other(self, kind: str, rid, reason: str, **detail) -> None:
        """Count a dropped_other row AND record it individually (row id
        + reason) so the manifest lists dropped rows, not just a total.
        Detail values must be ids/names only — never row contents."""
        self.count(kind, "dropped_other")
        entry = {"id": rid, "reason": reason}
        entry.update(detail)
        self.dropped_other_rows.setdefault(kind, []).append(entry)

    def bump(self, name: str, n: int = 1) -> None:
        self.extra[name] = self.extra.get(name, 0) + n

    def count(self, kind: str, key: str, n: int = 1) -> None:
        d = self.counts.setdefault(
            kind, {"source": 0, "exported": 0, "quarantined": 0,
                   "dropped_retention": 0, "dropped_other": 0,
                   "malformed": 0, "resumed": 0, "merged": 0})
        # Older setdefault sites may have created the dict before a
        # tally key existed; backfill so no count raises KeyError.
        for k in ("source", "exported", "quarantined", "dropped_retention",
                  "dropped_other", "malformed", "resumed", "merged"):
            d.setdefault(k, 0)
        d[key] += n

    def _first_wins(self, mapping: dict, key, row_id: int) -> bool:
        """Lowest id wins (D-M32): mysqldump does not guarantee PK
        order, and the importer processes rows in id order, so the
        dedup winner must be the minimum id, not the first row seen
        in dump order. True if this row is (now) the winner."""
        current = mapping.get(key)
        if current is not None and current <= row_id:
            return False
        mapping[key] = row_id
        return True

    def dedup_rewrite(self, code: str, row_id: int, max_len: int,
                      first_map: dict, key=None, key_of=None) -> tuple[str, bool]:
        """m2-style ``-dup-<id>`` rewrite. The first id keeps the value;
        later duplicates get a suffix, probing ``-dup-<id>-<seq>`` until
        the candidate is free (same rule as migrations
        20261201000002). ``first_map`` maps value -> first row id (built
        in pass 1). Returns (final_value, was_rewritten). ``key`` /
        ``key_of`` override the map key when the dedup key is not the
        value itself (orders: (payment_id, callback_no))."""
        lookup = key if key is not None else code
        if first_map.get(lookup) == row_id:
            return code, False
        seq = 0
        while True:
            suffix = f"-dup-{row_id}" if seq == 0 else f"-dup-{row_id}-{seq}"
            candidate = code[: max(0, max_len - len(suffix))] + suffix
            cand_key = key_of(candidate) if key_of is not None else candidate
            if cand_key not in first_map:
                first_map[cand_key] = row_id
                return candidate, True
            seq += 1


def _row_id(row: dict):
    v = row.get("id")
    return v if isinstance(v, int) else None


def _bcrypt_hash_admin_password(password: str) -> str:
    """Hash the admin-override password with bcrypt cost 10.

    Lazy import: the `bcrypt` package is only needed when the override
    flags are used; normal exports stay stdlib-only. The hash is
    `$2b$10$...` (what Python bcrypt emits); the Rust panel verifies
    `$2a$`/`$2b$`/`$2y$` via bcrypt::verify (crates/core/src/crypto/
    password.rs `verify_modern_password`, plus the
    `php_2y_bcrypt_compatibility_works` test), so this verifies on
    login. The plaintext is never stored — callers must drop their
    reference immediately after this returns.
    """
    if not password or len(password.encode("utf-8")) > 128:
        raise DumpError("admin password must be non-empty and "
                        "<= 128 bytes (panel login limit)")
    try:
        import bcrypt
    except ImportError:
        raise DumpError(
            "admin override needs the `bcrypt` package: "
            "pip install bcrypt (only required for --override-admin-*)")
    return bcrypt.hashpw(password.encode("utf-8"),
                         bcrypt.gensalt(rounds=10)).decode("ascii")


def _validate_admin_password_hash(given: str | None) -> str | None:
    """Validate a pre-computed bcrypt hash for the admin override.

    Accepts only cost-10 `$2a$`/`$2b$`/`$2y$` hashes (60 chars) — the
    shapes the Rust panel verifies via bcrypt::verify. Returns the
    hash verbatim when valid, else None. Used by
    --override-admin-password-hash / MIGRATE_ADMIN_PASSWORD_HASH to
    re-apply admin credentials from an earlier bundle without
    re-entering the plaintext password.
    """
    if not isinstance(given, str):
        return None
    given = given.strip()
    if len(given) != 60:
        return None
    m = re.fullmatch(r"\$2[aby]\$10\$[./A-Za-z0-9]{53}", given)
    return given if m else None


def _prepare_admin_override(opts: Opts, ctx: Ctx) -> int | None:
    """Resolve the admin override after pass 1 (needs the primary admin
    id + the user_email map). Returns an exit code to abort with, or
    None to continue. Hashes the password ONCE and drops the plaintext
    references immediately; only the bcrypt hash is kept (ctx).
    """
    want_email = ctx.admin_override_email is not None
    if opts.override_admin_password is not None:
        print("WARNING: --override-admin-password puts the password in "
              "argv (visible in ps/history); prefer MIGRATE_ADMIN_PASSWORD env",
              file=sys.stderr)
    want_pw_plain = (opts.override_admin_password is not None
                     or "MIGRATE_ADMIN_PASSWORD" in os.environ)
    want_pw_hash = (opts.override_admin_password_hash is not None
                    or "MIGRATE_ADMIN_PASSWORD_HASH" in os.environ)
    if want_pw_plain and want_pw_hash:
        print("error: cannot combine --override-admin-password / "
              "MIGRATE_ADMIN_PASSWORD with --override-admin-password-hash "
              "/ MIGRATE_ADMIN_PASSWORD_HASH (plaintext and pre-computed "
              "hash are mutually exclusive)", file=sys.stderr)
        return 2
    want_pw = want_pw_plain or want_pw_hash
    if not want_email and not want_pw:
        return None
    ctx.admin_override_requested = True
    if want_email:
        em = ctx.admin_override_email.strip()
        if not em or "@" not in em or len(em) > 64 or \
                not _email_domain_ascii_ldh_round30(em):
            print("error: --override-admin-email must be a valid email "
                  "<= 64 chars", file=sys.stderr)
            return 2
        ctx.admin_override_email = em
    if want_pw_hash:
        given = (opts.override_admin_password_hash
                 or os.environ.get("MIGRATE_ADMIN_PASSWORD_HASH"))
        ctx.admin_override_hash = _validate_admin_password_hash(given)
        if ctx.admin_override_hash is None:
            print("error: --override-admin-password-hash / "
                  "MIGRATE_ADMIN_PASSWORD_HASH must be a bcrypt hash "
                  "(cost 10, $2a$/$2b$/$2y$, 60 chars)", file=sys.stderr)
            return 2
    elif want_pw:
        plain = (opts.override_admin_password
                 or os.environ.get("MIGRATE_ADMIN_PASSWORD"))
        ctx.admin_override_hash = _bcrypt_hash_admin_password(plain)
        # Drop the plaintext: clear the option field and the local
        # reference (Python strings cannot be zeroed, but no reference
        # to the plaintext remains after this).
        opts.override_admin_password = None
        plain = None
    if ctx.primary_admin_id is None:
        print("WARNING: admin override flags were given but the dump "
              "has no user with is_admin=1; no override was applied.",
              file=sys.stderr)
        return None
    if want_email:
        # A duplicate email would abort the whole import on the UNIQUE
        # email constraint, so fail loudly here instead of producing a
        # bundle that cannot import.
        other = ctx.user_email.get(ctx.admin_override_email.lower())
        if other is not None and other != ctx.primary_admin_id:
            print(f"error: --override-admin-email "
                  f"{ctx.admin_override_email} is already used by user "
                  f"id {other} (not the primary admin id "
                  f"{ctx.primary_admin_id}); refusing to create a "
                  f"duplicate email.", file=sys.stderr)
            return 2
    return None


def _within_retention(ts: int | None, cutoff: int | None) -> bool:
    """True when the row is recent enough to keep (cutoff None keeps all)."""
    if cutoff is None or ts is None:
        return True
    return ts >= cutoff


def sub_months(epoch: int, months: int) -> int:
    """Calendar-month subtraction with day clamping, matching
    `sub_calendar_months` in the importer (`crates/core/src/ops_cli.rs`)
    (and, within 1-3 days at month
    ends, PHP `strtotime('-N month')` in the original's ResetLog — PHP
    overflows e.g. Mar 31 - 1 month to Mar 3 while clamping gives Feb 28;
    clamping keeps MORE rows, which is the safe direction: a row the
    original would have deleted is imported, never the reverse).
    Month arithmetic is done on the Asia/Shanghai wall clock, matching
    the original (app timezone Asia/Shanghai) — the old UTC basis put
    the cutoff up to ~1 day late when the export ran at month-end in
    the 00:00-08:00 Beijing window, dropping boundary rows the
    original would keep."""
    if ZoneInfo is None:  # pragma: no cover - Python < 3.9
        raise DumpError("zoneinfo is unavailable (Python < 3.9)")
    dt = datetime.fromtimestamp(epoch, tz=ZoneInfo("Asia/Shanghai"))
    month = dt.month - months
    year = dt.year + (month - 1) // 12
    month = (month - 1) % 12 + 1
    day = min(dt.day, calendar.monthrange(year, month)[1])
    return int(dt.replace(year=year, month=month, day=day).timestamp())


# ---------------------------------------------------------------------------
# Pass 1: collect id sets, dedup maps, counts, drift notes
# ---------------------------------------------------------------------------

def pass1_collect(parser: DumpParser, ctx: Ctx) -> None:
    for event in parser.iter_events(WANTED_TABLES):
        if event[0] == "create":
            _, table, columns = event
            # Keep the CREATE TABLE column types: as_unix needs them to
            # tell TIMESTAMP (UTC) from DATETIME (--source-tz).
            ctx.schemas[table] = {name: typ for name, typ in columns}
            continue
        _, table, row = event
        ctx.current_table = table
        kind = TABLE_TO_KIND.get(table)
        rid = _row_id(row)
        if table == "v2_log":
            d = ctx.dropped_tables.setdefault(
                "v2_log", {"rows": 0, "min_created_at": None,
                           "max_created_at": None})
            d["rows"] += 1
            ts = as_unix(row.get("created_at"), ctx, rid, "created_at")
            if ts is not None:
                if d["min_created_at"] is None or ts < d["min_created_at"]:
                    d["min_created_at"] = ts
                if d["max_created_at"] is None or ts > d["max_created_at"]:
                    d["max_created_at"] = ts
            continue
        if table == "v2_plugins":
            ctx.skipped_tables.setdefault("v2_plugins", {"rows": 0, "reason":
                "user decision: no plugin data is imported, native or external"})
            ctx.skipped_tables["v2_plugins"]["rows"] += 1
            continue
        if kind is None:
            continue  # legacy server tables / failed_jobs: counted only
        if rid is not None and rid > 0:
            idset = ctx.ids.get(kind)
            if idset is not None:
                idset.add(rid)
        if kind == "users" and rid is not None:
            email = row.get("email")
            if isinstance(email, str) and email.strip():
                # Dedup on the value that will actually be imported:
                # trimmed, lowercased, truncated to the PG limit --
                # two emails sharing a 64-char prefix collide AFTER
                # truncation (D-M33).
                ctx._first_wins(
                    ctx.user_email, email.strip().lower()[:64], rid)
            tg = row.get("telegram_id")
            # Round-7 D7-P1-1: telegram_id <= 0 means unbound;
            # registering it made the second 0-user quarantine as
            # duplicate_telegram_id.
            if isinstance(tg, int) and tg > 0:
                ctx._first_wins(ctx.user_telegram, tg, rid)
            uuid = row.get("uuid")
            if isinstance(uuid, str) and uuid:
                # PG uuid compares by value: case variants collide.
                ctx._first_wins(ctx.user_uuid, uuid.strip().lower(), rid)
            token = row.get("token")
            if isinstance(token, str) and token:
                ctx._first_wins(ctx.user_token, token, rid)
            if as_bool(row.get("is_admin")):
                # Admin override target: the PRIMARY admin is the
                # lowest id with is_admin=1.
                if isinstance(email, str) and email.strip():
                    ctx.admin_users.append((rid, email.strip()))
                if ctx.primary_admin_id is None or rid < ctx.primary_admin_id:
                    ctx.primary_admin_id = rid
                    if isinstance(email, str) and email.strip():
                        ctx.primary_admin_email = email.strip()
        elif kind == "servers" and rid is not None:
            t = row.get("type")
            code = row.get("code")
            if isinstance(t, str) and isinstance(code, str) and code != "":
                ctx._first_wins(ctx.server_type_code,
                                (t.strip().lower(), code), rid)
        elif kind == "coupons" and rid is not None:
            code = row.get("code")
            if isinstance(code, str) and code:
                # Clip to the PG limit first: dedup is computed on the
                # value that will actually be imported (see transform).
                ctx._first_wins(ctx.coupon_code, code[:64], rid)
        elif kind == "orders" and rid is not None:
            tn = row.get("trade_no")
            if isinstance(tn, str) and tn:
                if ctx.order_trade_no.get(tn[:36]) not in (None, rid):
                    ctx.order_trade_no_dupes.add(tn[:36])
                ctx._first_wins(ctx.order_trade_no, tn[:36], rid)
            cb = row.get("callback_no")
            pid = row.get("payment_id")
            if isinstance(cb, str) and cb != "" and isinstance(pid, int):
                ctx._first_wins(ctx.order_callback, (pid, cb[:255]), rid)
        elif kind == "commission_logs" and rid is not None:
            tn = row.get("trade_no")
            inv = row.get("invite_user_id")
            if isinstance(tn, str) and isinstance(inv, int):
                ctx._first_wins(ctx.commission_key, (tn[:36], inv), rid)
        elif kind == "gift_card_codes" and rid is not None:
            code = row.get("code")
            if isinstance(code, str) and code:
                ctx._first_wins(ctx.gift_code, code, rid)
        elif kind == "invite_codes" and rid is not None:
            code = row.get("code")
            if isinstance(code, str) and code:
                ctx._first_wins(ctx.invite_code, code, rid)
        elif kind == "payments" and rid is not None:
            uuid = row.get("uuid")
            if isinstance(uuid, str) and uuid:
                ctx._first_wins(ctx.payment_uuid, uuid, rid)
        elif kind in ("mail_templates", "subscribe_templates") and rid is not None:
            name = row.get("name")
            if isinstance(name, str) and name:
                # Round-4 T6 (D4-M4): dedup on the stored form.
                # PG name is VARCHAR(64); two names sharing a
                # 64-char prefix collide at import, so the later
                # one quarantines here instead of aborting the
                # whole import there.
                ctx._first_wins(ctx.template_name, (kind, name[:64]), rid)
        elif kind == "access_tokens" and rid is not None:
            token = row.get("token")
            if isinstance(token, str) and token:
                ctx._first_wins(ctx.pat_token, token, rid)
        elif kind == "server_machines" and rid is not None:
            token = row.get("token")
            if isinstance(token, str) and token:
                ctx._first_wins(ctx.machine_token, token, rid)
        elif kind == "stat_users":
            # Anchor for the 7-day retention window (user decision
            # 2026-12-10): the latest record_at in the dump.
            ra = row.get("record_at")
            iv = None
            if isinstance(ra, bool):
                iv = None
            elif isinstance(ra, int):
                iv = ra
            elif isinstance(ra, Decimal):
                iv = int(ra)
            if iv is not None and iv > 0 and (
                    ctx.stat_users_max_record_at is None
                    or iv > ctx.stat_users_max_record_at):
                ctx.stat_users_max_record_at = iv

    # Unmapped v2_* tables: present in the dump, no importer, not a known
    # drop/skip. The operator should know they were seen and left out.
    known = set(TABLE_TO_KIND) | {
        "v2_log", "v2_plugins", "failed_jobs",
        "v2_server_hysteria", "v2_server_shadowsocks", "v2_server_trojan",
        "v2_server_vless", "v2_server_vmess",
    }
    # Source counts come from the parser's tuple counts, so malformed
    # rows (skipped before any transform) are still accounted for and
    # the manifest reconciles: source == exported + quarantined +
    # dropped_retention + dropped_other + malformed.
    for table, kind in TABLE_TO_KIND.items():
        d = ctx.counts.setdefault(
            kind, {"source": 0, "exported": 0, "quarantined": 0,
                   "dropped_retention": 0, "dropped_other": 0,
                   "malformed": 0})
        d["source"] = parser.tables_seen.get(table, 0)
        d["malformed"] = parser.malformed.get(table, 0)
    for table, n in parser.tables_seen.items():
        if table.startswith("v2_") and table not in known:
            ctx.unmapped_tables[table] = n
    # Tables with no importer that are not "unmapped" (known drops):
    # failed_jobs (transient queue state) and migrations (Laravel
    # bookkeeping) are recorded visibly in dropped_tables, not silently
    # skipped.
    for table, reason in (
            ("failed_jobs", "transient queue state; never imported"),
            ("migrations", "Laravel bookkeeping; no PG equivalent")):
        n = parser.tables_seen.get(table, 0)
        if n:
            ctx.dropped_tables.setdefault(
                table, {"rows": n, "reason": reason})
    if parser.decode_replacements:
        # Corrupt bytes would export as U+FFFD replacement characters
        # in emails/passwords/tokens (D-M31) -- fail loudly instead of
        # producing a silently corrupted bundle.
        raise DumpError(
            f"dump contains {parser.decode_replacements} line(s) that "
            "are not valid UTF-8; re-dump with --default-character-set="
            "utf8mb4")
    if parser.bare_token_count:
        ctx.report.warn("bare_token_in_insert",
                        example=f"{parser.bare_token_count} values")
    # Schema drift notes: columns the v2 spec expects but the dump lacks,
    # and columns the dump has that the spec does not map.
    for table, cols in parser.schemas.items():
        kind = TABLE_TO_KIND.get(table)
        if kind is None:
            continue
        names = {c for c, _ in cols}
        expected = EXPECTED_COLUMNS.get(table, set())
        missing = sorted(expected - names)
        if missing:
            ctx.schema_notes.append(
                f"{table}: columns absent from dump (fields omitted from "
                f"bundle): {', '.join(missing)}")
        extra = sorted(names - expected - {"id"})
        if extra:
            ctx.schema_notes.append(
                f"{table}: unmapped columns present in dump (values "
                f"dropped): {', '.join(extra)}")


# Columns the v2 spec maps, per source table. Used only for the drift
# report (pass 1); the transforms themselves are column-presence driven.
EXPECTED_COLUMNS = {
    "v2_settings": {"group", "type", "name", "value"},
    "v2_server_group": {"name", "created_at", "updated_at"},
    "v2_server_route": {"remarks", "match", "action", "action_value",
                        "created_at", "updated_at"},
    "v2_server_machine": {"name", "token", "notes", "is_active",
                          "last_seen_at", "load_status", "created_at",
                          "updated_at"},
    "v2_plan": {"group_id", "transfer_enable", "name", "speed_limit",
                "device_limit", "show", "sell", "renew", "content", "sort",
                "tags", "reset_traffic_method", "capacity_limit",
                "month_price", "quarter_price", "half_year_price",
                "year_price", "two_year_price", "three_year_price",
                "onetime_price", "reset_price", "prices", "created_at",
                "updated_at"},
    "v2_server": {"type", "code", "parent_id", "machine_id", "group_ids",
                  "route_ids", "name", "rate", "rate_time_enable",
                  "rate_time_ranges", "transfer_enable", "u", "d", "host",
                  "port", "server_port", "tags", "excludes", "ips",
                  "protocol_settings", "custom_outbounds", "custom_routes",
                  "cert_config", "show", "enabled", "sort", "created_at",
                  "updated_at"},
    "v2_payment": {"uuid", "payment", "name", "icon", "config",
                   "notify_domain", "handling_fee_fixed",
                   "handling_fee_percent", "enable", "sort", "created_at",
                   "updated_at"},
    "v2_coupon": {"code", "name", "type", "value", "show", "limit_use",
                  "limit_use_with_user", "limit_plan_ids", "limit_period",
                  "started_at", "ended_at", "created_at", "updated_at"},
    "v2_gift_card_template": {"name", "description", "type", "status",
                              "conditions", "rewards", "limits",
                              "special_config", "icon", "background_image",
                              "theme_color", "sort", "admin_id",
                              "created_at", "updated_at"},
    "v2_invite_code": {"user_id", "code", "status", "pv", "created_at",
                       "updated_at"},
    "v2_notice": {"sort", "title", "content", "show", "img_url", "tags",
                  "created_at", "updated_at"},
    "v2_knowledge": {"language", "category", "title", "body", "sort",
                     "show", "created_at", "updated_at"},
    "v2_mail_templates": {"name", "subject", "content", "created_at",
                          "updated_at"},
    "v2_subscribe_templates": {"name", "content", "created_at", "updated_at"},
    "v2_user": {"invite_user_id", "parent_id", "telegram_id", "email",
                "password", "password_algo", "password_salt", "balance",
                "discount", "commission_type", "commission_rate",
                "commission_auto_check", "commission_balance", "t", "u", "d",
                "transfer_enable", "banned", "is_admin", "is_staff",
                "last_login_at", "last_login_ip", "uuid", "group_id",
                "plan_id", "speed_limit", "device_limit", "online_count",
                "last_online_at", "remind_expire", "remind_traffic",
                "token", "expired_at", "next_reset_at", "last_reset_at",
                "reset_count", "remarks", "created_at", "updated_at"},
    "v2_order": {"invite_user_id", "user_id", "plan_id", "coupon_id",
                 "payment_id", "type", "period", "trade_no", "callback_no",
                 "total_amount", "handling_amount", "discount_amount",
                 "surplus_amount", "surplus_credit", "refund_amount",
                 "balance_amount", "surplus_order_ids", "status",
                 "commission_status", "commission_balance",
                 "actual_commission_balance", "paid_at", "created_at",
                 "updated_at"},
    "v2_commission_log": {"invite_user_id", "user_id", "trade_no",
                          "order_amount", "get_amount", "created_at",
                          "updated_at"},
    "v2_gift_card_code": {"template_id", "code", "batch_id", "status",
                          "user_id", "used_at", "expires_at",
                          "actual_rewards", "usage_count", "max_usage",
                          "metadata", "created_at", "updated_at"},
    "v2_gift_card_usage": {"code_id", "template_id", "user_id",
                           "invite_user_id", "rewards_given",
                           "invite_rewards", "user_level_at_use",
                           "plan_id_at_use", "multiplier_applied",
                           "ip_address", "user_agent", "notes", "created_at"},
    "v2_ticket": {"user_id", "subject", "level", "status", "reply_status",
                  "last_reply_user_id", "created_at", "updated_at"},
    "v2_ticket_message": {"user_id", "ticket_id", "message", "created_at",
                          "updated_at"},
    "v2_mail_log": {"email", "subject", "template_name", "error",
                    "created_at", "updated_at"},
    "v2_stat": {"record_at", "record_type", "order_count", "order_total",
                "commission_count", "commission_total", "paid_count",
                "paid_total", "register_count", "invite_count",
                "transfer_used_total", "created_at", "updated_at"},
    "v2_stat_user": {"user_id", "server_rate", "u", "d", "record_type",
                     "record_at", "created_at", "updated_at"},
    "v2_stat_server": {"server_id", "server_type", "u", "d", "record_type",
                       "record_at", "created_at", "updated_at"},
    "v2_traffic_reset_logs": {"user_id", "reset_type", "reset_time",
                              "old_upload", "old_download", "old_total",
                              "new_upload", "new_download", "new_total",
                              "trigger_source", "metadata", "created_at",
                              "updated_at"},
    "v2_server_machine_load_history": {"machine_id", "cpu", "mem_total",
                                       "mem_used", "disk_total", "disk_used",
                                       "net_in_speed", "net_out_speed",
                                       "recorded_at", "created_at",
                                       "updated_at"},
    "v2_admin_audit_log": {"admin_id", "action", "method", "uri",
                           "request_data", "ip", "created_at", "updated_at"},
    "v2_subscribe_log": {"user_id", "ip", "ip_region", "user_agent",
                         "token", "created_at"},
    "v2_subscribe_abuse": {"user_id", "unique_ip_count", "ip_list",
                           "action_taken", "details", "created_at"},
    "personal_access_tokens": {"tokenable_type", "tokenable_id", "name",
                               "token", "abilities", "last_used_at",
                               "expires_at", "created_at", "updated_at"},
}

# ---------------------------------------------------------------------------
# Row transforms (MySQL row dict -> bundle record dict)
#
# Conventions, mirroring crates/core/src/ops_cli.rs (the structs are the
# spec; the bundle keys below are the struct field names):
#   * A field is emitted only when its source column exists in the dump.
#     A NULL source value is emitted as JSON null when the importer field
#     is Option<...>, and omitted when the importer field is a plain bool
#     or i64 with a serde default (null would fail deserialization).
#   * Dangling FK policy (see the v2 spec): the exporter quarantines only
#     rows that would ABORT the import (a required FK with no importer
#     skip path). Nullable FKs the importer nulls-and-counts (orders'
#     coupon/payment/invite refs, gift-code user, gift-usage invite ref,
#     ticket last-reply ref, server parent/machine, user invite/parent)
#     are preserved verbatim. user/plan group_id and plan_id are nulled
#     by the exporter (no importer handling exists for them). Orders
#     whose plan is gone are preserved and flagged for the orphan-plan
#     sentinel (importer remaps + reports, never drops).
#   * Timestamps: unix ints, 0/negative -> null (bundle convention).
#   * Money: integer cents, passthrough. Rates: both the decimal form
#     and the *_bps integer form are emitted where the struct has both
#     (the *_bps value wins on import).
# ---------------------------------------------------------------------------

import uuid as _uuid_mod


def _regen_identity(kind: str, old: str, rid, existing: dict) -> str:
    """Deterministic fresh identity for a duplicate user uuid/token.

    uuid5 over (tool, kind, old value, row id): the same dump always
    produces the same replacement, so repeated exports are
    byte-identical and resume fingerprints stay stable. ``kind`` is
    "uuid" (36-char form) or "token" (32-hex form). Falls back to a
    random uuid4 if the derived value collides with an existing one.
    """
    derived = _uuid_mod.uuid5(
        _uuid_mod.NAMESPACE_URL, f"export-mysql:{kind}:{old}:{rid}")
    value = str(derived) if kind == "uuid" else derived.hex
    if value in existing:
        fallback = _uuid_mod.uuid4()
        return str(fallback) if kind == "uuid" else fallback.hex
    return value


def _req_id(row: dict, ctx: Ctx, kind: str) -> int:
    rid = _row_id(row)
    if rid is None or rid <= 0:
        raise Quarantine("missing_id")
    return rid


def _req_str(row: dict, field: str) -> str:
    v = row.get(field)
    if v is None:
        raise Quarantine(f"missing_{field}")
    if isinstance(v, bytes):
        v = v.decode("utf-8", errors="replace")
    return str(v)


def _req_nonempty_str(row: dict, field: str) -> str:
    v = _req_str(row, field)
    if v == "":
        raise Quarantine(f"empty_{field}")
    return v


def _opt_int(row: dict, ctx: Ctx, rid, field):
    if field not in row:
        return None, False
    return as_int(row.get(field), ctx, rid, field), True


def _opt_ts(row: dict, ctx: Ctx, rid, field):
    if field not in row:
        return None, False
    return as_unix(row.get(field), ctx, rid, field), True


def _put(rec: dict, key: str, value, present: bool) -> None:
    if present:
        rec[key] = value


def _put_bool_default(rec: dict, key: str, row: dict, field: str) -> None:
    """Plain-bool importer field (serde default): emit only when non-NULL."""
    if field in row and row.get(field) is not None:
        rec[key] = as_bool(row.get(field))


def _put_plain_int(rec: dict, key: str, row: dict, ctx: Ctx, rid,
                   field: str, default: int = 0) -> None:
    """Plain-i64 importer field: emit an int, defaulting when NULL."""
    if field in row:
        v = as_int(row.get(field), ctx, rid, field)
        rec[key] = default if v is None else v


def _fk_null(value, idset: set, ctx: Ctx, rid, field: str):
    """Exporter-nulled FK (user/plan group_id, plan_id): dangling -> NULL.

    There is no importer handling for these, so a dangling value would
    fail the FK constraint and abort the whole import.
    """
    if value is None:
        return None
    if isinstance(value, int) and value > 0 and value in idset:
        return value
    ctx.report.warn(f"dangling_{field}", rid)
    return None


def _fk_required(value, idset: set, ctx: Ctx, rid, field: str) -> int:
    """Required FK: missing or dangling -> quarantine the row."""
    if not isinstance(value, int) or value <= 0:
        raise Quarantine(f"missing_{field}")
    if value not in idset:
        raise Quarantine(f"dangling_{field}")
    return value


def _fk_preserve(value, idset: set, ctx: Ctx, rid, field: str):
    """FK the importer nulls-and-counts: preserve verbatim, warn if dangling."""
    if value is None:
        return None
    if not isinstance(value, int) or value <= 0:
        ctx.report.warn(f"bad_{field}", rid)
        return None
    if value not in idset:
        ctx.report.warn(f"dangling_{field}", rid)
    return value


def _clip(row: dict, kind: str, field: str, ctx: Ctx, rid):
    v = row.get(field)
    if v is None:
        return None
    limit = PG_LIMITS.get((kind, field))
    if limit is not None and isinstance(v, str) and len(v) > limit:
        ctx.report.warn(f"truncated_{field}", rid)
        ctx.bump("strings_truncated")
        return v[:limit]
    return v


def _timestamps(rec: dict, row: dict, ctx: Ctx, rid) -> None:
    for field in ("created_at", "updated_at"):
        if field in row:
            rec[field] = as_unix(row.get(field), ctx, rid, field)


# --- settings (bundle.json; handled in pass 2, not via a record fn) --------

def _encode_setting_value(value):
    """Mirror SettingService::encode_setting_value (D-M37): bool ->
    "1"/"0" (never Python "True"), integral numbers without a decimal
    point, strings verbatim, NULL stays None."""
    if value is None:
        return None
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="replace")
    if isinstance(value, Decimal):
        return str(int(value)) if value == value.to_integral_value() \
            else format(value.normalize(), "f")
    if isinstance(value, float):
        return str(int(value)) if value.is_integer() else repr(value)
    return str(value)


def transform_settings(row: dict, ctx: Ctx, settings: dict, meta: dict) -> None:
    name = row.get("name")
    if not isinstance(name, str) or not name.strip():
        ctx.report.warn("setting_missing_name")
        ctx.count("settings", "dropped_other")
        return
    key = name.strip().lower()
    # Duplicate winner = the batch-5 DB migration rule (D-M37): the
    # exact-lowercase row if present, else the most recently updated
    # (id breaks ties) -- NOT first-in-dump. The loser is counted
    # dropped_other either way.
    rank = (1 if name.strip() == key else 0,
            as_unix(row.get("updated_at"), ctx, _row_id(row), "updated_at")
            or 0,
            _row_id(row) or 0)
    ranks = getattr(ctx, "settings_rank", None)
    if ranks is None:
        ranks = ctx.settings_rank = {}
    if key in settings:
        ctx.drop_other("settings", key, "duplicate_setting_name", name=key)
        ctx.report.warn("duplicate_setting_name", example=key)
        if rank <= ranks.get(key, (0, 0, 0)):
            return
        # This row wins: fall through and overwrite value + meta.
    ranks[key] = rank
    settings[key] = _encode_setting_value(row.get("value"))
    group = row.get("group")
    typ = row.get("type")
    entry = {}
    if isinstance(group, str) and group != "":
        entry["group"] = group
    if isinstance(typ, str) and typ != "":
        entry["type"] = typ
    if entry:
        meta[key] = entry
    else:
        meta.pop(key, None)


# --- v1 kinds ---------------------------------------------------------------

def transform_server_group(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "server_groups")
    rec = {"id": rid, "name": _req_str(row, "name")}
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_server_route(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "server_routes")
    rec = {
        "id": rid,
        "remarks": _req_str(row, "remarks"),
        "match": json_array(row.get("match"), ctx, rid, "match"),
        "action": _req_str(row, "action"),
    }
    if "action_value" in row:
        rec["action_value"] = row.get("action_value")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_server_machine(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "server_machines")
    token = _req_nonempty_str(row, "token")
    if ctx.machine_token.get(token) != rid:
        raise Quarantine("duplicate_token")
    rec = {
        "id": rid,
        "name": _req_str(row, "name"),
        "token": token,
    }
    if "notes" in row:
        rec["notes"] = row.get("notes")
    if "is_active" in row:
        rec["is_active"] = as_bool(row.get("is_active"))
    if "last_seen_at" in row:
        rec["last_seen_at"] = as_unix(row.get("last_seen_at"), ctx, rid,
                                      "last_seen_at")
    if "load_status" in row:
        rec["load_status"] = json_free(row.get("load_status"), ctx, rid,
                                       "load_status")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_plan(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "plans")
    group_id = row.get("group_id")
    if not isinstance(group_id, int) or group_id <= 0:
        raise Quarantine("missing_group_id")
    if group_id not in ctx.ids["server_groups"]:
        # LegacyPlanRecord.group_id is a plain i64 (no Option): a plan
        # whose group is gone cannot be represented with NULL, so the
        # row is quarantined rather than pointed at a wrong group.
        raise Quarantine("dangling_group_id")
    transfer = as_int(row.get("transfer_enable"), ctx, rid, "transfer_enable")
    if transfer is None:
        raise Quarantine("missing_transfer_enable")
    rec = {
        "id": rid,
        "group_id": group_id,
        # Plan quota is GB in the bundle; the importer converts GB->bytes
        # (plan_transfer_to_bytes). Emitted verbatim from the dump.
        "transfer_enable": transfer,
        "name": _req_str(row, "name"),
    }
    for field in ("speed_limit", "device_limit", "sort", "capacity_limit"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    for field in ("show", "sell", "renew"):
        _put_bool_default(rec, field, row, field)
    if "content" in row:
        rec["content"] = row.get("content")
    if "tags" in row:
        rec["tags"] = json_array(row.get("tags"), ctx, rid, "tags")
    if "reset_traffic_method" in row:
        v = as_int(row.get("reset_traffic_method"), ctx, rid,
                   "reset_traffic_method")
        if v is not None and v not in (0, 1, 2, 3, 4):
            ctx.report.warn("unknown_reset_traffic_method", rid)
        rec["reset_traffic_method"] = v
    for field in ("month_price", "quarter_price", "half_year_price",
                  "year_price", "two_year_price", "three_year_price",
                  "onetime_price", "reset_price"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "prices" in row:
        # The `prices` TEXT JSON is the authoritative price map (new
        # period keys, yuan-decimal strings -> integer cents); the
        # importer merges legacy columns under it, explicit wins.
        prices = parse_prices_json(row.get("prices"), ctx, rid)
        if prices:
            rec["prices"] = prices
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_server(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "servers")
    stype = row.get("type")
    if not isinstance(stype, str) or not stype.strip():
        raise Quarantine("missing_type")
    stype = stype.strip().lower()
    code = row.get("code")
    if isinstance(code, str):
        code = code if code != "" else None
    elif code is not None:
        code = str(code)
    if code is not None and ctx.server_type_code.get((stype, code)) != rid:
        raise Quarantine("duplicate_type_code")
    host = _req_str(row, "host")
    server_port = as_int(row.get("server_port"), ctx, rid, "server_port")
    if server_port is None:
        raise Quarantine("missing_server_port")
    if "port" not in row or row.get("port") is None:
        raise Quarantine("missing_port")
    rec = {
        "id": rid,
        "type": stype,
        "code": code,
        "name": _req_str(row, "name"),
        "host": host,
        "port": row.get("port"),
        "server_port": server_port,
    }
    if "parent_id" in row:
        rec["parent_id"] = _fk_preserve(row.get("parent_id"),
                                        ctx.ids["servers"], ctx, rid,
                                        "parent_id")
    if "machine_id" in row:
        rec["machine_id"] = _fk_preserve(row.get("machine_id"),
                                         ctx.ids["server_machines"], ctx, rid,
                                         "machine_id")
    if "group_ids" in row:
        rec["group_ids"] = json_array(row.get("group_ids"), ctx, rid,
                                      "group_ids")
    if "route_ids" in row:
        rec["route_ids"] = json_array(row.get("route_ids"), ctx, rid,
                                      "route_ids")
    if "rate" in row and row.get("rate") is not None:
        v = row.get("rate")
        rec["rate"] = str(v) if isinstance(v, (int, Decimal)) else str(v)
    if "rate_time_enable" in row:
        rec["rate_time_enable"] = as_bool(row.get("rate_time_enable"))
    if "rate_time_ranges" in row:
        rec["rate_time_ranges"] = json_free(row.get("rate_time_ranges"), ctx,
                                            rid, "rate_time_ranges")
    for field in ("transfer_enable", "u", "d"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "tags" in row:
        rec["tags"] = json_array(row.get("tags"), ctx, rid, "tags")
    if "excludes" in row:
        rec["excludes"] = json_free(row.get("excludes"), ctx, rid, "excludes")
    if "ips" in row:
        rec["ips"] = json_free(row.get("ips"), ctx, rid, "ips")
    if "protocol_settings" in row:
        rec["protocol_settings"] = json_object_default(
            row.get("protocol_settings"), ctx, rid, "protocol_settings", {})
    for field in ("custom_outbounds", "custom_routes", "cert_config"):
        if field in row:
            rec[field] = json_free(row.get(field), ctx, rid, field)
    _put_bool_default(rec, "show", row, "show")
    if "enabled" in row:
        rec["enabled"] = as_bool(row.get("enabled"))
    if "sort" in row:
        rec["sort"] = as_int(row.get("sort"), ctx, rid, "sort")
    _timestamps(rec, row, ctx, rid)
    return rec


def _email_domain_ascii_ldh_round30(email: str) -> bool:
    """Round-30 D30-P2-1 (`round30_exporter_email_isolation`):
    same ASCII-LDH domain rule verify/importer both-reject
    (round-29). No stdlib idna conversion (IDNA2003
    transitional mapping would silently change identity)."""
    if "@" not in email:
        return True
    domain = email.rsplit("@", 1)[1].strip()
    if not domain or len(domain) > 253:
        return False
    for label in domain.split("."):
        if not (1 <= len(label) <= 63):
            return False
        if label.startswith("-") or label.endswith("-"):
            return False
        if not all(c.isascii() and (c.isalnum() or c == "-")
                   for c in label):
            return False
    return True


def transform_user(row: dict, ctx: Ctx) -> dict:
    rid = _row_id(row)
    email = row.get("email")
    if not isinstance(email, str) or not email.strip():
        raise Quarantine("empty_email")
    email = email.strip()
    if ctx.user_email.get(email.lower()[:64]) not in (None, rid):
        raise Quarantine("duplicate_email")
    tg = row.get("telegram_id")
    if isinstance(tg, int) and tg > 0 and ctx.user_telegram.get(tg) not in (None, rid):
        raise Quarantine("duplicate_telegram_id")
    password = row.get("password")
    if not isinstance(password, str) or password == "":
        if isinstance(password, bytes) and password:
            password = password.decode("utf-8", errors="replace")
        else:
            raise Quarantine("missing_password")
    rec: dict = {}
    if isinstance(rid, int) and rid > 0:
        rec["id"] = rid
    else:
        # No legacy id: the importer assigns a fresh sequence id and
        # counts the row in users_without_id; that user's history rows
        # cannot be FK-remapped. Should be 0 for a real migration.
        ctx.bump("users_without_id")
    if "invite_user_id" in row:
        rec["invite_user_id"] = _fk_preserve(row.get("invite_user_id"),
                                             ctx.ids["users"], ctx, rid,
                                             "invite_user_id")
    if "parent_id" in row:
        # Emitted only when the column exists on the live panel (the
        # upstream repo has no parent_id column on v2_user).
        rec["parent_id"] = _fk_preserve(row.get("parent_id"),
                                        ctx.ids["users"], ctx, rid,
                                        "parent_id")
    if "telegram_id" in row:
        tg_val = as_int(tg, ctx, rid, "telegram_id")
        if tg_val is not None and tg_val <= 0:
            ctx.bump("telegram_id_nonpositive_nulled")
            tg_val = None
        rec["telegram_id"] = tg_val
    limit = PG_LIMITS.get(("users", "email"))
    if limit is not None and len(email) > limit:
        ctx.report.warn("truncated_email", rid)
        ctx.bump("strings_truncated")
        email = email[:limit]
    # Round-30 D30-P2-1 (`round30_exporter_email_isolation`):
    # a non-ASCII-LDH domain row quarantines alone (like
    # empty/duplicate) instead of poisoning the whole
    # bundle at verify/importer. Primary admin with a
    # validated override email is exempt (row emits the
    # override, declaration keeps the old address).
    if not _email_domain_ascii_ldh_round30(email) and not (
            rid == ctx.primary_admin_id
            and ctx.admin_override_email is not None):
        raise Quarantine("email_domain_not_ascii_ldh")
    rec["email"] = email
    rec["password"] = password
    if "password_algo" in row:
        rec["password_algo"] = row.get("password_algo")
    if "password_salt" in row:
        rec["password_salt"] = row.get("password_salt")
    if rid == ctx.primary_admin_id and (
            ctx.admin_override_email is not None
            or ctx.admin_override_hash is not None):
        # Admin override (operator flags): known admin identity for
        # staging testing. Only the PRIMARY admin is changed; other
        # admin users are untouched (listed in the manifest/report).
        # password_algo MUST stay None (not "bcrypt"): the Rust
        # verifier dispatches on it, and any non-legacy, non-None
        # value errors as "Unsupported legacy password_algo"
        # (password.rs); None takes the modern path, where a $2b$
        # hash verifies via bcrypt::verify.
        old_email = rec["email"]
        if ctx.admin_override_email is not None:
            rec["email"] = ctx.admin_override_email
        if ctx.admin_override_hash is not None:
            rec["password"] = ctx.admin_override_hash
            rec["password_algo"] = None
            rec["password_salt"] = None
        ctx.admin_override = {
            "user_id": rid,
            "old_email": old_email,
            "new_email": rec["email"],
            "password_changed": ctx.admin_override_hash is not None,
            "password_cost": 10 if ctx.admin_override_hash is not None
                           else None,
        }
    _put_plain_int(rec, "balance", row, ctx, rid, "balance")
    if "discount" in row:
        rec["discount"] = _clamp_warn(
            ctx, rid, "discount",
            as_int(row.get("discount"), ctx, rid, "discount"), 0, 100)
    if "commission_type" in row:
        v = as_int(row.get("commission_type"), ctx, rid, "commission_type")
        if v is not None and v not in (0, 1, 2):
            ctx.report.warn("unknown_commission_type", rid)
        rec["commission_type"] = v
    if "commission_rate" in row:
        rec["commission_rate"] = _clamp_warn(
            ctx, rid, "commission_rate",
            as_int(row.get("commission_rate"), ctx, rid, "commission_rate"),
            0, 100)
    if "commission_auto_check" in row:
        rec["commission_auto_check"] = as_bool(row.get("commission_auto_check"))
    _put_plain_int(rec, "commission_balance", row, ctx, rid,
                   "commission_balance")
    if "t" in row:
        rec["t"] = as_unix(row.get("t"), ctx, rid, "t")
    _put_plain_int(rec, "u", row, ctx, rid, "u")
    _put_plain_int(rec, "d", row, ctx, rid, "d")
    _put_plain_int(rec, "transfer_enable", row, ctx, rid, "transfer_enable")
    for field in ("banned", "is_admin", "is_staff"):
        _put_bool_default(rec, field, row, field)
    if "last_login_at" in row:
        rec["last_login_at"] = as_unix(row.get("last_login_at"), ctx, rid,
                                       "last_login_at")
    if "last_login_ip" in row:
        # ip2long integer (or a dotted-quad string); the importer
        # converts an int to dotted-quad. Emitted verbatim.
        rec["last_login_ip"] = row.get("last_login_ip")
    # uuid / token: a duplicate in the source cannot be imported (UNIQUE
    # in PG). The later row gets a fresh value and is reported, so the
    # user keeps their account and can re-issue their subscription link;
    # silently reusing the value would abort the whole import. The
    # replacement is deterministic (uuid5 over tool + kind + old value
    # + row id) so repeated exports are byte-identical and resume
    # fingerprints stay stable; a uuid4 fallback covers the
    # astronomically unlikely derived collision.
    if "uuid" in row:
        u = row.get("uuid")
        if isinstance(u, str) and u:
            if ctx.user_uuid.get(u.strip().lower()) not in (None, rid):
                new_u = _regen_identity("uuid", u, rid, ctx.user_uuid)
                ctx.rewrites["user_uuids"].append(
                    {"user_id": rid, "old": u, "new": new_u})
                ctx.bump("user_uuids_regenerated")
                u = new_u
            rec["uuid"] = u
        else:
            rec["uuid"] = None
    if "token" in row:
        t = row.get("token")
        if isinstance(t, str) and t:
            if ctx.user_token.get(t) not in (None, rid):
                new_t = _regen_identity("token", t, rid, ctx.user_token)
                ctx.rewrites["user_tokens"].append(
                    {"user_id": rid, "old": t, "new": new_t})
                ctx.bump("user_tokens_regenerated")
                t = new_t
            rec["token"] = t
        else:
            rec["token"] = None
    if "group_id" in row:
        rec["group_id"] = _fk_null(row.get("group_id"),
                                   ctx.ids["server_groups"], ctx, rid,
                                   "group_id")
    if "plan_id" in row:
        rec["plan_id"] = _fk_null(row.get("plan_id"), ctx.ids["plans"],
                                  ctx, rid, "plan_id")
    for field in ("speed_limit", "device_limit", "online_count"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "last_online_at" in row:
        # MySQL TIMESTAMP column on the original; normalized to unix s.
        rec["last_online_at"] = as_unix(row.get("last_online_at"), ctx, rid,
                                        "last_online_at")
    if "remind_expire" in row:
        rec["remind_expire"] = as_bool(row.get("remind_expire"))
    if "remind_traffic" in row:
        rec["remind_traffic"] = as_bool(row.get("remind_traffic"))
    if "expired_at" in row:
        rec["expired_at"] = as_unix(row.get("expired_at"), ctx, rid,
                                    "expired_at")
    if "next_reset_at" in row:
        rec["next_reset_at"] = as_unix(row.get("next_reset_at"), ctx, rid,
                                       "next_reset_at")
    if "last_reset_at" in row:
        rec["last_reset_at"] = as_unix(row.get("last_reset_at"), ctx, rid,
                                       "last_reset_at")
    if "reset_count" in row:
        rec["reset_count"] = as_int(row.get("reset_count"), ctx, rid,
                                    "reset_count")
    if "remarks" in row:
        rec["remarks"] = row.get("remarks")
    _timestamps(rec, row, ctx, rid)
    return rec

# --- new kinds (v2) ---------------------------------------------------------

def transform_payment(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "payments")
    uu = row.get("uuid")
    if isinstance(uu, str) and uu:
        if ctx.payment_uuid.get(uu) != rid:
            raise Quarantine("duplicate_uuid")
    rec = {
        "id": rid,
        "payment": _req_nonempty_str(row, "payment"),
        "name": _req_str(row, "name"),
    }
    if "uuid" in row:
        rec["uuid"] = _clip(row, "payments", "uuid", ctx, rid) or None
    if "icon" in row:
        rec["icon"] = row.get("icon")
    if "config" in row:
        v = row.get("config")
        if v is None:
            rec["config"] = {}
        else:
            rec["config"] = json_free(v, ctx, rid, "config")
    if "notify_domain" in row:
        rec["notify_domain"] = row.get("notify_domain")
    if "handling_fee_fixed" in row:
        rec["handling_fee_fixed"] = _clamp_warn(
            ctx, rid, "handling_fee_fixed",
            as_int(row.get("handling_fee_fixed"), ctx, rid,
                   "handling_fee_fixed"), 0, 1 << 62)
    if "handling_fee_percent" in row and row.get("handling_fee_percent") is not None:
        dec = as_decimal(row.get("handling_fee_percent"))
        if dec is None:
            ctx.report.warn("bad_handling_fee_percent", rid)
        else:
            # Percent 0-100 (DECIMAL(5,2)) -> both forms; *_bps wins.
            rec["handling_fee_percent"] = float(dec)
            rec["handling_fee_percent_bps"] = _clamp_warn(
                ctx, rid, "handling_fee_percent_bps", to_bps(dec, 100),
                0, 10000)
    if "enable" in row:
        rec["enable"] = as_bool(row.get("enable"))
    if "sort" in row:
        rec["sort"] = as_int(row.get("sort"), ctx, rid, "sort")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_coupon(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "coupons")
    code = _req_nonempty_str(row, "code")
    if len(code) > 64:
        ctx.report.warn("truncated_code", rid)
        ctx.bump("strings_truncated")
        code = code[:64]
    code, rewritten = ctx.dedup_rewrite(code, rid, 64, ctx.coupon_code)
    if rewritten:
        ctx.rewrites["coupon_codes"].append(
            {"id": rid, "old": row.get("code"), "new": code})
        ctx.bump("coupon_codes_rewritten")
    ctype = as_int(row.get("type"), ctx, rid, "type")
    if ctype is None or ctype not in (1, 2):
        raise Quarantine("unknown_coupon_type")
    value = as_int(row.get("value"), ctx, rid, "value")
    if value is None:
        raise Quarantine("missing_value")
    rec = {
        "id": rid,
        "code": code,
        "name": _req_str(row, "name"),
        "type": ctype,
        "value": value,
    }
    if "show" in row:
        rec["show"] = as_bool(row.get("show"))
    for field in ("limit_use", "limit_use_with_user"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "limit_plan_ids" in row:
        rec["limit_plan_ids"] = json_array(row.get("limit_plan_ids"), ctx,
                                           rid, "limit_plan_ids")
    if "limit_period" in row:
        periods = json_array(row.get("limit_period"), ctx, rid, "limit_period")
        normalized = []
        for item in periods:
            norm = normalize_period(item, ctx, rid)
            if norm is None:
                # Unknown period element: dropped (the limit just loses
                # an unrecognized period); the row still imports.
                ctx.report.warn("unknown_limit_period", rid)
                continue
            normalized.append(norm)
        rec["limit_period"] = normalized
    # started_at / ended_at are NOT NULL in PG; missing/0 falls back to
    # NOW() in the importer, so a null is emitted as null.
    if "started_at" in row:
        rec["started_at"] = as_unix(row.get("started_at"), ctx, rid,
                                    "started_at")
    if "ended_at" in row:
        rec["ended_at"] = as_unix(row.get("ended_at"), ctx, rid, "ended_at")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_order(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "orders")
    user_id = as_int(row.get("user_id"), ctx, rid, "user_id")
    if user_id is None:
        raise Quarantine("missing_user_id")
    if user_id not in ctx.ids["users"]:
        ctx.orphans["orders_missing_user_quarantined"].append(rid)
        raise Quarantine("dangling_user_id")
    plan_id = as_int(row.get("plan_id"), ctx, rid, "plan_id")
    if plan_id is None:
        raise Quarantine("missing_plan_id")
    otype = as_int(row.get("type"), ctx, rid, "type")
    if otype is None or otype not in (1, 2, 3, 4):
        raise Quarantine("unknown_order_type")
    period = normalize_period(row.get("period"), ctx, rid)
    if period is None:
        # The importer fails loudly on an unknown period, so the row is
        # quarantined here instead of aborting the whole import.
        raise Quarantine("unknown_period")
    trade_no = _req_nonempty_str(row, "trade_no")
    if len(trade_no) > 36:
        ctx.report.warn("truncated_trade_no", rid)
        ctx.bump("strings_truncated")
        trade_no = trade_no[:36]
    trade_no, rewritten = ctx.dedup_rewrite(trade_no, rid, 36,
                                            ctx.order_trade_no)
    if rewritten:
        ctx.rewrites["trade_nos"].append(
            {"id": rid, "old": row.get("trade_no"), "new": trade_no})
        ctx.bump("trade_nos_rewritten")
    callback_no = row.get("callback_no")
    payment_id_raw = row.get("payment_id")
    if isinstance(callback_no, str) and callback_no != "":
        if len(callback_no) > 255:
            ctx.report.warn("truncated_callback_no", rid)
            ctx.bump("strings_truncated")
            callback_no = callback_no[:255]
    if (isinstance(callback_no, str) and callback_no != ""
            and isinstance(payment_id_raw, int)):
        # The dedup key is the (payment_id, callback_no) pair, not the
        # bare callback_no: the same callback_no under a different
        # payment is a different row in the importer.
        new_cb, rewritten = ctx.dedup_rewrite(
            callback_no, rid, 255, ctx.order_callback,
            key=(payment_id_raw, callback_no),
            key_of=lambda c: (payment_id_raw, c))
        if rewritten:
            ctx.rewrites["callback_nos"].append(
                {"id": rid, "old": row.get("callback_no"), "new": new_cb})
            ctx.bump("callback_nos_rewritten")
        callback_no = new_cb
    rec = {
        "id": rid,
        "user_id": user_id,
        "plan_id": plan_id,
        "type": otype,
        "period": period,
        "trade_no": trade_no,
    }
    if "invite_user_id" in row:
        rec["invite_user_id"] = _fk_preserve(row.get("invite_user_id"),
                                             ctx.ids["users"], ctx, rid,
                                             "invite_user_id")
    if "coupon_id" in row:
        rec["coupon_id"] = _fk_preserve(row.get("coupon_id"),
                                        ctx.ids["coupons"], ctx, rid,
                                        "coupon_id")
    if "payment_id" in row:
        rec["payment_id"] = _fk_preserve(row.get("payment_id"),
                                         ctx.ids["payments"], ctx, rid,
                                         "payment_id")
    if "callback_no" in row:
        rec["callback_no"] = callback_no
    for field in ("total_amount", "handling_amount", "discount_amount",
                  "surplus_amount", "balance_amount", "commission_balance",
                  "actual_commission_balance"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    # surplus_credit is the current name; refund_amount is the
    # pre-2026-05-30 column name (same cell). Emit whichever exists.
    if "surplus_credit" in row:
        rec["surplus_credit"] = as_int(row.get("surplus_credit"), ctx, rid,
                                       "surplus_credit")
    if "refund_amount" in row:
        rec["refund_amount"] = as_int(row.get("refund_amount"), ctx, rid,
                                      "refund_amount")
    if "surplus_order_ids" in row:
        rec["surplus_order_ids"] = json_array(row.get("surplus_order_ids"),
                                              ctx, rid, "surplus_order_ids")
    if "status" in row:
        v = as_int(row.get("status"), ctx, rid, "status")
        if v is not None and v not in (0, 1, 2, 3, 4):
            raise Quarantine("unknown_order_status")
        rec["status"] = v
    if "commission_status" in row:
        v = as_int(row.get("commission_status"), ctx, rid,
                   "commission_status")
        if v is not None and v not in (0, 1, 2, 3):
            raise Quarantine("unknown_commission_status")
        rec["commission_status"] = v
    if "paid_at" in row:
        rec["paid_at"] = as_unix(row.get("paid_at"), ctx, rid, "paid_at")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_commission_log(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "commission_logs")
    invite = _fk_required(row.get("invite_user_id"), ctx.ids["users"],
                          ctx, rid, "invite_user_id")
    user = _fk_required(row.get("user_id"), ctx.ids["users"],
                        ctx, rid, "user_id")
    trade_no = _req_nonempty_str(row, "trade_no")
    # Clip exactly like orders do (D-M34): an over-long trade_no must
    # land on the same 36-char value the order was clipped to, not be
    # clipped again (differently) by the importer.
    if len(trade_no) > 36:
        ctx.report.warn("truncated_trade_no", rid)
        ctx.bump("strings_truncated")
        trade_no = trade_no[:36]
    if trade_no in ctx.order_trade_no_dupes:
        # The referenced order trade_no was duplicated and later
        # orders were rewritten -dup-<id>; this log cannot be told
        # apart between them and stays pointing at the first order.
        # Flag it for the operator instead of silently misattributing.
        ctx.report.warn("commission_trade_no_ambiguous", rid)
    # Legacy duplicate payouts (same trade_no + inviter twice) are flagged
    # is_legacy_duplicate=TRUE by the importer (m7 ROW_NUMBER rule); the
    # exporter reports them here so the operator sees them before import.
    if ctx.commission_key.get((trade_no, invite)) != rid:
        ctx.report.warn("commission_legacy_duplicate", rid)
    rec = {
        "id": rid,
        "invite_user_id": invite,
        "user_id": user,
        "trade_no": trade_no,
    }
    for field in ("order_amount", "get_amount"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_gift_card_template(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "gift_card_templates")
    ttype = as_int(row.get("type"), ctx, rid, "type")
    if ttype is None or not 1 <= ttype <= 10:
        raise Quarantine("unknown_template_type")
    admin_id = as_int(row.get("admin_id"), ctx, rid, "admin_id")
    if admin_id is None:
        raise Quarantine("missing_admin_id")
    if admin_id not in ctx.ids["users"]:
        # PG has no FK here; kept verbatim and counted by the importer.
        ctx.report.warn("dangling_admin_id", rid)
    rec = {
        "id": rid,
        "name": _req_str(row, "name"),
        "type": ttype,
        "admin_id": admin_id,
    }
    if "description" in row:
        rec["description"] = row.get("description")
    _put_bool_default(rec, "status", row, "status")
    if "conditions" in row:
        rec["conditions"] = json_free(row.get("conditions"), ctx, rid,
                                      "conditions")
    if "rewards" in row:
        rec["rewards"] = json_object_default(row.get("rewards"), ctx, rid,
                                             "rewards", {})
    if "limits" in row:
        rec["limits"] = json_free(row.get("limits"), ctx, rid, "limits")
    if "special_config" in row:
        rec["special_config"] = json_free(row.get("special_config"), ctx,
                                          rid, "special_config")
    for field in ("icon", "background_image"):
        if field in row:
            rec[field] = row.get(field)
    if "theme_color" in row:
        rec["theme_color"] = _clip(row, "gift_card_templates", "theme_color",
                                   ctx, rid)
    if "sort" in row:
        rec["sort"] = as_int(row.get("sort"), ctx, rid, "sort")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_gift_card_code(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "gift_card_codes")
    template_id = _fk_required(row.get("template_id"),
                               ctx.ids["gift_card_templates"], ctx, rid,
                               "template_id")
    code = _req_nonempty_str(row, "code")
    if ctx.gift_code.get(code) != rid:
        raise Quarantine("duplicate_code")
    rec = {
        "id": rid,
        "template_id": template_id,
        "code": code,
    }
    if "batch_id" in row:
        rec["batch_id"] = row.get("batch_id")
    if "status" in row:
        v = as_int(row.get("status"), ctx, rid, "status")
        if v is not None and v not in (0, 1, 2, 3):
            raise Quarantine("unknown_code_status")
        rec["status"] = v
    if "user_id" in row:
        rec["user_id"] = _fk_preserve(row.get("user_id"), ctx.ids["users"],
                                      ctx, rid, "user_id")
    if "used_at" in row:
        rec["used_at"] = as_unix(row.get("used_at"), ctx, rid, "used_at")
    if "expires_at" in row:
        rec["expires_at"] = as_unix(row.get("expires_at"), ctx, rid,
                                    "expires_at")
    if "actual_rewards" in row:
        rec["actual_rewards"] = json_free(row.get("actual_rewards"), ctx,
                                          rid, "actual_rewards")
    for field in ("usage_count", "max_usage"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "metadata" in row:
        rec["metadata"] = json_free(row.get("metadata"), ctx, rid, "metadata")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_gift_card_usage(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "gift_card_usages")
    code_id = _fk_required(row.get("code_id"), ctx.ids["gift_card_codes"],
                           ctx, rid, "code_id")
    template_id = _fk_required(row.get("template_id"),
                               ctx.ids["gift_card_templates"], ctx, rid,
                               "template_id")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    rec = {
        "id": rid,
        "code_id": code_id,
        "template_id": template_id,
        "user_id": user_id,
    }
    if "invite_user_id" in row:
        rec["invite_user_id"] = _fk_preserve(row.get("invite_user_id"),
                                             ctx.ids["users"], ctx, rid,
                                             "invite_user_id")
    if "rewards_given" in row:
        rec["rewards_given"] = json_object_default(row.get("rewards_given"),
                                                   ctx, rid, "rewards_given",
                                                   {})
    if "invite_rewards" in row:
        rec["invite_rewards"] = json_free(row.get("invite_rewards"), ctx,
                                          rid, "invite_rewards")
    if "user_level_at_use" in row:
        rec["user_level_at_use"] = as_int(row.get("user_level_at_use"), ctx,
                                          rid, "user_level_at_use")
    if "plan_id_at_use" in row:
        # Historical snapshot; no FK -- kept verbatim even if the plan
        # is gone.
        rec["plan_id_at_use"] = as_int(row.get("plan_id_at_use"), ctx, rid,
                                       "plan_id_at_use")
    if "multiplier_applied" in row and row.get("multiplier_applied") is not None:
        dec = as_decimal(row.get("multiplier_applied"))
        if dec is None:
            ctx.report.warn("bad_multiplier_applied", rid)
        else:
            rec["multiplier_applied"] = float(dec)
            rec["multiplier_bps"] = to_bps(dec, 10000)
    for field in ("ip_address", "user_agent", "notes"):
        if field in row:
            rec[field] = row.get(field)
    if "created_at" in row:
        rec["created_at"] = as_unix(row.get("created_at"), ctx, rid,
                                    "created_at")
    return rec


def transform_invite_code(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "invite_codes")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    code = _req_nonempty_str(row, "code")
    if ctx.invite_code.get(code) != rid:
        raise Quarantine("duplicate_code")
    rec = {
        "id": rid,
        "user_id": user_id,
        "code": code,
    }
    if "status" in row and row.get("status") is not None:
        rec["status"] = as_bool(row.get("status"))
    if "pv" in row:
        rec["pv"] = as_int(row.get("pv"), ctx, rid, "pv")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_ticket(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "tickets")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    rec = {
        "id": rid,
        "user_id": user_id,
        "subject": _req_str(row, "subject"),
    }
    if "level" in row:
        rec["level"] = as_int(row.get("level"), ctx, rid, "level")
    if "status" in row:
        v = as_int(row.get("status"), ctx, rid, "status")
        if v is not None and v not in (0, 1):
            raise Quarantine("unknown_ticket_status")
        rec["status"] = v
    if "reply_status" in row:
        v = as_int(row.get("reply_status"), ctx, rid, "reply_status")
        if v is not None and v not in (0, 1):
            raise Quarantine("unknown_reply_status")
        rec["reply_status"] = v
    if "last_reply_user_id" in row:
        # No FK in PG; the importer nulls a dangling value and counts it.
        rec["last_reply_user_id"] = _fk_preserve(
            row.get("last_reply_user_id"), ctx.ids["users"], ctx, rid,
            "last_reply_user_id")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_ticket_message(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "ticket_messages")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    ticket_id = _fk_required(row.get("ticket_id"), ctx.ids["tickets"],
                             ctx, rid, "ticket_id")
    rec = {
        "id": rid,
        "user_id": user_id,
        "ticket_id": ticket_id,
        # is_admin is DERIVED by the importer (message.user_id !=
        # ticket.user_id, TicketService.php:25); the exporter does not
        # emit it.
        "message": _req_str(row, "message"),
    }
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_notice(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "notices")
    rec = {
        "id": rid,
        "title": _req_str(row, "title"),
        "content": _req_str(row, "content"),
    }
    if "sort" in row:
        rec["sort"] = as_int(row.get("sort"), ctx, rid, "sort")
    if "show" in row:
        rec["show"] = as_bool(row.get("show"))
    if "img_url" in row:
        rec["img_url"] = _clip(row, "notices", "img_url", ctx, rid)
    if "tags" in row:
        rec["tags"] = json_array(row.get("tags"), ctx, rid, "tags")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_knowledge(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "knowledge")
    rec = {
        "id": rid,
        "language": _clip(row, "knowledge", "language", ctx, rid),
        "category": _req_str(row, "category"),
        "title": _req_str(row, "title"),
        "body": _req_str(row, "body"),
    }
    if rec["language"] is None:
        raise Quarantine("missing_language")
    if "sort" in row:
        rec["sort"] = as_int(row.get("sort"), ctx, rid, "sort")
    if "show" in row:
        rec["show"] = as_bool(row.get("show"))
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_mail_template(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "mail_templates")
    name = _req_nonempty_str(row, "name")[:64]
    if ctx.template_name.get(("mail_templates", name)) != rid:
        raise Quarantine("duplicate_name")
    rec = {
        "id": rid,
        "name": name,
        "subject": _req_str(row, "subject"),
        "content": _req_str(row, "content"),
    }
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_subscribe_template(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "subscribe_templates")
    name = _req_nonempty_str(row, "name")[:64]
    if ctx.template_name.get(("subscribe_templates", name)) != rid:
        raise Quarantine("duplicate_name")
    rec = {"id": rid, "name": name}
    if "content" in row:
        rec["content"] = row.get("content")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_mail_log(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "mail_logs")
    rec = {
        "id": rid,
        "email": _clip(row, "mail_logs", "email", ctx, rid),
        "subject": _req_str(row, "subject"),
        "template_name": _req_str(row, "template_name"),
    }
    if rec["email"] is None:
        raise Quarantine("missing_email")
    if "error" in row:
        rec["error"] = row.get("error")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_stat(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "stats")
    record_at = as_unix(row.get("record_at"), ctx, rid, "record_at")
    if record_at is None:
        raise Quarantine("missing_record_at")
    rtype = row.get("record_type")
    if isinstance(rtype, str):
        rtype = rtype.strip()
    if rtype not in ("d", "m"):
        # The importer fails loudly on any other record_type.
        raise Quarantine("unknown_record_type")
    rec = {"id": rid, "record_at": record_at, "record_type": rtype}
    for field in ("order_count", "commission_count", "paid_count",
                  "register_count", "invite_count"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    for field in ("order_total", "commission_total", "paid_total"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "transfer_used_total" in row:
        v = row.get("transfer_used_total")
        if v is None:
            iv = 0
        elif isinstance(v, int):
            iv = v
        elif isinstance(v, Decimal):
            iv = int(v)
        elif isinstance(v, str):
            s = v.strip()
            try:
                iv = int(s)
            except ValueError:
                try:
                    iv = int(Decimal(s))
                except InvalidOperation:
                    # VARCHAR(32) holding a non-numeric string; the
                    # importer imports it as 0 and counts it. Same here.
                    ctx.report.warn("stat_transfer_total_unparseable", rid)
                    iv = 0
        else:
            iv = 0
        rec["transfer_used_total"] = iv
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_stat_user(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "stat_users")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    rec = {"id": rid, "user_id": user_id}
    if "server_rate" in row and row.get("server_rate") is not None:
        dec = as_decimal(row.get("server_rate"))
        if dec is None:
            ctx.report.warn("bad_server_rate", rid)
        else:
            rec["server_rate"] = float(dec)
            rec["server_rate_bps"] = to_bps(dec, 10000)
    for field in ("u", "d"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "record_type" in row:
        rt = row.get("record_type")
        if isinstance(rt, str):
            # P-L1: normalise case BEFORE aggregation — the importer
            # lowercases on import, so an un-folded 'D' row and a 'd'
            # row with the same key would collide on
            # uq_v2_stat_user_rate_record and abort the whole import.
            rt = rt.strip().lower()
        if rt not in ("d", "m", None):
            # Quarantine instead of exporting verbatim: the importer
            # rejects anything outside d/m and the abort is transactional.
            raise Quarantine("unknown_record_type")
        rec["record_type"] = rt
    if "record_at" in row:
        rec["record_at"] = as_unix(row.get("record_at"), ctx, rid,
                                   "record_at")
    if rec.get("record_at") is None:
        raise Quarantine("missing_record_at")
    # Aggregation (user decision 2026-12-10, option (a)) happens in
    # pass 2: retained rows are folded into one row per unique-key
    # group by Ctx.stat_users_aggregate, so the bundle satisfies the
    # v2_stat_user unique constraint by construction. This transform
    # only validates and normalizes the single row.
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_stat_server(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "stat_servers")
    server_id = _fk_required(row.get("server_id"), ctx.ids["servers"],
                             ctx, rid, "server_id")
    rec = {
        "id": rid,
        "server_id": server_id,
        "server_type": _req_str(row, "server_type"),
    }
    for field in ("u", "d"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "record_type" in row:
        rt = row.get("record_type")
        if isinstance(rt, str):
            # V-L2: normalise case BEFORE the membership check, like
            # stat_users — the importer lowercases on import.
            rt = rt.strip().lower()
        if rt not in ("d", "m", None):
            # Quarantine instead of exporting verbatim: the importer
            # rejects anything outside d/m and the abort is transactional,
            # so a warned-through row would abort the whole import.
            raise Quarantine("unknown_record_type")
        rec["record_type"] = rt
    if "record_at" in row:
        rec["record_at"] = as_unix(row.get("record_at"), ctx, rid,
                                   "record_at")
    if rec.get("record_at") is None:
        raise Quarantine("missing_record_at")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_traffic_reset_log(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "traffic_reset_logs")
    user_id = _fk_required(row.get("user_id"), ctx.ids["users"],
                           ctx, rid, "user_id")
    reset_time = as_unix(row.get("reset_time"), ctx, rid, "reset_time")
    if reset_time is None:
        raise Quarantine("missing_reset_time")
    rec = {
        "id": rid,
        "user_id": user_id,
        # MySQL TIMESTAMP column; the exporter normalizes to unix s.
        "reset_type": _req_str(row, "reset_type"),
        "reset_time": reset_time,
        "trigger_source": _req_str(row, "trigger_source"),
    }
    for field in ("old_upload", "old_download", "old_total", "new_upload",
                  "new_download", "new_total"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    if "metadata" in row:
        rec["metadata"] = json_free(row.get("metadata"), ctx, rid, "metadata")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_machine_load(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "machine_load_history")
    machine_id = _fk_required(row.get("machine_id"),
                              ctx.ids["server_machines"], ctx, rid,
                              "machine_id")
    rec = {"id": rid, "machine_id": machine_id}
    if "cpu" in row and row.get("cpu") is not None:
        dec = as_decimal(row.get("cpu"))
        if dec is None:
            ctx.report.warn("bad_cpu", rid)
        else:
            # The node agent reports gopsutil cpu.Percent: 0-100 percent
            # (multi-core totals can exceed 100). cpu_bps = percent x100,
            # clamped to the PG 0..=10000 range; cpu_bps wins on import.
            pct = float(dec)
            rec["cpu"] = pct
            bps = int((dec * 100).quantize(Decimal("1"),
                                           rounding=ROUND_HALF_UP))
            if bps < 0:
                ctx.report.warn("cpu_bps_clamped", rid)
                bps = 0
            elif bps > 10000:
                ctx.report.warn("cpu_bps_clamped", rid)
                bps = 10000
            rec["cpu_bps"] = bps
    for field in ("mem_total", "mem_used", "disk_total", "disk_used"):
        if field in row:
            rec[field] = as_int(row.get(field), ctx, rid, field)
    for field in ("net_in_speed", "net_out_speed"):
        if field in row and row.get(field) is not None:
            dec = as_decimal(row.get(field))
            if dec is None:
                ctx.report.warn(f"bad_{field}", rid)
            else:
                rec[field] = float(dec)
    if "recorded_at" in row:
        rec["recorded_at"] = as_unix(row.get("recorded_at"), ctx, rid,
                                     "recorded_at")
    if rec.get("recorded_at") is None:
        raise Quarantine("missing_recorded_at")
    _timestamps(rec, row, ctx, rid)
    return rec


# Round-4 T3 (D4-M1/L10): audit payload scrub, mirroring the panel's
# sanitize_audit_payload / sanitize_audit_uri (crates/core admin).
# Old audit rows carry pre-scrub request bodies (key_content,
# passwords, tokens) and uris with the real secure_path; exporting
# them verbatim put the secrets into the bundle and the importer
# wrote them back into the cleaned table. Both sides now scrub.
_AUDIT_SENSITIVE_EXACT = {
    "key", "code", "secure_path", "frontend_admin_path",
    "key_content", "cert_content", "dns_env", "psk", "auth",
    # Round-5 U1: VLESS encryption server private key (exact only;
    # paired client `encryption` public key stays).
    "decryption", "passwd", "pwd", "dsn", "passphrase", "salt",
    "database_url", "signing_key",
}
_AUDIT_SENSITIVE_SUFFIX = ("_key", "_code", "_psk", "_auth")
_AUDIT_SENSITIVE_SUBSTR = (
    "password", "token", "secret", "api_key", "authorization",
    "cookie", "private", "credential", "otp", "totp", "recovery",
    "signature",
)


def _audit_key_sensitive(key: str) -> bool:
    lower = key.lower()
    return (
        lower in _AUDIT_SENSITIVE_EXACT
        or lower.startswith("auth_")
        or lower.endswith(_AUDIT_SENSITIVE_SUFFIX)
        or any(s in lower for s in _AUDIT_SENSITIVE_SUBSTR)
    )


def sanitize_audit_payload(value):
    if isinstance(value, dict):
        return {
            k: sanitize_audit_payload(v)
            for k, v in value.items()
            if not _audit_key_sensitive(str(k))
            and not (isinstance(v, str) and ("PRIVATE KEY-----" in v or "PRIVATE KEY BLOCK" in v))
        }
    if isinstance(value, list):
        return [
            sanitize_audit_payload(item)
            for item in value
            if not (isinstance(item, str) and ("PRIVATE KEY-----" in item or "PRIVATE KEY BLOCK" in item))
        ]
    if isinstance(value, str) and ("PRIVATE KEY-----" in value or "PRIVATE KEY BLOCK" in value):
        return None
    return value


def sanitize_audit_uri(uri: str) -> str:
    path = uri.split("?")[0].split("#")[0].strip()
    segments = path.split("/")
    for i, seg in enumerate(segments):
        if seg == "api" and i + 2 < len(segments) \
                and segments[i + 1] in ("v1", "v2") \
                and segments[i + 2] not in ("", "{secure_path}"):
            segments[i + 2] = "{secure_path}"
            break
    out = []
    for seg in segments:
        if len(seg) >= 24 and all(
                c.isalnum() or c in "-_." for c in seg) \
                and any(c.isdigit() for c in seg) \
                and any(c.isalpha() for c in seg):
            out.append("***")
        else:
            out.append(seg)
    return "/".join(out)


def transform_admin_audit_log(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "admin_audit_logs")
    admin_id = as_int(row.get("admin_id"), ctx, rid, "admin_id")
    if admin_id is None:
        raise Quarantine("missing_admin_id")
    if admin_id not in ctx.ids["users"]:
        # No FK in PG; kept verbatim even if the admin user is gone.
        ctx.report.warn("dangling_admin_id", rid)
    rec = {
        "id": rid,
        "admin_id": admin_id,
        "action": _req_str(row, "action"),
        "method": _req_str(row, "method"),
        "uri": _req_str(row, "uri"),
    }
    # Round-4 T3: scrub uri + request_data at export time too, so
    # the bundle itself never carries the secrets (importer scrubs
    # again for bundles exported by older versions).
    sanitized_uri = sanitize_audit_uri(rec["uri"])
    if sanitized_uri != rec["uri"]:
        ctx.report.warn("audit_uri_sanitized", rid)
        ctx.bump("audit_logs_sanitized")
        rec["uri"] = sanitized_uri
    if "uri" in rec and len(rec["uri"]) > 512:
        ctx.report.warn("truncated_uri", rid)
        ctx.bump("strings_truncated")
        rec["uri"] = rec["uri"][:512]
    if "request_data" in row:
        raw = json_free(row.get("request_data"), ctx, rid,
                        "request_data")
        scrubbed = sanitize_audit_payload(raw)
        if scrubbed != raw:
            ctx.report.warn("audit_request_data_sanitized", rid)
            ctx.bump("audit_logs_sanitized")
        rec["request_data"] = scrubbed
    if "ip" in row:
        rec["ip"] = row.get("ip")
    _timestamps(rec, row, ctx, rid)
    return rec


def transform_subscribe_log(row: dict, ctx: Ctx) -> dict:
    # User decision 2026-12-10 ("不要了"): subscribe fetch history is
    # NOT migrated. The importer has no subscribe_logs kind, so
    # exporting even one row aborts the import with "unknown kind"
    # (first seen on the 2026-12-11 fresh-dump production import).
    # If subscribe history is ever wanted, the importer must gain the
    # kind first (target table v2_subscribe_log already exists).
    ctx.drop_other("subscribe_logs", _row_id(row),
                   SUBSCRIBE_DROP_REASON)
    raise _DropRow


def transform_subscribe_abuse(row: dict, ctx: Ctx) -> dict:
    # User decision 2026-12-10 ("不要了"): subscribe abuse history is
    # NOT migrated. The importer has no subscribe_abuse kind, so
    # exporting even one row aborts the import with "unknown kind"
    # (first seen on the 2026-12-11 fresh-dump production import).
    # If subscribe history is ever wanted, the importer must gain the
    # kind first (target table v2_subscribe_abuse already exists).
    ctx.drop_other("subscribe_abuse", _row_id(row),
                   SUBSCRIBE_DROP_REASON)
    raise _DropRow


def transform_access_token(row: dict, ctx: Ctx) -> dict:
    rid = _req_id(row, ctx, "access_tokens")
    ttype = row.get("tokenable_type")
    if ttype is None:
        # Round-4 T6 (D4-M6): unknown type is not a user session.
        # Exporting it without the field let the importer default
        # it to User + ["*"]; drop it here, counted and listed.
        ctx.drop_other("access_tokens", rid, "missing_tokenable_type")
        raise _DropRow
    if ttype is not None:
        # mysqldump strips the backslashes from `App\Models\User` (the
        # dump prints `AppModelsUser`); both spellings are the same user
        # sessions. Anything else is not user data and is dropped
        # (counted + listed, not quarantined).
        norm = ttype.replace("\\", "") if isinstance(ttype, str) else None
        if norm != "AppModelsUser":
            ctx.drop_other("access_tokens", rid, "non_user_tokenable_type",
                           tokenable_type=ttype)
            raise _DropRow
    tokenable_id = _fk_required(row.get("tokenable_id"), ctx.ids["users"],
                                ctx, rid, "tokenable_id")
    token = _req_nonempty_str(row, "token")
    if ctx.pat_token.get(token) != rid:
        raise Quarantine("duplicate_token")
    rec = {
        "id": rid,
        "tokenable_id": tokenable_id,
        "name": _req_str(row, "name"),
        "token": token,
    }
    # Canonical spelling; the source may carry the backslash-less
    # form (see above). Always written explicitly now.
    rec["tokenable_type"] = "App\\Models\\User"
    if "abilities" not in row:
        # No abilities column in the source: Sanctum semantics are
        # full access, but say so explicitly and count it instead
        # of omitting the field for the importer to default.
        ctx.report.warn("abilities_column_missing_defaulted", rid)
        ctx.bump("sessions_abilities_defaulted")
        rec["abilities"] = ["*"]
    if "abilities" in row:
        parsed = parse_json_cell(row.get("abilities"))
        if isinstance(parsed, list) and all(
                isinstance(a, str) for a in parsed):
            rec["abilities"] = parsed
        elif row.get("abilities") is None:
            # SQL NULL: Sanctum's default full-access session token.
            rec["abilities"] = ["*"]
        else:
            # Damaged abilities must never UPGRADE to full access
            # (D-M35): export empty abilities (the runtime requires
            # ["*"], so the token is inert) and warn.
            ctx.report.warn("bad_abilities", rid)
            rec["abilities"] = []
    if "last_used_at" in row:
        rec["last_used_at"] = as_unix(row.get("last_used_at"), ctx, rid,
                                      "last_used_at")
    if "expires_at" in row:
        rec["expires_at"] = as_unix(row.get("expires_at"), ctx, rid,
                                    "expires_at")
    _timestamps(rec, row, ctx, rid)
    return rec


class _DropRowSignal(Exception):
    """Internal: the row is dropped by policy (not quarantined)."""


_DropRow = _DropRowSignal()


TRANSFORMS = {
    "server_groups": transform_server_group,
    "server_routes": transform_server_route,
    "server_machines": transform_server_machine,
    "plans": transform_plan,
    "servers": transform_server,
    "users": transform_user,
    "payments": transform_payment,
    "coupons": transform_coupon,
    "orders": transform_order,
    "commission_logs": transform_commission_log,
    "gift_card_templates": transform_gift_card_template,
    "gift_card_codes": transform_gift_card_code,
    "gift_card_usages": transform_gift_card_usage,
    "invite_codes": transform_invite_code,
    "tickets": transform_ticket,
    "ticket_messages": transform_ticket_message,
    "notices": transform_notice,
    "knowledge": transform_knowledge,
    "mail_templates": transform_mail_template,
    "subscribe_templates": transform_subscribe_template,
    "mail_logs": transform_mail_log,
    "stats": transform_stat,
    "stat_users": transform_stat_user,
    "stat_servers": transform_stat_server,
    "traffic_reset_logs": transform_traffic_reset_log,
    "machine_load_history": transform_machine_load,
    "admin_audit_logs": transform_admin_audit_log,
    "subscribe_logs": transform_subscribe_log,
    "subscribe_abuse": transform_subscribe_abuse,
    "access_tokens": transform_access_token,
}

# Money / traffic / counter fields that must never be negative in the
# bundle (D-M36): PG CHECK constraints reject them, and one such row
# would abort the whole import transaction instead of quarantining.
NONNEG_FIELDS = {
    "plans": ("transfer_enable", "month_price", "quarter_price",
              "half_year_price", "year_price", "two_year_price",
              "three_year_price", "onetime_price", "reset_price",
              "capacity_limit"),
    "servers": ("transfer_enable", "u", "d"),
    "users": ("balance", "commission_balance", "u", "d",
              "transfer_enable", "discount", "commission_rate",
              "online_count", "reset_count"),
    "payments": ("handling_fee_fixed", "handling_fee_percent_bps"),
    "coupons": ("value", "limit_use", "limit_use_with_user"),
    "orders": ("total_amount", "handling_amount", "discount_amount",
               "surplus_amount", "surplus_credit", "refund_amount",
               "balance_amount", "commission_balance",
               "actual_commission_balance"),
    "commission_logs": ("order_amount", "get_amount"),
    "gift_card_codes": ("usage_count", "max_usage"),
    "invite_codes": ("pv",),
    "stats": ("order_count", "order_total", "commission_count",
              "commission_total", "paid_count", "paid_total",
              "register_count", "invite_count", "transfer_used_total"),
    "stat_users": ("u", "d"),
    "stat_servers": ("u", "d"),
    "traffic_reset_logs": ("old_upload", "old_download", "old_total",
                           "new_upload", "new_download", "new_total"),
    "machine_load_history": ("mem_total", "mem_used", "disk_total",
                             "disk_used"),
}


_NULLABLE_REQUIRED_ROUND25 = {
    "server_groups": ("created_at", "updated_at"),
    "plans": ("speed_limit", "device_limit", "content",
              "month_price", "quarter_price",
              "half_year_price", "year_price",
              "two_year_price", "three_year_price",
              "onetime_price", "reset_price"),
    "servers": ("parent_id", "rate", "rate_bps", "sort",
                "created_at"),
    "users": ("password_algo", "password_salt", "uuid",
              "token", "group_id", "plan_id", "expired_at",
              "created_at"),
}


def transform_record(kind: str, row: dict, ctx: Ctx) -> dict:
    """Transform one row + the cross-cutting value gates (negative
    money/traffic, plan price map). Used by pass 2 AND the quarantine
    cascade pre-pass so both agree on which rows quarantine."""
    rec = TRANSFORMS[kind](row, ctx)
    # Round-25 (`round25_verify_importer_parity`): importer
    # Option<T> fields without #[serde(default)] are
    # required KEYS; a sparse source table (column absent)
    # used to emit rows missing them and the import
    # aborted. Fill null so exporter output is always
    # importer-shaped (verify enforces the same table).
    for _f in _NULLABLE_REQUIRED_ROUND25.get(kind, ()):
        rec.setdefault(_f, None)
    _nonneg(rec, *NONNEG_FIELDS.get(kind, ()))
    # Round-6 V3 (D6-M2): percent fields clamp to 100 (importer
    # does the same); handling fee bps cap at 10000 (100%).
    if kind == "users":
        for f in ("discount", "commission_rate"):
            if isinstance(rec.get(f), int) and rec[f] > 100:
                rec[f] = 100
    if kind == "payments" and isinstance(rec.get("handling_fee_percent_bps"), int) \
            and rec["handling_fee_percent_bps"] > 10000:
        rec["handling_fee_percent_bps"] = 10000
    prices = rec.get("prices")
    if isinstance(prices, dict):
        for period, cents in prices.items():
            if isinstance(cents, int) and cents < 0:
                raise Quarantine(f"negative_price_{period}")
    return rec

# Retention is applied on these timestamp fields (None = no retention).
# The value is the key into `Ctx.cutoffs` — exact epochs computed once
# per export (at export start, except `stat_users`, finalized after
# pass 1 anchored at the dump's latest `record_at`; canonical rule:
# original ResetLog/heartbeat — see the module header). The aggregate
# `v2_stat` kind is deliberately ABSENT:
# the original never deletes it and the importer imports it in full.
RETENTION_FIELD = {
    "mail_logs": ("created_at", "mail_logs"),
    "stat_users": ("record_at", "stat_users"),
    "stat_servers": ("record_at", "stat_servers"),
    "machine_load_history": ("recorded_at", "machine_load_history"),
    "admin_audit_logs": ("created_at", "admin_audit_logs"),
}

# ---------------------------------------------------------------------------
# Bundle writing
# ---------------------------------------------------------------------------

def _jsonable(value):
    """Make a parsed dump row JSON-serializable (for quarantine rows)."""
    if isinstance(value, Decimal):
        return int(value) if value == value.to_integral_value() else float(value)
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="replace")
    return value


def _dump_line(obj) -> bytes:
    # default=_jsonable: raw dump rows can carry Decimal values; the
    # canonical form must be identical when the same row is re-read from
    # an old bundle (where Decimals already became int/float on disk),
    # so fingerprints match across runs.
    return (json.dumps(obj, ensure_ascii=False, separators=(",", ":"),
                       sort_keys=True, default=_jsonable) + "\n").encode("utf-8")


class ChunkedJsonlWriter:
    """One kind's JSONL output: rolls to a new file every ``chunk_rows``."""

    def __init__(self, out_dir: Path, kind: str, chunk_rows: int,
                 start_seq: int = 1) -> None:
        self.out_dir = out_dir
        self.kind = kind
        self.chunk_rows = chunk_rows
        self.seq = start_seq
        self.rows_in_chunk = 0
        self.fh = None
        self.hasher = None
        self.current: dict | None = None
        self.files: list[dict] = []
        self.total_rows = 0
        self.min_id: int | None = None
        self.max_id: int | None = None

    def _roll(self) -> None:
        self._close_chunk()
        name = f"{self.kind}.{self.seq:06d}.jsonl"
        self.seq += 1
        self.current = {"path": name, "kind": self.kind, "rows": 0,
                        "sha256": "", "min_id": None, "max_id": None}
        # L42: 0600 from creation, not chmod-after-close. O_EXCL +
        # O_NOFOLLOW (D-M39/B-L9): never truncate through a pre-planted
        # symlink or overwrite an existing chunk.
        _fd = os.open(self.out_dir / name,
                      os.O_WRONLY | os.O_CREAT | os.O_EXCL
                      | getattr(os, "O_NOFOLLOW", 0), 0o600)
        self.fh = os.fdopen(_fd, "wb")
        self.hasher = hashlib.sha256()
        self.rows_in_chunk = 0

    def _close_chunk(self) -> None:
        if self.fh is None:
            return
        self.fh.close()
        assert self.current is not None and self.hasher is not None
        self.current["sha256"] = self.hasher.hexdigest()
        self.files.append(self.current)
        os.chmod(self.out_dir / self.current["path"], 0o600)
        self.fh = None
        self.hasher = None
        self.current = None

    def write(self, record: dict, rid) -> None:
        if self.fh is None or self.rows_in_chunk >= self.chunk_rows:
            self._roll()
        assert self.fh is not None and self.hasher is not None
        assert self.current is not None
        data = _dump_line(record)
        self.fh.write(data)
        self.hasher.update(data)
        self.rows_in_chunk += 1
        self.current["rows"] += 1
        self.total_rows += 1
        if isinstance(rid, int):
            if self.current["min_id"] is None or rid < self.current["min_id"]:
                self.current["min_id"] = rid
            if self.current["max_id"] is None or rid > self.current["max_id"]:
                self.current["max_id"] = rid
            if self.min_id is None or rid < self.min_id:
                self.min_id = rid
            if self.max_id is None or rid > self.max_id:
                self.max_id = rid

    def close(self) -> None:
        self._close_chunk()


class BundleWriter:
    def __init__(self, out_dir: Path, chunk_rows: int,
                 resume_files: dict[str, list[dict]] | None = None) -> None:
        self.out_dir = out_dir
        self.chunk_rows = chunk_rows
        self.bundle_json: dict[str, object] = {}
        self.writers: dict[str, ChunkedJsonlWriter] = {}
        self.quarantine_reasons: dict[str, int] = {}
        self.quarantine_count = 0
        start_seqs: dict[str, int] = {}
        if resume_files:
            # BJ-L3: subscribe kinds are never resumed/carried.
            resume_files = {k: v for k, v in resume_files.items()
                            if k not in SUBSCRIBE_DROP_KINDS}
            for kind, files in resume_files.items():
                seqs = []
                for f in files:
                    m = re.search(r"\.(\d+)\.jsonl$", f["path"])
                    if m:
                        seqs.append(int(m.group(1)))
                start_seqs[kind] = (max(seqs) + 1) if seqs else 1
        self._start_seqs = start_seqs
        self._resume_files = resume_files or {}

    def _writer(self, kind: str) -> ChunkedJsonlWriter:
        w = self.writers.get(kind)
        if w is None:
            w = ChunkedJsonlWriter(self.out_dir, kind, self.chunk_rows,
                                   start_seq=self._start_seqs.get(kind, 1))
            self.writers[kind] = w
        return w

    def write_record(self, kind: str, record: dict, rid) -> None:
        if kind in BUNDLE_JSON_KINDS:
            lst = self.bundle_json.setdefault(kind, [])
            assert isinstance(lst, list)
            lst.append(record)
        else:
            self._writer(kind).write(record, rid)

    def write_quarantine(self, kind: str, row: dict, rid, reason: str) -> None:
        self.quarantine_reasons[reason] = \
            self.quarantine_reasons.get(reason, 0) + 1
        self.quarantine_count += 1
        clean = {k: _jsonable(v) for k, v in row.items()}
        self._writer("quarantine").write(
            {"kind": kind, "source_id": rid, "reason": reason, "row": clean},
            rid)

    def set_bundle_json(self, key: str, value: object) -> None:
        self.bundle_json[key] = value

    def close(self) -> None:
        for w in self.writers.values():
            w.close()

    def all_files(self) -> list[dict]:
        """New files written by this run (manifest entries)."""
        out = []
        for kind, w in self.writers.items():
            out.extend(w.files)
        return out


# ---------------------------------------------------------------------------
# Pass 2: transform + write
# ---------------------------------------------------------------------------

# Kinds other rows reference by id (the ctx.ids sets). A quarantined
# parent must leave the id set BEFORE any child is transformed, or the
# child passes its FK check and aborts the whole import (D-H4).
PARENT_KINDS = (
    "server_groups", "server_routes", "server_machines", "plans",
    "servers", "users", "payments", "coupons", "tickets",
    "gift_card_templates", "gift_card_codes",
)


def quarantine_cascade_pass(opts: Opts, ctx: Ctx,
                            resume_max_id: dict[str, int]) -> None:
    """Precompute which parent rows quarantine, to a fixpoint.

    Pass 2 runs in dump order (children often precede parents), so
    removing a quarantined parent from ``ctx.ids`` during pass 2 is
    too late for already-written children. This dry-run pass
    transforms parent rows only, repeatedly: quarantining a plan can
    orphan a user plan_id (nulled), quarantining a user quarantines
    their tickets, which quarantines ticket messages, and so on.
    Transform side effects (dedup rewrites, warnings, counters) are
    snapshot/restored around every round; only the pruned id sets
    survive into pass 2, where the real transform re-runs and the
    quarantine rows are written with their reasons.
    """
    quarantined: dict[str, set] = {k: set() for k in PARENT_KINDS}
    snapshot = copy.deepcopy({
        k: v for k, v in ctx.__dict__.items()
        if k not in ("opts", "report", "tz", "ids")})
    report_snapshot = copy.deepcopy(ctx.report.__dict__)
    for _round in range(16):
        # Restore side-effect state; keep the pruned id sets.
        pruned_ids = ctx.ids
        ctx.__dict__.update(copy.deepcopy(snapshot))
        ctx.ids = pruned_ids
        ctx.report.__dict__.clear()
        ctx.report.__dict__.update(copy.deepcopy(report_snapshot))
        changed = False
        parser = DumpParser(opts.dump, ctx.report)
        for event in parser.iter_events(WANTED_TABLES):
            if event[0] == "create":
                continue
            _, table, row = event
            kind = TABLE_TO_KIND.get(table)
            if kind not in quarantined:
                continue
            rid = _row_id(row)
            if rid is None or rid in quarantined[kind]:
                continue
            if rid <= resume_max_id.get(kind, 0):
                continue  # already exported in the resumed bundle
            ctx.current_table = table
            try:
                transform_record(kind, row, ctx)
            except (Quarantine, _DropRowSignal):
                quarantined[kind].add(rid)
                ctx.ids.get(kind, set()).discard(rid)
                changed = True
        if not changed:
            break
    # Final restore: pass 2 starts from the post-pass-1 state, with
    # only ctx.ids pruned by the cascade.
    pruned_ids = ctx.ids
    ctx.__dict__.update(copy.deepcopy(snapshot))
    ctx.ids = pruned_ids
    ctx.report.__dict__.clear()
    ctx.report.__dict__.update(copy.deepcopy(report_snapshot))
    ctx.quarantined_parent_ids = quarantined
    total = sum(len(v) for v in quarantined.values())
    if total:
        ctx.bump("quarantined_parents_cascaded", total)


def pass2_export(opts: Opts, ctx: Ctx, writer: BundleWriter,
                 resume_max_id: dict[str, int]) -> None:
    settings: dict = {}
    settings_meta: dict = {}
    parser = DumpParser(opts.dump, ctx.report)
    for event in parser.iter_events(WANTED_TABLES):
        if event[0] == "create":
            continue
        _, table, row = event
        ctx.current_table = table
        kind = TABLE_TO_KIND.get(table)
        if kind is None:
            continue
        rid = _row_id(row)
        if kind == "settings":
            transform_settings(row, ctx, settings, settings_meta)
            continue
        # Resume: rows already in the old bundle are skipped entirely
        # (they keep their original chunk files and manifest entries).
        # A row already exported is counted as "resumed", not "exported",
        # so the new run's tallies still reconcile against the new dump:
        # source == exported + quarantined + dropped + malformed + resumed.
        # Subscribe kinds are the exception (BJ-L3): a pre-decision
        # bundle's subscribe rows must not resume -- every row goes
        # through the transform and drops as dropped_other, exactly
        # like a fresh export.
        if kind not in SUBSCRIBE_DROP_KINDS \
                and rid is not None and rid <= resume_max_id.get(kind, 0):
            ctx.count(kind, "resumed")
            continue
        # Retention pre-filter (on the raw timestamp, before transform).
        # The cutoff is the exact epoch from `ctx.cutoffs` — computed
        # once per export (at export start, except `stat_users`,
        # dump-anchored after pass 1), recorded in the manifest, and
        # consumed verbatim by the importer/verifier (one definition,
        # one record).
        ret = RETENTION_FIELD.get(kind)
        if ret is not None:
            field, cutoff_key = ret
            cutoff = ctx.cutoffs.get(cutoff_key)
            if cutoff is not None:
                raw_ts = as_unix(row.get(field), ctx, rid, field)
                if raw_ts is not None and not _within_retention(
                        raw_ts, cutoff):
                    ctx.count(kind, "dropped_retention")
                    continue
        try:
            rec = transform_record(kind, row, ctx)
        except _DropRowSignal:
            if rid is not None:
                ctx.ids.get(kind, set()).discard(rid)
            continue  # counted as dropped_other inside the transform
        except Quarantine as q:
            if rid is not None:
                ctx.ids.get(kind, set()).discard(rid)
            # A row quarantined in the old bundle (same raw row) is not
            # quarantined twice; it counts as resumed.
            qfp = hashlib.sha256(_dump_line(row)).hexdigest()
            if qfp in ctx.resume_quarantined_fp.get(kind, set()):
                ctx.count(kind, "resumed")
                continue
            ctx.count(kind, "quarantined")
            writer.write_quarantine(kind, row, rid, str(q))
            continue
        if kind == "stat_users":
            # Aggregate (user decision 2026-12-10, option (a)): fold
            # the retained detail row into its unique-key group
            # instead of writing it out; the aggregated rows are
            # flushed after the loop (flush_stat_users_agg), one row
            # per group, so the bundle cannot violate the
            # v2_stat_user unique constraint on import.
            ctx.stat_users_aggregate(rec)
            continue
        if rid is None:
            # Rows without an id cannot resume by id; they resume by the
            # canonical fingerprint of the transformed record.
            efp = hashlib.sha256(_dump_line(rec)).hexdigest()
            fps = ctx.resume_exported_fp.setdefault(kind, set())
            if efp in fps:
                ctx.count(kind, "resumed")
                continue
            fps.add(efp)
        ctx.count(kind, "exported")
        writer.write_record(kind, rec, rid)
        if (kind == "orders" and opts.resume_dir is None
                and rec["plan_id"] not in ctx.ids["plans"]):
            # The importer remaps the original plan ID to its sentinel.
            # Only orders written to the bundle need this verification.
            ctx.orphans["orders_missing_plan"].append(
                {"order_id": rec["id"], "missing_plan_id": rec["plan_id"]})
            ctx.bump("orders_orphan_plan")
    # stat_users aggregation: emit one row per group now that all
    # retained rows have been folded (see flush_stat_users_agg).
    ctx.flush_stat_users_agg(writer)
    writer.set_bundle_json("settings", settings)
    writer.set_bundle_json("settings_meta", settings_meta)


# ---------------------------------------------------------------------------
# Manifest + report
# ---------------------------------------------------------------------------

def _record_resumed_orphan_orders(ctx: Ctx, writer: BundleWriter,
                                  old_order_files: list[dict]) -> None:
    # Orders are carried forward, but reference tables are written afresh.
    # Use the final bundle contents instead of trusting an old declaration or
    # counting only the newly written orders.
    plan_ids = {plan["id"] for plan in writer.bundle_json.get("plans", [])}
    new_order_files = (f for f in writer.all_files() if f["kind"] == "orders")
    orphans = ctx.orphans["orders_missing_plan"]
    root = writer.out_dir.resolve()
    for entry in chain(old_order_files, new_order_files):
        name = entry["path"]
        path = root / name
        if not path.is_file() or path.is_symlink() or not path.resolve().is_relative_to(root):
            raise DumpError(f"cannot read order chunk during resume: {name}")
        with path.open("rb") as chunk:
            for lineno, line in enumerate(chunk, 1):
                if not line.strip():
                    continue
                try:
                    order = json.loads(line)
                    if (not isinstance(order, dict) or type(order.get("id")) is not int
                            or type(order.get("plan_id")) is not int):
                        raise ValueError("missing integer order or plan ID")
                except ValueError as exc:
                    raise DumpError(f"invalid order in resumed chunk {name}:{lineno}") from exc
                if order["plan_id"] not in plan_ids:
                    orphans.append({"order_id": order["id"], "missing_plan_id": order["plan_id"]})
    if orphans:
        ctx.bump("orders_orphan_plan", len(orphans))


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _merge_resume_cutoffs(new_cutoffs: dict, old_cutoffs: dict) -> dict:
    """Merged manifest cutoffs for a resumed export (BM-L4).

    The manifest cutoff describes what the bundle actually contains,
    so per kind the MORE PERMISSIVE of the old/new cutoffs wins: the
    older epoch, and an explicit keep-all (null) from EITHER run beats
    any epoch. (Previously an old null was skipped, so resuming a
    ``--*-days 0`` bundle without the flag declared the new numeric
    cutoff and the importer pruned history the first run deliberately
    kept.) A tighter new-run flag still filters the new run's rows;
    it just cannot truthfully re-declare the bundle's contents while
    old rows remain — tightening retention requires a fresh export,
    not a resume. Garbage old values (non-int, non-null) are ignored.
    """
    merged = dict(new_cutoffs)
    for kind, old_cut in old_cutoffs.items():
        if old_cut is None:
            merged[kind] = None
        elif isinstance(old_cut, int) and not isinstance(old_cut, bool):
            if kind not in merged:
                merged[kind] = old_cut
            elif merged[kind] is not None and old_cut < merged[kind]:
                merged[kind] = old_cut
    return merged


def build_manifest(opts: Opts, ctx: Ctx, writer: BundleWriter,
                   dump_sha256: str, dump_bytes: int,
                   old_manifest: dict | None,
                   resume_max_id: dict[str, int]) -> dict:
    kinds: dict[str, dict] = {}
    files: list[dict] = []
    if old_manifest is not None:
        for f in old_manifest.get("files", []):
            # BJ-L3: a pre-decision bundle's subscribe chunk files are
            # not carried forward (the importer aborts on the unknown
            # kind); _load_resume already deleted them from disk.
            if f.get("kind") in SUBSCRIBE_DROP_KINDS:
                continue
            files.append(dict(f))
    # Per-kind tallies: resume merges old + new counts.
    all_kinds = set(ctx.counts) | set(BUNDLE_JSON_KINDS) | set(JSONL_KINDS)
    for kind in sorted(all_kinds):
        new = ctx.counts.get(kind, {})
        old = {}
        if old_manifest is not None and kind not in SUBSCRIBE_DROP_KINDS:
            old = old_manifest.get("kinds", {}).get(kind, {})
        # BJ-L3: subscribe kinds ignore the old tallies entirely, so
        # the merged entry is exactly the fresh-export shape
        # (source == dropped_other, exported 0, files []) and the
        # latest_run tallies reconcile against the new dump.
        entry = {
            "source": new.get("source", 0),
            "exported": old.get("exported", 0) + new.get("exported", 0),
            "quarantined": old.get("quarantined", 0) + new.get("quarantined", 0),
            "dropped_retention": old.get("dropped_retention", 0)
            + new.get("dropped_retention", 0),
            "dropped_other": old.get("dropped_other", 0)
            + new.get("dropped_other", 0),
            "malformed": old.get("malformed", 0) + new.get("malformed", 0),
            "resumed": old.get("resumed", 0) + new.get("resumed", 0),
            "merged": old.get("merged", 0) + new.get("merged", 0),
        }
        if old_manifest is not None:
            # The cumulative numbers above mix two dumps; latest_run is
            # the new run's own tallies, which reconcile against the new
            # dump: source == exported + quarantined + dropped_retention
            # + dropped_other + malformed + resumed + merged.
            entry["latest_run"] = {
                "source": new.get("source", 0),
                "exported": new.get("exported", 0),
                "quarantined": new.get("quarantined", 0),
                "dropped_retention": new.get("dropped_retention", 0),
                "dropped_other": new.get("dropped_other", 0),
                "malformed": new.get("malformed", 0),
                "resumed": new.get("resumed", 0),
                "merged": new.get("merged", 0),
            }
        if kind == "stat_users" and old_manifest is None \
                and ctx.stat_users_agg_stats is not None:
            # Aggregation record for the verifier: pre/post row counts
            # and exact u/d totals, so the verifier can prove the fold
            # preserved traffic bit-for-bit. Only on fresh exports —
            # on a resumed export the stats describe the new run only
            # while the bundle also holds old (unaggregated) rows.
            entry["aggregation"] = dict(ctx.stat_users_agg_stats)
        kind_files = [f for f in files if f.get("kind") == kind]
        kind_files += [f for f in writer.all_files()
                       if f.get("kind") == kind]
        if kind in BUNDLE_JSON_KINDS:
            rows = writer.bundle_json.get(kind)
            n = len(rows) if isinstance(rows, list) else 0
            if kind == "settings":
                n = len(writer.bundle_json.get("settings", {}))
            entry["file"] = "bundle.json"
            entry["rows_in_bundle_json"] = n
            # bundle.json kinds are re-emitted wholesale on resume, so
            # the count is the new run's count, not old + new.
            entry["exported"] = new.get("exported", 0)
        else:
            entry["files"] = [f["path"] for f in kind_files]
            ids = [f["min_id"] for f in kind_files
                   if f.get("min_id") is not None]
            ide = [f["max_id"] for f in kind_files
                   if f.get("max_id") is not None]
            entry["min_id"] = min(ids) if ids else None
            entry["max_id"] = max(ide) if ide else None
        if kind == "plans" and ctx.source_money:
            # Source prices sums in integer cents, per period; the
            # verifier compares the bundle sums against these so a lost
            # price fails loudly instead of passing as 0 == 0.
            entry["source_money"] = dict(ctx.source_money)
            if ctx.source_money_unparseable:
                entry["source_money_unparseable"] = (
                    ctx.source_money_unparseable)
        kinds[kind] = entry
    files += writer.all_files()
    q_files = [f["path"] for f in files if f.get("kind") == "quarantine"]
    old_q = 0
    q_reasons = dict(writer.quarantine_reasons)
    if old_manifest is not None:
        old_q = old_manifest.get("quarantine", {}).get("count", 0)
        # Reasons merge old + new like the count does (BM-L3: the old
        # histogram was adjusted by _load_resume for any subscribe
        # rows stripped from the carried quarantine chunks).
        for reason, n in (old_manifest.get("quarantine", {})
                          .get("reasons") or {}).items():
            q_reasons[reason] = q_reasons.get(reason, 0) + n
    # Retention cutoffs: the exact epochs the exporter actually
    # filtered on. Keep-all kinds are written as explicit nulls (B11):
    # a manifest that says nothing about a kind would let the verifier
    # DERIVE a cutoff from exported_at and wrongly expect pruning.
    # On a resumed export the old run filtered with its own anchor
    # (export start, or the dump's latest `record_at` for
    # `stat_users`), so the merged manifest must declare the
    # more permissive cutoff per kind (older epoch; keep-all null
    # from either run wins — BM-L4) — otherwise rows the old run
    # legitimately kept would fail the verifier's oldest-retained
    # check / be pruned by the importer against the newer cutoff.
    new_cutoffs = dict(ctx.cutoffs)
    if old_manifest is not None:
        new_cutoffs = _merge_resume_cutoffs(
            new_cutoffs, old_manifest.get("retention_cutoffs") or {})
    # bundle.json's own SHA-256 (R-M6): the manifest must let the
    # importer/verifier prove bundle.json itself untampered — it is not
    # listed in `files[]` (small-table kinds live inside it), so its
    # hash is recorded here instead.
    bundle_json_sha256 = _sha256_file(writer.out_dir / "bundle.json")
    if ctx.admin_override is not None:
        # Other admin users (emails only) — unchanged by the override.
        # Round-30 D30-P2-4: declaration lists only admins
        # whose rows actually emit (non-LDH rows quarantine).
        ctx.admin_override["other_admin_emails"] = [
            em for (uid, em) in ctx.admin_users
            if uid != ctx.admin_override["user_id"]
            and _email_domain_ascii_ldh_round30(em.strip())]
    manifest = {
        "bundle_format_version": BUNDLE_FORMAT_VERSION,
        "tool": "export_mysql.py",
        "tool_version": TOOL_VERSION,
        "exported_at": datetime.now(timezone.utc).isoformat(),
        "source": {
            "dump_file": opts.dump.name,
            "dump_sha256": dump_sha256,
            "dump_bytes": dump_bytes,
            "source_tz": opts.source_tz,
        },
        "retention": ctx.retention,
        "retention_cutoffs": new_cutoffs,
        "bundle_json_sha256": bundle_json_sha256,
        "kinds": kinds,
        "files": files,
        "quarantine": {
            "count": old_q + writer.quarantine_count,
            "files": q_files,
            "reasons": q_reasons,
        },
        "warnings": ctx.report.warnings,
        "warning_examples": ctx.report.warning_examples,
        "extra_counts": ctx.extra,
        "rewrites": ctx.rewrites,
        "orphans": ctx.orphans,
        "dropped_other_rows": ctx.dropped_other_rows,
        "admin_override": ctx.admin_override,
        "dropped_tables": ctx.dropped_tables,
        "skipped_tables": ctx.skipped_tables,
        "unmapped_tables": ctx.unmapped_tables,
        "schema_notes": ctx.schema_notes,
        "resumed_from": None,
    }
    if old_manifest is not None:
        # BJ-L3: previous_kinds is a record of the old bundle, but it
        # must not carry subscribe file entries/counts forward either:
        # fold the old exported rows into dropped_other (the same
        # user-decision drop a fresh export applies) and clear the
        # file list / id range.
        previous_kinds = {}
        # BM-L3: subscribe rows stripped from carried quarantine
        # chunks by _load_resume fold into dropped_other too.
        q_dropped = old_manifest.get(
            "_resume_quarantine_subscribe_dropped") or {}
        for kind, entry in old_manifest.get("kinds", {}).items():
            entry = dict(entry)
            if kind in SUBSCRIBE_DROP_KINDS:
                entry["dropped_other"] = (
                    entry.get("dropped_other", 0)
                    + entry.get("exported", 0)
                    + q_dropped.get(kind, 0))
                entry["exported"] = 0
                entry["quarantined"] = max(
                    0, entry.get("quarantined", 0)
                    - q_dropped.get(kind, 0))
                entry["resumed"] = 0
                entry["files"] = []
                entry["min_id"] = None
                entry["max_id"] = None
            previous_kinds[kind] = entry
        manifest["resumed_from"] = {
            "exported_at": old_manifest.get("exported_at"),
            "previous_kinds": previous_kinds,
            "dump_sha256_changed": bool(
                getattr(ctx, "resume_dump_changed", False)),
        }
    return manifest


def build_report(opts: Opts, ctx: Ctx, writer: BundleWriter,
                 manifest: dict) -> dict:
    review: list[dict] = list(ctx.report.review)
    orphans = ctx.orphans.get("orders_missing_plan", [])
    if orphans:
        review.append({
            "code": "orphan_orders",
            "count": len(orphans),
            "detail": "Orders whose plan was deleted on the original panel. "
                      "The importer remaps them to the sentinel plan "
                      "'已删除套餐' (id 0) and reports each one; review "
                      "manifest.orphans.orders_missing_plan for the list.",
        })
    if ctx.extra.get("users_without_id"):
        review.append({
            "code": "users_without_id",
            "count": ctx.extra["users_without_id"],
            "detail": "Users with no legacy id got fresh sequence ids; "
                      "their history rows cannot be FK-remapped. Should "
                      "be 0 for a real migration.",
        })
    if ctx.rewrites.get("user_uuids") or ctx.rewrites.get("user_tokens"):
        review.append({
            "code": "user_identity_regenerated",
            "count": len(ctx.rewrites.get("user_uuids", []))
            + len(ctx.rewrites.get("user_tokens", [])),
            "detail": "Duplicate uuid/token values in the source were "
                      "regenerated (see manifest.rewrites). Affected users "
                      "must re-issue their subscription links.",
        })
    if ctx.unmapped_tables:
        review.append({
            "code": "unmapped_tables",
            "count": sum(ctx.unmapped_tables.values()),
            "detail": f"Rows in v2_* tables with no importer were skipped: "
                      f"{ctx.unmapped_tables}.",
        })
    if ctx.dropped_tables:
        review.append({
            "code": "dropped_v2_log",
            "count": ctx.dropped_tables.get("v2_log", {}).get("rows", 0),
            "detail": "Pre-2026-03-11 v2_log rows have no PG equivalent "
                      "and were dropped (count + date range in the "
                      "manifest).",
        })
        other_drops = {t: i.get("rows", 0) for t, i in
                       ctx.dropped_tables.items() if t != "v2_log"}
        if other_drops:
            review.append({
                "code": "dropped_tables",
                "count": sum(other_drops.values()),
                "detail": "Tables with no PG equivalent, dropped at "
                          f"export (see manifest.dropped_tables): "
                          f"{other_drops}.",
            })
    agg = ctx.stat_users_agg_stats
    if agg is not None:
        review.append({
            "code": "stat_users_aggregated",
            "count": agg["output_rows"],
            "detail": f"stat_users aggregated by (user_id, "
                      f"server_rate_bps, record_type, record_at) at "
                      f"export (user decision 2026-12-10, option (a)): "
                      f"{agg['input_rows']} retained rows -> "
                      f"{agg['output_rows']} rows ({agg['merged']} "
                      f"merged into their groups; largest group "
                      f"{agg['max_group_rows']} rows); u/d totals "
                      f"preserved exactly (u {agg['input_u']} -> "
                      f"{agg['output_u']}, d {agg['input_d']} -> "
                      f"{agg['output_d']}); one row per group, so the "
                      f"v2_stat_user unique constraint cannot be "
                      f"violated on import.",
        })
    if ctx.counts.get("stat_users", {}).get("resumed", 0):
        review.append({
            "code": "stat_users_resumed_unaggregated",
            "count": ctx.counts["stat_users"]["resumed"],
            "detail": "Resumed stat_users rows were exported by an "
                      "older run without aggregation and are still "
                      "unaggregated in the bundle; re-export fresh for "
                      "cutover, or the import may still hit the "
                      "v2_stat_user unique constraint.",
        })
    stat_cutoff = ctx.cutoffs.get("stat_users")
    if stat_cutoff is not None and ctx.stat_users_max_record_at is not None:
        retained = manifest.get("kinds", {}).get(
            "stat_users", {}).get("exported", 0)
        review.append({
            "code": "stat_users_7day_retention",
            "count": retained,
            "detail": "stat_users keeps only the most recent 7 days of "
                      "dump data (user retention policy 2026-12-10); "
                      "older rows are deliberately dropped as retention "
                      "policy (see manifest retention_cutoffs.stat_users "
                      "and the dropped_retention tally), not lost.",
        })
    if ctx.admin_override is not None:
        ov = ctx.admin_override
        detail = (f"Primary admin user id {ov['user_id']} overridden to "
                  f"{ov['new_email']} (was {ov['old_email']})")
        if ov.get("password_changed"):
            detail += "; password replaced with a bcrypt cost-10 hash"
        else:
            detail += "; password unchanged"
        if ov.get("other_admin_emails"):
            detail += ("; other admin users unchanged: "
                       f"{ov['other_admin_emails']}")
        review.append({"code": "admin_override", "count": 1,
                       "detail": detail})
    elif ctx.admin_override_requested:
        review.append({
            "code": "admin_override_no_admin",
            "count": 0,
            "detail": "Admin override flags were given but the dump has "
                      "no user with is_admin=1; no override was applied.",
        })
    if ctx.skipped_tables:
        review.append({
            "code": "skipped_plugins",
            "count": ctx.skipped_tables.get("v2_plugins", {}).get("rows", 0),
            "detail": "Plugin rows skipped entirely by user decision: no "
                      "plugin data is imported, native or external.",
        })
    if ctx.schema_notes:
        review.append({
            "code": "schema_drift",
            "count": len(ctx.schema_notes),
            "detail": "Columns present/absent vs the v2 spec expectation; "
                      "see manifest.schema_notes.",
        })
    malformed_total = sum(
        e.get("malformed", 0) for e in manifest["kinds"].values())
    if malformed_total:
        review.append({
            "code": "malformed_rows",
            "count": malformed_total,
            "detail": "Dump rows whose value count did not match the "
                      "column list. They were skipped (never misaligned); "
                      "re-dump the affected tables -- a truncated or "
                      "hand-edited dump is the usual cause.",
        })
    summary = {}
    for kind, entry in manifest["kinds"].items():
        summary[kind] = {
            "source": entry.get("source", 0),
            "exported": entry.get("exported", 0),
            "quarantined": entry.get("quarantined", 0),
            "dropped_retention": entry.get("dropped_retention", 0),
            "dropped_other": entry.get("dropped_other", 0),
            "malformed": entry.get("malformed", 0),
            "resumed": entry.get("resumed", 0),
            "merged": entry.get("merged", 0),
        }
    return {
        "tool": "export_mysql.py",
        "tool_version": TOOL_VERSION,
        "bundle_format_version": BUNDLE_FORMAT_VERSION,
        "exported_at": manifest["exported_at"],
        "source": manifest["source"],
        "retention": manifest["retention"],
        "summary_by_kind": summary,
        "extra_counts": ctx.extra,
        "warnings": ctx.report.warnings,
        "warning_examples": ctx.report.warning_examples,
        "rewrites": ctx.rewrites,
        "orphans": ctx.orphans,
        "quarantine_reasons": writer.quarantine_reasons,
        "dropped_tables": ctx.dropped_tables,
        "skipped_tables": ctx.skipped_tables,
        "unmapped_tables": ctx.unmapped_tables,
        "schema_notes": ctx.schema_notes,
        "review": review,
        "secrets_notice": (
            "This bundle is a full-database secret: password hashes, "
            "subscription tokens, gateway secrets, SMTP credentials, "
            "machine tokens. Keep it mode 0600, encrypt it if it leaves "
            "this host, never print row contents, never commit it, and "
            "delete it after a successful import."
        ),
        "upload": (
            "At cutover the user uploads the whole bundle directory (or "
            "the .tar.gz archive when --archive is used). The importer "
            "reads manifest.json first, then bundle.json, then the "
            "*.jsonl chunk files in filename order."
        ),
    }


# ---------------------------------------------------------------------------
# Validation (re-read a bundle directory and check it against its manifest)
# ---------------------------------------------------------------------------

# Sidecar files that legitimately live in a bundle directory without
# being listed in manifest `files[]` (bundle.json is hash-covered via
# `bundle_json_sha256`; manifest.json/report.json are the manifest
# itself and the human review document).
_BUNDLE_SIDECAR_FILES = ("manifest.json", "bundle.json", "report.json")


def _normalize_bundle_rel_path(raw) -> str | None:
    """Canonical in-bundle relative path for a manifest-listed file,
    or None if the path is unusable (non-string, empty, absolute, or
    escaping via `..`). `./x` and `sub//x` normalize to `x` / `sub/x`
    so the manifest, `--validate`, the archive, and the importer all
    agree on one spelling (BU-L3)."""
    if not isinstance(raw, str) or not raw:
        return None
    path = Path(raw)
    if path.is_absolute():
        return None
    parts = [p for p in path.parts if p not in ("", ".")]
    if not parts or ".." in parts:
        return None
    return "/".join(parts)


def _bundle_allowed_paths(manifest: dict) -> set[str]:
    """Every relative path allowed to exist in a bundle directory:
    the sidecars plus every manifest-listed file (normalized)."""
    allowed = set(_BUNDLE_SIDECAR_FILES)
    for f in manifest.get("files", []):
        if isinstance(f, dict):
            norm = _normalize_bundle_rel_path(f.get("path"))
            if norm is not None:
                allowed.add(norm)
    return allowed


def _unlisted_bundle_entries(bundle_dir: Path,
                             allowed: set[str]) -> list[str]:
    """BS-L1 root fix: anything inside the bundle directory that the
    manifest does not list (and is not a sidecar or a directory
    containing listed files) is reported — nested/case-variant/hidden/
    suffixed strays, stray directories, FIFOs and symlinks included.
    The exporter never writes such entries; a hand-placed file or a
    directory-merge copy error is the only way they appear, and left
    alone they would ride into the upload archive."""
    ancestors: set[str] = set()
    for name in allowed:
        parts = name.split("/")
        for i in range(1, len(parts)):
            ancestors.add("/".join(parts[:i]))
    unlisted: list[str] = []
    for root, dirnames, filenames in os.walk(bundle_dir,
                                             followlinks=False):
        root_path = Path(root)
        for dirname in list(dirnames):
            rel = (root_path / dirname).relative_to(bundle_dir).as_posix()
            if rel not in ancestors and rel not in allowed:
                unlisted.append(rel + "/")
            if (root_path / dirname).is_symlink():
                # Never descend through a symlinked directory; a
                # listed path through it is the importer's business,
                # anything else was just flagged above.
                dirnames.remove(dirname)
        for filename in filenames:
            rel = (root_path / filename).relative_to(
                bundle_dir).as_posix()
            if rel not in allowed:
                unlisted.append(rel)
    return sorted(unlisted)


def _write_private_file(path: Path, text: str) -> None:
    """Write a bundle sidecar atomically at mode 0600 (D-M39/A10):
    temp file in the same directory + os.replace, so a pre-planted
    symlink at ``path`` is replaced, never followed, and a crash
    cannot leave a half-written manifest."""
    fd, tmp_name = tempfile.mkstemp(
        dir=path.parent, prefix=f".{path.name}-", suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _write_bundle_archive(out: Path, manifest: dict,
                          archive_path: Path) -> None:
    """BS-L1 root fix: tar an allowlist — manifest-listed files plus
    the sidecars — never the whole directory, so a stray file in the
    bundle dir cannot ride into the upload artifact even if it was
    planted after validation. Bare relative arcnames (no directory
    prefix for root files), matching the cutover runbook.
    Symlinked entries are refused (D-M40): tar.add would otherwise
    pack the link target's content from outside the bundle. The
    archive itself is written to a temp file + os.replace so a
    symlinked archive path is never followed."""
    for name in sorted(_bundle_allowed_paths(manifest)):
        item = out / name
        if item.is_symlink():
            raise DumpError(
                f"refusing to archive symlinked bundle entry: {name}")
    fd, tmp_name = tempfile.mkstemp(
        dir=archive_path.parent, prefix=".bundle-archive-",
        suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as raw:
            with tarfile.open(fileobj=raw, mode="w:gz") as tar:
                for name in sorted(_bundle_allowed_paths(manifest)):
                    item = out / name
                    if item.is_file():
                        tar.add(item, arcname=name, recursive=False)
        os.replace(tmp_name, archive_path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def validate_bundle(bundle_dir: Path) -> tuple[bool, list[str]]:
    errors: list[str] = []
    manifest_path = bundle_dir / "manifest.json"
    if not manifest_path.is_file():
        return False, ["manifest.json is missing"]
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (ValueError, OSError) as exc:
        return False, [f"manifest.json is not valid JSON: {exc}"]
    if not isinstance(manifest, dict):
        return False, ["manifest.json is not a JSON object"]
    if manifest_path.is_symlink():
        errors.append("manifest.json is a symlink")
    for section in ("kinds", "quarantine"):
        if section in manifest and not isinstance(manifest[section], dict):
            errors.append(f"manifest {section} is not a JSON object")
            manifest[section] = {}
    if "files" in manifest and not isinstance(manifest["files"], list):
        errors.append("manifest files is not a JSON array")
        manifest["files"] = []
    if manifest.get("bundle_format_version") != BUNDLE_FORMAT_VERSION:
        errors.append(
            f"bundle_format_version is "
            f"{manifest.get('bundle_format_version')!r}, expected "
            f"{BUNDLE_FORMAT_VERSION}")
    # bundle.json
    bundle_path = bundle_dir / "bundle.json"
    if not bundle_path.is_file():
        errors.append("bundle.json is missing")
    else:
        if bundle_path.is_symlink():
            errors.append("bundle.json is a symlink")
        try:
            bundle = json.loads(bundle_path.read_text(encoding="utf-8"))
        except ValueError as exc:
            errors.append(f"bundle.json is not valid JSON: {exc}")
            bundle = {}
        if not isinstance(bundle, dict):
            errors.append("bundle.json is not a JSON object")
            bundle = {}
        for kind in BUNDLE_JSON_KINDS:
            if kind in bundle:
                n = len(bundle[kind]) if isinstance(bundle[kind], list) \
                    else len(bundle[kind]) if isinstance(bundle[kind], dict) \
                    else -1
                entry = manifest.get("kinds", {}).get(kind, {})
                if not isinstance(entry, dict):
                    entry = {}
                if entry.get("rows_in_bundle_json") != n:
                    errors.append(
                        f"bundle.json kind {kind}: {n} rows, manifest says "
                        f"{entry.get('rows_in_bundle_json')}")
    # bundle.json itself must be hash-covered (R-M6): it is not listed
    # in `files[]`, so its SHA-256 lives in `bundle_json_sha256`. A
    # manifest without it fails the gate — a missing hash is a fail,
    # never a skip.
    if bundle_path.is_file():
        want_bundle_sha = manifest.get("bundle_json_sha256")
        if not want_bundle_sha:
            errors.append(
                "manifest declares no bundle_json_sha256 for bundle.json "
                "(hash verification is mandatory)")
        elif _sha256_file(bundle_path) != want_bundle_sha:
            errors.append("sha256 mismatch: bundle.json")
    # chunk files
    seen_rows: dict[str, int] = {}
    seen_paths: set[str] = set()
    for f in manifest.get("files", []):
        norm = _normalize_bundle_rel_path(f.get("path")) \
            if isinstance(f, dict) else None
        if norm is None:
            errors.append(
                f"listed path escapes the bundle directory: "
                f"{f.get('path')!r}" if isinstance(f, dict)
                else f"malformed files[] entry: {f!r}")
            continue
        if norm in seen_paths:
            # Duplicate entries double-count rows and can mask a
            # missing chunk (D-M40).
            errors.append(f"duplicate files[] entry: {norm}")
            continue
        seen_paths.add(norm)
        path = bundle_dir / norm
        if path.is_symlink():
            errors.append(f"listed file is a symlink: {norm}")
            continue
        if not path.is_file():
            errors.append(f"missing file: {f['path']}")
            continue
        actual_sha = _sha256_file(path)
        if actual_sha != f.get("sha256"):
            errors.append(f"sha256 mismatch: {f['path']}")
        if f["path"].endswith(".jsonl"):
            n = 0
            min_id = None
            max_id = None
            with open(path, "rb") as fh:
                for lineno, raw in enumerate(fh, 1):
                    if not raw.strip():
                        continue  # blank lines: importer skips them too
                    try:
                        line = raw.decode("utf-8", errors="strict")
                    except UnicodeDecodeError:
                        errors.append(
                            f"{f['path']}:{lineno}: not valid UTF-8")
                        continue
                    try:
                        obj = json.loads(line)
                    except ValueError:
                        errors.append(
                            f"{f['path']}:{lineno}: not valid JSON")
                        continue
                    n += 1
                    rid = obj.get("id") if isinstance(obj, dict) else None
                    if rid is None and f.get("kind") == "quarantine":
                        # Quarantine records carry source_id, not id.
                        rid = obj.get("source_id") if isinstance(obj, dict) \
                            else None
                    if isinstance(rid, int):
                        min_id = rid if min_id is None else min(min_id, rid)
                        max_id = rid if max_id is None else max(max_id, rid)
            if n != f.get("rows"):
                errors.append(
                    f"{f['path']}: {n} lines, manifest says {f.get('rows')}")
            if f.get("min_id") is not None and min_id != f.get("min_id"):
                errors.append(f"{f['path']}: min_id {min_id} != manifest "
                              f"{f.get('min_id')}")
            if f.get("max_id") is not None and max_id != f.get("max_id"):
                errors.append(f"{f['path']}: max_id {max_id} != manifest "
                              f"{f.get('max_id')}")
            kind = f.get("kind")
            if kind:
                seen_rows[kind] = seen_rows.get(kind, 0) + n
    for kind, entry in manifest.get("kinds", {}).items():
        if kind in BUNDLE_JSON_KINDS or kind == "settings":
            continue
        if not isinstance(entry, dict):
            errors.append(f"kind {kind}: manifest entry is not an object")
            continue
        if entry.get("exported") != seen_rows.get(kind, 0):
            errors.append(
                f"kind {kind}: manifest exported="
                f"{entry.get('exported')}, files hold "
                f"{seen_rows.get(kind, 0)} rows")
    q = manifest.get("quarantine", {})
    if q.get("count", 0) != seen_rows.get("quarantine", 0):
        errors.append(
            f"quarantine: manifest count={q.get('count')}, files hold "
            f"{seen_rows.get('quarantine', 0)} rows")
    # BS-L1: fail loud on any file the manifest does not list, so a
    # stray (nested, case-variant, hidden, suffixed, directory, FIFO)
    # can never pass validation and ride into the upload archive.
    for rel in _unlisted_bundle_entries(
            bundle_dir, _bundle_allowed_paths(manifest)):
        errors.append(f"unlisted file in bundle directory: {rel}")
    return (not errors), errors


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def _load_resume(resume_dir: Path):
    manifest_path = resume_dir / "manifest.json"
    if not manifest_path.is_file():
        raise DumpError(f"--resume directory has no manifest.json: {resume_dir}")
    try:
        old = json.loads(manifest_path.read_text(encoding="utf-8"))
    except ValueError as exc:
        raise DumpError(f"--resume manifest.json is not valid JSON: {exc}")
    if old.get("bundle_format_version") != BUNDLE_FORMAT_VERSION:
        raise DumpError(
            f"--resume manifest bundle_format_version is "
            f"{old.get('bundle_format_version')!r}, expected "
            f"{BUNDLE_FORMAT_VERSION}")
    # BU-L3: normalize every listed path up front (`./x`, `sub//x`
    # become `x`, `sub/x`) so the carried manifest, `--validate`, the
    # archive and the importer all agree on one spelling; a listed
    # path escaping the bundle is rejected loudly, never followed.
    for f in old.get("files", []):
        norm = _normalize_bundle_rel_path(f.get("path")) \
            if isinstance(f, dict) else None
        if norm is None:
            raise DumpError(
                f"--resume manifest listed path escapes the bundle "
                f"directory: "
                f"{f.get('path')!r}" if isinstance(f, dict)
                else f"--resume manifest malformed files[] entry: {f!r}")
        f["path"] = norm
    q_files = old.get("quarantine", {}).get("files")
    if isinstance(q_files, list):
        old["quarantine"]["files"] = [
            _normalize_bundle_rel_path(p) or p for p in q_files]
    max_id: dict[str, int] = {}
    resume_files: dict[str, list[dict]] = {}
    for kind, entry in old.get("kinds", {}).items():
        # BJ-L3: subscribe kinds never resume by id -- their rows are
        # re-read from the new dump and dropped like a fresh export.
        if kind in SUBSCRIBE_DROP_KINDS:
            continue
        if entry.get("max_id") is not None:
            max_id[kind] = entry["max_id"]
    for f in old.get("files", []):
        if f.get("kind") in SUBSCRIBE_DROP_KINDS:
            continue
        resume_files.setdefault(f.get("kind", ""), []).append(f)
    # BJ-L3: delete a pre-decision bundle's subscribe chunk files from
    # disk (resume is in place; an unlisted .jsonl left behind would
    # abort the importer just like a listed one). Listed subscribe
    # chunks go whatever in-bundle relative path they carry; stray
    # subscribe chunks (canonical or misnamed, BS-L2) go too. A file
    # listed under any OTHER kind is never deleted, even if its name
    # looks like a subscribe chunk (BS-L2) — the same listed-file
    # protection the quarantine sweep applies. Strays below the root
    # are not swept here; the `--validate` unlisted-file check and
    # the archive allowlist (BS-L1) keep them out of the artifact.
    protected = {f["path"] for f in old.get("files", [])
                 if f.get("kind") not in SUBSCRIBE_DROP_KINDS}
    doomed = {f["path"] for f in old.get("files", [])
              if f.get("kind") in SUBSCRIBE_DROP_KINDS}
    for kind in SUBSCRIBE_DROP_KINDS:
        doomed.update(p.name for p in resume_dir.glob(f"{kind}*.jsonl"))
    for rel in sorted(doomed - protected):
        path = resume_dir / rel
        if path.is_symlink() or path.is_file():
            path.unlink()
    # BM-L3: subscribe-kind rows quarantined by a pre-decision bundle
    # live inside the carried quarantine chunks (kind "quarantine",
    # row kind subscribe_logs/subscribe_abuse, tokens included) —
    # strip them too, so a resumed bundle holds no subscribe history
    # anywhere. Chunks are rewritten in place (surviving lines kept
    # verbatim); a chunk emptied by the strip is deleted and its
    # manifest entry dropped. Counts/reasons on the old manifest are
    # adjusted here; build_manifest folds the removed rows into
    # previous_kinds dropped_other.
    #
    # BP-L1/L2: stray quarantine*.jsonl files (unlisted, canonical or
    # misnamed) are deleted outright rather than stripped-and-left:
    # their rows were never counted in the manifest, quarantine is
    # never imported, and adopting them would fabricate accounting
    # and provenance. Left behind, they abort the importer as
    # unlisted chunks and get tarred into the archive. Listed chunks
    # are stripped whatever relative path shape the importer would
    # load (including a subdirectory inside the bundle); a listed
    # path escaping the bundle is rejected loudly instead of being
    # followed or silently carried.
    q_removed: dict[str, int] = {}
    q_removed_reasons: dict[str, int] = {}
    q_surviving_reasons: dict[str, int] = {}
    listed_q = {f["path"]: f for f in old.get("files", [])
                if f.get("kind") == "quarantine"}
    listed_root_names = {Path(f["path"]).as_posix()
                         for f in old.get("files", [])}
    for stray in sorted(resume_dir.glob("quarantine*.jsonl")):
        if stray.name in listed_root_names:
            continue
        if stray.is_file() or stray.is_symlink():
            stray.unlink()
            print(f"WARNING: resume: deleted unlisted quarantine "
                  f"chunk {stray.name} (never counted in the "
                  f"manifest; quarantine is not imported)",
                  file=sys.stderr)
    resume_root = resume_dir.resolve()
    for name in list(listed_q):
        rel = Path(name)
        if rel.is_absolute() or ".." in rel.parts:
            raise DumpError(
                f"--resume manifest quarantine path escapes the "
                f"bundle directory: {name!r}")
        path = resume_dir / rel
        try:
            path.resolve().relative_to(resume_root)
        except ValueError:
            raise DumpError(
                f"--resume manifest quarantine path escapes the "
                f"bundle directory: {name!r}")
        if not path.is_file():
            continue
        kept: list[bytes] = []
        removed_here = 0
        for raw in path.read_bytes().splitlines(keepends=True):
            obj = None
            if raw.strip():
                try:
                    obj = json.loads(raw)
                except ValueError:
                    obj = None
            if isinstance(obj, dict) \
                    and obj.get("kind") in SUBSCRIBE_DROP_KINDS:
                removed_here += 1
                q_removed[obj["kind"]] = \
                    q_removed.get(obj["kind"], 0) + 1
                reason = obj.get("reason")
                if isinstance(reason, str):
                    q_removed_reasons[reason] = \
                        q_removed_reasons.get(reason, 0) + 1
                continue
            kept.append(raw)
            if isinstance(obj, dict) \
                    and isinstance(obj.get("reason"), str):
                q_surviving_reasons[obj["reason"]] = \
                    q_surviving_reasons.get(obj["reason"], 0) + 1
        if not removed_here:
            continue
        entry = listed_q.get(name)
        if not any(line.strip() for line in kept):
            path.unlink()
            if entry is not None:
                old["files"] = [f for f in old.get("files", [])
                                if f is not entry]
                resume_files["quarantine"] = [
                    f for f in resume_files.get("quarantine", [])
                    if f is not entry]
            continue
        data = b"".join(kept)
        # BS-L3: write via a temp file in the same directory +
        # os.replace, never through the listed path itself — a
        # symlinked chunk must not rewrite its target (possibly
        # another listed chunk) and a hardlinked chunk must not
        # modify the outside inode (e.g. a `cp -al` bundle copy).
        # The replace swaps in a fresh regular file, mode 0600.
        fd, tmp_name = tempfile.mkstemp(
            dir=path.parent, prefix=".quarantine-strip-", suffix=".tmp")
        try:
            os.fchmod(fd, 0o600)
            with os.fdopen(fd, "wb") as fh:
                fh.write(data)
            os.replace(tmp_name, path)
        except BaseException:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
            raise
        if entry is not None:
            ids = []
            rows = 0
            for raw in kept:
                if not raw.strip():
                    continue
                rows += 1
                try:
                    obj = json.loads(raw)
                except ValueError:
                    continue
                rid = obj.get("source_id") if isinstance(obj, dict) \
                    else None
                if isinstance(rid, int):
                    ids.append(rid)
            entry["rows"] = rows
            entry["sha256"] = hashlib.sha256(data).hexdigest()
            entry["min_id"] = min(ids) if ids else None
            entry["max_id"] = max(ids) if ids else None
    if q_removed:
        old["_resume_quarantine_subscribe_dropped"] = q_removed
        q_old = old.setdefault("quarantine", {})
        q_old["count"] = max(
            0, q_old.get("count", 0) - sum(q_removed.values()))
        if q_old.get("reasons"):
            reasons = dict(q_old["reasons"])
            for reason, n in q_removed_reasons.items():
                reasons[reason] = reasons.get(reason, 0) - n
                if reasons[reason] <= 0:
                    reasons.pop(reason, None)
            q_old["reasons"] = reasons
        else:
            q_old["reasons"] = q_surviving_reasons
    # Fingerprints for rows that have no id to resume by: exported
    # records without an "id" key, and quarantined raw rows. Both are
    # canonical-JSON sha256 so re-reading the old bundle reproduces them.
    exported_fp: dict[str, set] = {}
    quarantined_fp: dict[str, set] = {}
    for f in old.get("files", []):
        if f.get("kind") in SUBSCRIBE_DROP_KINDS:
            continue
        path = resume_dir / f["path"]
        if not path.is_file() or not f["path"].endswith(".jsonl"):
            continue
        kind = f.get("kind", "")
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            if kind == "quarantine":
                # BM-L3: subscribe-kind quarantine rows were stripped
                # above; never fingerprint them for resume either.
                if isinstance(obj, dict) \
                        and obj.get("kind") in SUBSCRIBE_DROP_KINDS:
                    continue
                row = obj.get("row") if isinstance(obj, dict) else None
                if isinstance(row, dict):
                    fp = hashlib.sha256(_dump_line(row)).hexdigest()
                    quarantined_fp.setdefault(
                        obj.get("kind", ""), set()).add(fp)
            elif isinstance(obj, dict) and "id" not in obj:
                fp = hashlib.sha256(_dump_line(obj)).hexdigest()
                exported_fp.setdefault(kind, set()).add(fp)
    return old, max_id, resume_files, exported_fp, quarantined_fp


def cmd_export(args) -> int:
    opts = Opts(args)
    if not opts.dump.is_file():
        print(f"error: dump file not found: {opts.dump}", file=sys.stderr)
        return 2
    dump_bytes = opts.dump.stat().st_size
    dump_sha256 = _sha256_file(opts.dump)
    old_manifest = None
    resume_max_id: dict[str, int] = {}
    resume_files: dict[str, list[dict]] = {}
    resume_exported_fp: dict = {}
    resume_quarantined_fp: dict = {}
    if opts.resume_dir is not None:
        if not opts.resume_dir.is_dir():
            print(f"error: --resume directory not found: {opts.resume_dir}",
                  file=sys.stderr)
            return 2
        # Resume works in place: the bundle directory IS the resume dir,
        # so old chunk files stay put and the manifest stays accurate.
        # Compare canonical paths: ./bundle and bundle are the same
        # directory (D-M38).
        if opts.out.resolve() != opts.resume_dir.resolve():
            print("error: --resume works in place: pass the same directory "
                  "as --out and --resume (or omit --out)",
                  file=sys.stderr)
            return 2
    # Fresh export builds in a sibling temp directory and swaps it
    # into place only after the self-check passes (D-M39): stale
    # chunks from a previous bundle can never mix with the new
    # manifest, a crash leaves the old bundle intact, and a symlinked
    # --out is replaced as a link, never followed. Resume is
    # in-place by design.
    work_dir = opts.out
    if opts.resume_dir is None:
        opts.out.parent.mkdir(parents=True, exist_ok=True)
        work_dir = Path(tempfile.mkdtemp(
            dir=opts.out.parent,
            prefix=f".{opts.out.name}.export-", suffix=".tmp"))
        os.chmod(work_dir, 0o700)
    report = Report()
    ctx = Ctx(opts, report)
    # Pass 1 FIRST (D-M38): _load_resume deletes/rewrites files in the
    # old bundle, so it must not run until the new dump has parsed
    # cleanly -- a bad dump must not damage the previous bundle.
    pass1_collect(DumpParser(opts.dump, report), ctx)
    if opts.resume_dir is not None:
        old_manifest, resume_max_id, resume_files, resume_exported_fp, \
            resume_quarantined_fp = _load_resume(opts.resume_dir)
    # R-L29: resume is id-based, NOT an update mechanism — a row whose
    # values changed in the new dump keeps its OLD values and a row
    # deleted from the new dump stays in the bundle. That is only safe
    # when the operator knows the dumps differ by append-only delta
    # rows (the rehearsal loop). Say so loudly when the dump itself
    # changed, so a changed-row resume is never mistaken for a
    # re-export; the flag is also recorded in manifest.resumed_from.
    ctx.resume_dump_changed = False
    if old_manifest is not None:
        old_dump_sha = (old_manifest.get("source") or {}).get("dump_sha256")
        if old_dump_sha and old_dump_sha != dump_sha256:
            ctx.resume_dump_changed = True
            print(
                "WARNING: --resume against a DIFFERENT dump file "
                f"(old {old_dump_sha[:12]}..., new "
                f"{dump_sha256[:12]}...). Resume is id-based: rows whose "
                "values changed keep their old values, rows deleted "
                "from the new dump stay in the bundle. For a final "
                "export, re-export fresh from the new dump instead.",
                file=sys.stderr)
    ctx.resume_exported_fp = resume_exported_fp
    ctx.resume_quarantined_fp = resume_quarantined_fp
    # stat_users retention needs the dump's latest record_at (pass 1),
    # so the 7-day window is finalized here, before pass 2 filters.
    ctx.finalize_stat_users_cutoff()
    # Admin override: hash the password once (plaintext dropped
    # immediately) and check the override email for collisions.
    abort = _prepare_admin_override(opts, ctx)
    if abort is not None:
        return abort
    # Quarantine cascade (D-H4): prune quarantined parents from the
    # id sets before any child row is transformed/written.
    quarantine_cascade_pass(opts, ctx, resume_max_id)
    # Pass 2: transform + write.
    writer = BundleWriter(work_dir, opts.chunk_rows, resume_files)
    pass2_export(opts, ctx, writer, resume_max_id)
    writer.close()
    if old_manifest is not None:
        _record_resumed_orphan_orders(ctx, writer, resume_files.get("orders", []))
    # bundle.json (small reference tables).
    _write_private_file(
        work_dir / "bundle.json",
        json.dumps(writer.bundle_json, ensure_ascii=False, indent=2,
                   sort_keys=True) + "\n")
    # Settings counts (bundle.json kinds are counted in pass 2 only via
    # the writer; settings are tallied here).
    ctx.counts.setdefault("settings", {"source": 0, "exported": 0,
                                       "quarantined": 0, "dropped_retention": 0,
                                       "dropped_other": 0, "malformed": 0,
                                       "resumed": 0})
    ctx.counts["settings"]["exported"] = len(
        writer.bundle_json.get("settings", {}))
    for kind in BUNDLE_JSON_KINDS:
        if kind in ("settings", "settings_meta"):
            continue
        rows = writer.bundle_json.get(kind)
        n = len(rows) if isinstance(rows, list) else 0
        d = ctx.counts.setdefault(kind, {"source": 0, "exported": 0,
                                         "quarantined": 0,
                                         "dropped_retention": 0,
                                         "dropped_other": 0, "malformed": 0,
                                         "resumed": 0})
        d["exported"] = n
    manifest = build_manifest(opts, ctx, writer, dump_sha256, dump_bytes,
                              old_manifest, resume_max_id)
    _write_private_file(
        work_dir / "manifest.json",
        json.dumps(manifest, ensure_ascii=False, indent=2,
                   sort_keys=True) + "\n")
    report_doc = build_report(opts, ctx, writer, manifest)
    _write_private_file(
        work_dir / "report.json",
        json.dumps(report_doc, ensure_ascii=False, indent=2,
                   sort_keys=True) + "\n")
    # Self-check BEFORE archiving (D-M39): a bundle that fails its
    # own validation must not produce an upload artifact.
    ok, errors = validate_bundle(work_dir)
    if ok and work_dir != opts.out:
        # Atomic swap: move any previous bundle aside, move the new
        # one in, then delete the old. On failure the old bundle is
        # restored.
        trash = None
        try:
            if opts.out.is_symlink() or opts.out.exists():
                trash = Path(tempfile.mkdtemp(
                    dir=opts.out.parent,
                    prefix=f".{opts.out.name}.old-", suffix=".tmp"))
                trash.rmdir()
                os.replace(opts.out, trash)
            os.replace(work_dir, opts.out)
        except BaseException:
            if trash is not None and trash.exists() \
                    and not opts.out.exists():
                os.replace(trash, opts.out)
            raise
        if trash is not None:
            import shutil
            if trash.is_dir() and not trash.is_symlink():
                shutil.rmtree(trash, ignore_errors=True)
            elif trash.exists() or trash.is_symlink():
                trash.unlink(missing_ok=True)
    elif not ok and work_dir != opts.out:
        print(f"failed export kept for inspection at: {work_dir} "
              f"(previous bundle at {opts.out} untouched)",
              file=sys.stderr)
    archive_path = None
    if opts.archive and ok:
        archive_path = Path(str(opts.out) + ".tar.gz")
        # Allowlist only (manifest-listed files + sidecars): a stray
        # file in the bundle dir never reaches the upload artifact.
        _write_bundle_archive(opts.out, manifest, archive_path)
        # .sha256 sidecar in `sha256sum -c` format, so the operator can
        # verify the upload on the panel host before extracting.
        sidecar = Path(str(archive_path) + ".sha256")
        _write_private_file(
            sidecar,
            f"{_sha256_file(archive_path)}  {archive_path.name}\n")
    total_exported = sum(
        e.get("exported", 0) for e in manifest["kinds"].values())
    print(f"export done: {total_exported} records exported, "
          f"{manifest['quarantine']['count']} quarantined, "
          f"{len(manifest['files'])} files")
    print(f"bundle dir: {opts.out}")
    if archive_path is not None:
        print(f"upload artifact: {archive_path}")
        print(f"upload artifact checksum: {archive_path}.sha256")
    if not ok:
        print("SELF-CHECK FAILED:", file=sys.stderr)
        for e in errors:
            print(f"  - {e}", file=sys.stderr)
        return 1
    print("self-check: OK (hashes + counts verified)")
    if report.warnings:
        print(f"warnings: {len(report.warnings)} categories, "
              f"{sum(report.warnings.values())} rows -- see report.json")
    if manifest["quarantine"]["count"]:
        print(f"quarantine: {manifest['quarantine']['count']} rows -- "
              "review quarantine.*.jsonl before cutover")
    return 0


def cmd_validate(args) -> int:
    ok, errors = validate_bundle(args.bundle_dir)
    if ok:
        print(f"{args.bundle_dir}: VALID")
        return 0
    print(f"{args.bundle_dir}: INVALID", file=sys.stderr)
    for e in errors:
        print(f"  - {e}", file=sys.stderr)
    return 1


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="mysqldump -> rust-xboard migration bundle (v2)")
    p.add_argument("--validate", dest="bundle_dir", type=Path, default=None,
                   help="validate an existing bundle directory and exit")
    p.add_argument("--dump", type=Path, default=None,
                   help="mysqldump file of the original panel DB")
    p.add_argument("--out", type=Path, default=None,
                   help="output bundle directory")
    p.add_argument("--source-tz", default=DEFAULT_SOURCE_TZ,
                   help="time zone the dump's DATETIME/TIMESTAMP strings "
                        "were printed in (default: %(default)s)")
    p.add_argument("--chunk-rows", type=int, default=DEFAULT_CHUNK_ROWS,
                   help="rows per JSONL chunk file (default: %(default)s)")
    p.add_argument("--mail-log-days", type=int, default=None,
                   help="OVERRIDE the canonical rule (original never "
                        "deletes mail logs): keep mail logs newer than N "
                        "days (0 = all)")
    p.add_argument("--stat-days", type=int, default=None,
                   help="OVERRIDE the canonical rule: stat_servers keeps "
                        "the original 2-calendar-month rule; stat_users "
                        "keeps only the most recent 7 days of dump data "
                        "(user retention policy 2026-12-10). N keeps stat "
                        "rows newer than N days (0 = all); the stat_users "
                        "window is N days back from the dump's latest "
                        "record_at, stat_servers N days back from export "
                        "start")
    p.add_argument("--audit-log-days", type=int, default=None,
                   help="OVERRIDE the canonical rule (original deletes "
                        "audit logs older than 3 calendar months): keep "
                        "audit logs newer than N days (0 = all)")
    p.add_argument("--load-history-days", type=int,
                   default=None,
                   help="OVERRIDE the canonical rule (original keeps "
                        "~24h of load history): keep machine load history "
                        "newer than N days (0 = all)")
    p.add_argument("--resume", type=Path, default=None,
                   help="resume: append to an existing bundle directory "
                        "(in place; --out must be the same directory)")
    p.add_argument("--override-admin-email", default=None,
                   help="admin override: set the PRIMARY admin user's "
                        "email (lowest id with is_admin=1) to this value, "
                        "so the converted DB has a known admin login for "
                        "staging testing")
    p.add_argument("--override-admin-password", default=None,
                   help="admin override: set the PRIMARY admin user's "
                        "password to a bcrypt hash (cost 10) of this "
                        "value. Prefer the MIGRATE_ADMIN_PASSWORD "
                        "environment variable instead, so the password "
                        "never appears on a command line or in shell "
                        "history. The hash is $2b$10$...; the Rust panel "
                        "verifies $2a$/$2b$/$2y$ via bcrypt::verify "
                        "(password.rs).")
    p.add_argument("--override-admin-password-hash", default=None,
                   help="admin override: use this PRE-COMPUTED bcrypt "
                        "hash (cost 10, $2a$/$2b$/$2y$) verbatim as the "
                        "PRIMARY admin user's password, instead of "
                        "hashing a plaintext password. Prefer the "
                        "MIGRATE_ADMIN_PASSWORD_HASH environment variable "
                        "instead, so the hash never appears on a command "
                        "line. Use case: re-applying the admin "
                        "credentials from an earlier bundle (whose hash "
                        "was already checkpw-verified) on a re-export, "
                        "without re-entering the plaintext password. "
                        "Cannot be combined with "
                        "--override-admin-password / "
                        "MIGRATE_ADMIN_PASSWORD.")
    p.add_argument("--archive", dest="archive", action="store_true",
                   default=True,
                   help="also write <out>.tar.gz (default)")
    p.add_argument("--no-archive", dest="archive", action="store_false",
                   help="do not write the .tar.gz archive")
    return p


def main(argv=None) -> int:
    args = build_arg_parser().parse_args(argv)
    if args.bundle_dir is not None:
        return cmd_validate(args)
    if args.dump is None:
        print("error: --dump is required (or use --validate DIR)",
              file=sys.stderr)
        return 2
    if args.out is None:
        if args.resume is not None:
            args.out = args.resume
        else:
            print("error: --out is required", file=sys.stderr)
            return 2
    if args.chunk_rows < 1:
        print("error: --chunk-rows must be >= 1", file=sys.stderr)
        return 2
    for flag in ("mail_log_days", "stat_days", "audit_log_days",
                 "load_history_days"):
        value = getattr(args, flag)
        if value is not None and value < 0:
            print(f"error: --{flag.replace('_', '-')} must be >= 0 "
                  "(0 = keep all)", file=sys.stderr)
            return 2
    try:
        return cmd_export(args)
    except DumpError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())

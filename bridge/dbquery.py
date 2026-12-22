"""Read-only sqlite access to a single Hermes profile home's state.db.

Stdlib only — shared with the remote probe bootstrap. Every connection here
is opened ``mode=ro`` with ``PRAGMA query_only=ON``; this module never writes.
"""

import sqlite3
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List

from bridge.sanitize import flatten_content, strip_control_sequences, truncate, validate_identifier

# Bound for display metadata (title/cwd) kept in the cache/response — much
# smaller than the preview content bound, since these render as single-line
# labels, not message bodies.
_MAX_METADATA_CHARS = 500
_DB_READ_SECONDS = 5.0

MESSAGING_SOURCES = frozenset(
    {"discord", "telegram", "slack", "matrix", "mattermost", "whatsapp", "signal", "imessage", "line"}
)
CRON_SOURCE = "cron"
SUBAGENT_SOURCE = "subagent"

VALID_VIEWS = frozenset({"conversations", "messaging", "cron", "subagents", "all"})
MAX_QUERY_CHARS = 200

_OPTIONAL_SESSION_COLUMNS = (
    "pinned",
    "archived",
    "hidden",
    "cwd",
    "last_activity_at",
    "profile_name",
)

class DatabaseUnavailable(Exception):
    """Raised when state.db is missing, unreadable, or not a valid sqlite DB."""


@dataclass
class SessionQueryResult:
    rows: List[Dict[str, Any]] = field(default_factory=list)
    total_matching: int = 0
    has_more: bool = False


@dataclass
class PreviewResult:
    messages: List[Dict[str, Any]] = field(default_factory=list)
    truncated: bool = False


def _ro_uri(db_path):
    # Path.as_uri() percent-encodes '?'/'#'/spaces etc.; naive f-string
    # interpolation would let those characters change which sqlite URI
    # parameter they land in (or which file is actually opened).
    return Path(db_path).resolve().as_uri() + "?mode=ro"


def _connect_ro(db_path):
    conn = None
    try:
        deadline = time.monotonic() + _DB_READ_SECONDS
        conn = sqlite3.connect(_ro_uri(db_path), uri=True, timeout=2.0)
        conn.set_progress_handler(lambda: int(time.monotonic() >= deadline), 1000)
        if time.monotonic() >= deadline:
            raise sqlite3.OperationalError("read deadline exceeded")
        conn.execute("PRAGMA query_only = ON")
        conn.row_factory = sqlite3.Row
        # Force sqlite to actually touch the file now, not lazily on first query,
        # so a corrupt/missing DB fails here rather than mid-query.
        conn.execute("SELECT 1")
        return conn
    except sqlite3.Error as exc:
        if conn is not None:
            conn.close()
        raise DatabaseUnavailable(f"cannot open {db_path}: {exc}") from exc


def _table_columns(conn, table):
    try:
        rows = conn.execute(f"PRAGMA table_info({table})").fetchall()
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f"cannot inspect schema of {table}: {exc}") from exc
    return {row["name"] for row in rows}


def _select_columns(present):
    cols = ["id", "source", "title", "started_at", "message_count", "parent_session_id"]
    exprs = []
    for col in cols:
        exprs.append(col)
    for opt in _OPTIONAL_SESSION_COLUMNS:
        if opt in present:
            exprs.append(f'"{opt}"')
        else:
            default = "0" if opt in ("pinned", "archived", "hidden") else "NULL"
            exprs.append(f"{default} AS {opt}")
    return ", ".join(exprs)


def _display_text(value):
    """Render a nullable display field (title/cwd/source) as a safe,
    sanitized, bounded string — never None. The native frontend's
    SessionRow uses plain String/f64, not Option<...>; a null here would
    fail to deserialize. Owner identifiers (id/parent_session_id) are
    never passed through this — they stay exactly as stored, or None."""
    if value is None:
        return ""
    text = strip_control_sequences(str(value))
    return truncate(text, _MAX_METADATA_CHARS)


def _row_to_dict(row, present):
    last_active = row["last_activity_at"] if "last_activity_at" in present else None
    if last_active is None:
        last_active = row["started_at"]
    return {
        "id": row["id"],
        "source": _display_text(row["source"]) or "unknown",
        "title": _display_text(row["title"]),
        "cwd": _display_text(row["cwd"]),
        "started_at": float(row["started_at"]) if row["started_at"] is not None else 0.0,
        "last_active": float(last_active) if last_active is not None else 0.0,
        "message_count": row["message_count"] or 0,
        "parent_session_id": row["parent_session_id"],
        "pinned": bool(row["pinned"]),
        "archived": bool(row["archived"]),
        "hidden": bool(row["hidden"]),
    }


def query_sessions(db_path, view, limit, offset, query="", restore_id=None, include_archived=False, folders=None):
    """Query one profile home's sessions for *view*, windowed by limit/offset.

    Without a query, pinned matching rows are included outside the window.
    A title search scans all eligible rows before pagination, retaining
    view/visibility guards and omitting automatic pinned backfill.
    An explicit restore id adds at most one eligible metadata row outside
    that window without changing the matching count or pagination flag.
    *folders* is the profile's Desktop project catalogue (see
    bridge.projects.load_projects); None classifies without Desktop rules.
    """
    if view not in VALID_VIEWS:
        raise ValueError(f"unknown view: {view}")
    if not isinstance(query, str) or len(query) > MAX_QUERY_CHARS:
        raise ValueError(f"query must be a string of at most {MAX_QUERY_CHARS} characters")
    if restore_id is not None:
        validate_identifier(restore_id, "restore_id")
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    if type(limit) is not int or type(offset) is not int:
        raise ValueError("limit and offset must be integers")
    limit, offset = max(1, min(limit, 200)), max(0, min(offset, 1_000_000))
    conn = _connect_ro(db_path)
    try:
        from bridge.conversations import _conv_inventory
        conn.execute("BEGIN")
        rows, total, has_more = _conv_inventory(conn, view, limit, offset, query, restore_id, include_archived,
                                                folders)
        return SessionQueryResult(rows=rows, total_matching=total, has_more=has_more)
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f"cannot query sessions: {exc}") from exc
    finally:
        conn.close()


def read_session_row(db_path, session_id):
    """Fresh read-only fetch of exactly one session's public fields, or None.

    Used for mutation preflight/readback: callers must not trust CLI exit
    status alone, they must re-read the row to confirm it.
    """
    conn = _connect_ro(db_path)
    try:
        present = _table_columns(conn, "sessions")
        if not present:
            raise DatabaseUnavailable(f"{db_path} has no sessions table")
        select_cols = _select_columns(present)
        row = conn.execute(
            f"SELECT {select_cols} FROM sessions WHERE id = ?", (session_id,)
        ).fetchone()
        if row is None:
            return None
        return _row_to_dict(row, present)
    finally:
        conn.close()


def existing_session_ids(db_path, ids):
    """The subset of *ids* that still has a sessions row (archived included)."""
    conn = _connect_ro(db_path)
    try:
        if not _table_columns(conn, "sessions"):
            raise DatabaseUnavailable(f"{db_path} has no sessions table")
        present = set()
        ids = list(ids)
        for start in range(0, len(ids), 500):
            chunk = ids[start:start + 500]
            sql = "SELECT id FROM sessions WHERE id IN (" + ",".join("?" for _ in chunk) + ")"
            present.update(row[0] for row in conn.execute(sql, chunk))
        return present
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f"cannot check sessions: {exc}") from exc
    finally:
        conn.close()


def query_preview_messages(db_path, session_id, max_messages, max_chars, include_archived=False):
    """Latest <=8 display messages, with a <=4000-character total budget."""
    from bridge.conversations import _conv_index, _conv_resolve
    from bridge.history import _hist_projection, _hist_live_content
    validate_identifier(session_id, "id")
    if type(max_messages) is not int or type(max_chars) is not int:
        raise ValueError("preview bounds must be integers")
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    max_messages, max_chars = max(1, min(max_messages, 8)), max(1, min(max_chars, 4000))
    conn = _connect_ro(db_path)
    try:
        conn.execute("BEGIN")
        owner = _conv_resolve(_conv_index(conn), session_id, include_archived)
        rows, _ = _hist_projection(conn, owner["lineage_ids"])
        messages, truncated, remaining = [], False, max_chars
        for row in reversed(rows[-max_messages:]):
            if remaining <= 0:
                truncated = True
                break
            raw = conn.execute("SELECT content FROM messages WHERE session_id=? AND id=?",
                               (row["segment_id"], row["id"])).fetchone()[0]
            text = strip_control_sequences(flatten_content(_hist_live_content(raw, row)))
            truncated = truncated or len(text) > remaining
            messages.append({"role": row["role"], "content": text[:remaining], "timestamp": row["timestamp"]})
            remaining -= len(messages[-1]["content"])
        messages.reverse()
        return PreviewResult(messages=messages, truncated=truncated)
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f"cannot read preview: {exc}") from exc
    finally:
        conn.close()

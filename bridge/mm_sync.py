"""Mattermost names and thread state for source=mattermost sessions, read
from local mm-sync databases (SPEC "Approved Mattermost metadata from
mm-sync"; contract: mm-sync docs/SPEC.md, schema_version 1).

Local only and read-only: each database is opened ``mode=ro`` with
``query_only`` and read in one transaction per inventory. Rows carry the
session's Hermes ``chat_id``/``thread_id`` as an internal ``_mm_ref``; it is
always removed here, matched or not, so it never reaches the response.
"""

import os
import re
import sqlite3
import time
from pathlib import Path

from bridge.projects import _proj_label
from bridge.sanitize import strip_control_sequences, truncate

SCHEMA_VERSION = 1
STALE_AFTER_MS = 5 * 60 * 1000
BATCH = 2000
ROOT_TITLE_CHARS = 80
NAME_CHARS = 200
BUSY_TIMEOUT_SECONDS = 1.0
DEFAULT_DEADLINE_SECONDS = 5.0
_MM_ID = re.compile(r"[a-z0-9]{26}")
_PROJECT_PREFIX = "chan:mattermost:"


class _Unavailable(Exception):
    """A database that cannot be used for this inventory; message is safe."""


def unavailable_status():
    return {"available": False, "stale": False, "synced_at": None, "error": None}


def _ref(row):
    ref = row.pop("_mm_ref", None)
    if not isinstance(ref, dict):
        return None
    chat_id, thread_id = ref.get("chat_id"), ref.get("thread_id")
    if not isinstance(chat_id, str) or not _MM_ID.fullmatch(chat_id):
        return None
    if not (isinstance(thread_id, str) and _MM_ID.fullmatch(thread_id)):
        thread_id = None
    return chat_id, thread_id


def _text(value, limit=NAME_CHARS):
    text = truncate(strip_control_sequences(value if isinstance(value, str) else ""), limit).strip()
    return text or None


def _seconds(ms):
    return ms / 1000 if isinstance(ms, int) and ms > 0 else None


def _batches(ids):
    ids = sorted(ids)
    for i in range(0, len(ids), BATCH):
        yield ids[i:i + BATCH]


def _select(conn, sql, ids):
    """Run ``sql`` (with one ``{ids}`` placeholder list) over ``ids`` in batches."""
    out = []
    for chunk in _batches(ids):
        out.extend(conn.execute(sql.format(ids=",".join("?" for _ in chunk)), chunk).fetchall())
    return out


def _connect(path, deadline):
    if not os.path.isfile(path):
        raise _Unavailable(f"mm-sync database not found: {path}")
    conn = None
    try:
        conn = sqlite3.connect(Path(path).as_uri() + "?mode=ro", uri=True, timeout=BUSY_TIMEOUT_SECONDS)
        conn.set_progress_handler(lambda: int(time.monotonic() >= deadline), 1000)
        conn.execute("PRAGMA query_only = 1")
        return conn
    except sqlite3.Error as exc:
        if conn is not None:
            conn.close()
        raise _Unavailable(f"cannot open mm-sync database {path}: {exc}") from exc


def _read_one(path, chat_ids, thread_ids, now_ms, deadline):
    """Everything one database knows about the references, in one snapshot."""
    if time.monotonic() >= deadline:
        raise _Unavailable(f"mm-sync database {path}: out of time, skipped")
    conn = _connect(path, deadline)
    try:
        conn.execute("BEGIN")
        version = conn.execute("SELECT version FROM schema_version").fetchall()
        if [tuple(v) for v in version] != [(SCHEMA_VERSION,)]:
            raise _Unavailable(f"mm-sync database {path}: unsupported schema version")
        # last_heartbeat_at (websocket pongs, ~30 s) is additive: a daemon
        # older than it lacks the column, which then counts as 0.
        has_heartbeat = any(r[1] == "last_heartbeat_at"
                            for r in conn.execute("PRAGMA table_info(sync_state)").fetchall())
        heartbeat_col = "last_heartbeat_at" if has_heartbeat else "0"
        state = conn.execute(f"SELECT connected, last_event_at, {heartbeat_col} FROM sync_state WHERE id = 1"
                             ).fetchone()
        if state is None or not state[1]:
            raise _Unavailable(f"mm-sync database {path}: not synced yet")
        connected, last_event_at, last_heartbeat_at = state
        last_alive_at = max(last_event_at, last_heartbeat_at or 0)
        channels = {r[0]: r for r in _select(
            conn, "SELECT id, team_id, type, name, display_name, dm_user_id, delete_at, last_post_at "
                  "FROM channels WHERE id IN ({ids})", chat_ids)}
        team_ids = {r[1] for r in channels.values() if r[1]}
        teams = {r[0]: r for r in _select(conn, "SELECT id, display_name, delete_at FROM teams WHERE id IN ({ids})",
                                          team_ids)}
        user_ids = {r[5] for r in channels.values() if r[2] == "D" and r[5]}
        users = {r[0]: r for r in _select(
            conn, "SELECT id, username, nickname, first_name, last_name FROM users WHERE id IN ({ids})", user_ids)}
        roots = {r[0]: r for r in _select(
            conn, "SELECT id, channel_id, message, delete_at, create_at FROM posts "
                  "WHERE root_id IS NULL AND id IN ({ids})", thread_ids)}
        replies = dict(_select(
            conn, "SELECT root_id, MAX(create_at) FROM posts WHERE delete_at = 0 AND root_id IN ({ids}) "
                  "GROUP BY root_id", roots))
        threads = {r[0]: r for r in _select(
            conn, "SELECT root_id, is_following, unread_replies, unread_mentions FROM threads "
                  "WHERE root_id IN ({ids})", roots)}
        conn.execute("COMMIT")
    except sqlite3.Error as exc:
        if time.monotonic() >= deadline:
            raise _Unavailable(f"mm-sync database {path}: out of time, skipped") from exc
        raise _Unavailable(f"cannot read mm-sync database {path}: {exc}") from exc
    finally:
        conn.close()
    stale = not connected or now_ms - last_alive_at > STALE_AFTER_MS
    return {"channels": channels, "teams": teams, "users": users, "roots": roots, "replies": replies,
            "threads": threads, "stale": stale, "synced_at": last_alive_at / 1000}


def _person(user):
    if user is None:
        return None
    _, username, nickname, first, last = user
    full = " ".join(p for p in (first, last) if p)
    return _text(full) or _text(nickname) or _text(username)


def _mm_fields(data, chat_id, thread_id, include_root_title):
    _, team_id, ctype, name, display_name, dm_user_id, ch_deleted, last_post_at = data["channels"][chat_id]
    root = data["roots"].get(thread_id) if thread_id else None
    if root is not None and root[1] != chat_id:
        root = None
    deleted = bool(ch_deleted) or bool(root is not None and root[3])
    team = data["teams"].get(team_id) if team_id else None
    if ctype == "D":
        channel = _person(data["users"].get(dm_user_id))
    else:
        channel = _text(display_name) or _text(name)
    mm = {
        "team": None if deleted or team is None or team[2] else _text(team[1]),
        "channel": None if deleted else channel,
        "channel_type": ctype if ctype in ("O", "P", "D", "G") else None,
        "thread_root_id": root[0] if root is not None else None,
        "root_title": None,
        "last_mm_activity_at": None,
        "following": None,
        "unread_replies": None,
        "unread_mentions": None,
        "deleted": deleted,
    }
    if root is None:
        mm["last_mm_activity_at"] = _seconds(last_post_at)
        return mm
    latest = max(t for t in (root[4], data["replies"].get(root[0])) if isinstance(t, int))
    mm["last_mm_activity_at"] = _seconds(latest)
    if include_root_title and not deleted:
        lines = (" ".join(strip_control_sequences(line).split()) for line in (root[2] or "").splitlines())
        mm["root_title"] = _text(next((line for line in lines if line), ""), ROOT_TITLE_CHARS)
    thread = data["threads"].get(root[0])
    if thread is not None:
        following = bool(thread[1])
        mm["following"] = following
        if following:
            mm["unread_replies"] = thread[2]
            mm["unread_mentions"] = thread[3]
    return mm


def enrich_sessions(sessions, db_paths, now_ms=None, include_root_title=True, force_stale=False,
                    deadline_seconds=DEFAULT_DEADLINE_SECONDS):
    """Add ``mm`` to matching sessions in place and return the ``mm_sync`` status.

    Databases are tried in order and the first that has the session's
    channel answers for it. A database that fails is reported in ``error``
    and skipped; it never fails the inventory.
    """
    refs = {}
    for row in sessions:
        ref = _ref(row)
        if ref is not None:
            refs[id(row)] = ref
    if not db_paths:
        return unavailable_status()
    now_ms = int(time.time() * 1000) if now_ms is None else now_ms
    deadline = time.monotonic() + max(0.0, deadline_seconds)
    chat_ids = {c for c, _ in refs.values()}
    thread_ids = {t for _, t in refs.values() if t}
    errors, usable = [], []
    for path in db_paths:
        try:
            usable.append(_read_one(path, chat_ids, thread_ids, now_ms, deadline))
        except _Unavailable as exc:
            errors.append(str(exc))
    for row in sessions:
        ref = refs.get(id(row))
        if ref is None:
            continue
        chat_id, thread_id = ref
        data = next((d for d in usable if chat_id in d["channels"]), None)
        if data is None:
            continue
        mm = _mm_fields(data, chat_id, thread_id, include_root_title)
        row["mm"] = mm
        if row.get("project_key") == _PROJECT_PREFIX + chat_id and mm["channel"]:
            row["project_label"] = _proj_label(mm["channel"])
    return {
        "available": bool(usable),
        "stale": bool(usable) and (force_stale or any(d["stale"] for d in usable)),
        "synced_at": min(d["synced_at"] for d in usable) if usable else None,
        "error": "; ".join(errors) or None,
    }

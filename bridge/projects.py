"""Session -> project classification shared byte-for-byte with hsm.

Stdlib only and Python 3.8 compatible: this source is bundled into the
remote probe bootstrap, so module-level names carry a ``project``/``_proj``
prefix to stay distinct inside the single concatenated script.

The Desktop catalogue is the profile's own ``projects.db``. It is opened
read-only (``mode=ro``, then ``immutable=1``); a missing file means "no
Desktop projects", while an unreadable one is reported as a warning so the
caller can keep classifying by the remaining rules without claiming that
the catalogue was empty.
"""

import json
import os
import re
import sqlite3
from pathlib import Path

from bridge.sanitize import strip_control_sequences, truncate

PROJECTS_DB_NAME = "projects.db"
_PROJ_LABEL_CHARS = 200
_PROJ_READ_TIMEOUT = 2.0
# Same join as Hermes projects_db.project_for_path. Row order is not relied
# on: equal-length folders are decided by project id in _proj_desktop.
_PROJ_FOLDERS_SQL = (
    "SELECT pf.project_id AS pid, pf.path AS folder, p.name AS name "
    "FROM project_folders pf JOIN projects p ON p.id = pf.project_id"
)
_PROJ_ACTIVE_FILTER = " WHERE p.archived = 0"
_PROJ_CRON_DELIVERY = re.compile(r"^\[Cron delivery: ([^\]]+)\]")


def _proj_connect(path):
    base = Path(path).resolve().as_uri()
    errors = []
    for suffix in ("?mode=ro", "?immutable=1"):
        conn = None
        try:
            conn = sqlite3.connect(base + suffix, uri=True, timeout=_PROJ_READ_TIMEOUT)
            conn.execute("PRAGMA query_only = ON")
            conn.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchall()
            return conn
        except sqlite3.Error as exc:
            if conn is not None:
                conn.close()
            errors.append(str(exc))
    raise sqlite3.OperationalError("; ".join(errors))


def load_projects(home):
    """Return ``(folders, warning)`` for one profile home.

    ``folders`` is a list of ``(folder_path, project_id, project_name)`` for
    non-archived projects. ``warning`` is None on success or when the file
    simply does not exist; otherwise a short, credential-free description.
    """
    path = os.path.join(home, PROJECTS_DB_NAME)
    if not os.path.exists(path):
        return [], None
    try:
        conn = _proj_connect(path)
    except sqlite3.Error as exc:
        return [], "cannot open {}: {}".format(path, exc)
    try:
        columns = {row[1] for row in conn.execute("PRAGMA table_info(projects)")}
        sql = _PROJ_FOLDERS_SQL + (_PROJ_ACTIVE_FILTER if "archived" in columns else "")
        rows = conn.execute(sql).fetchall()
    except sqlite3.Error as exc:
        return [], "cannot read {}: {}".format(path, exc)
    finally:
        conn.close()
    folders = []
    for pid, folder, name in rows:
        if isinstance(pid, str) and isinstance(folder, str) and folder:
            folders.append((folder, pid, name if isinstance(name, str) else ""))
    return folders, None


def _proj_label(value):
    return truncate(strip_control_sequences(value), _PROJ_LABEL_CHARS)


def _proj_text(session, name):
    value = session.get(name)
    return value if isinstance(value, str) and value else None


def _proj_origin_chat_name(session):
    raw = session.get("origin_json")
    if not isinstance(raw, str):
        return None
    try:
        origin = json.loads(raw)
    except ValueError:
        return None
    if not isinstance(origin, dict):
        return None
    name = origin.get("chat_name")
    return name if isinstance(name, str) and name else None


def _proj_desktop(cwd, folders):
    owners = []
    for folder, pid, name in folders:
        stem = folder.rstrip("/")
        # The stem equality also accepts a stored trailing-slash folder
        # for the exact cwd (shared case "exact folder with trailing slash").
        if cwd == folder or cwd == stem or cwd.startswith(stem + "/"):
            owners.append((folder, pid, name))
    if not owners:
        return None
    # Longest raw folder wins; equal lengths go to the smaller project id so
    # the result never depends on SQLite row order (same key as hsm).
    folder, pid, name = min(owners, key=lambda o: (-len(o[0]), o[1]))
    return pid, name, folder


def classify_project(session, folders):
    """Return ``(project_key, project_label)`` for one session mapping.

    The key is a comparison token and is never normalized; only the label is
    made display-safe. Hosts and profiles are not part of the key.
    """
    return classify_project_sub(session, folders)[:2]


def _proj_desktop_sub(session, cwd, folder):
    stem = folder.rstrip("/")
    repo = _proj_text(session, "git_repo_root")
    if repo is not None:
        if repo.rstrip("/") == stem:
            return "", ""
        tail = repo.rstrip("/").rsplit("/", 1)[-1] or repo
        return "repo:" + repo, _proj_label(tail)
    if cwd.startswith(stem + "/"):
        child = cwd[len(stem) + 1:].split("/", 1)[0]
        return "dir:" + stem + "/" + child, _proj_label(child)
    return "", ""


def project_message_text(content):
    """Plain text of one stored message body for ``first_user_message``."""
    if not isinstance(content, str):
        return ""
    if not content.startswith("\x00json:"):
        return content
    try:
        payload = json.loads(content[6:])
    except ValueError:
        return content
    if isinstance(payload, str):
        return payload
    if isinstance(payload, list):
        parts = [item if isinstance(item, str) else item.get("text")
                 for item in payload if isinstance(item, (str, dict))]
        return " ".join(part for part in parts if isinstance(part, str))
    return ""


def project_thread_sub(message, chat_id):
    """``(sub_key, sub_label)`` of a nameless Discord thread (shared rule v2).

    Threads started by replying to a cron delivery group by that job.
    """
    text = " ".join(message.split()) if isinstance(message, str) else ""
    cron = _PROJ_CRON_DELIVERY.match(text)
    if cron:
        job = cron.group(1).strip()
        return "cron:" + job, _proj_label(job)
    if not text:
        return "thread:" + chat_id, chat_id[:8]
    return "thread:" + chat_id, _proj_label(text[:24] + "\u2026" if len(text) > 24 else text)


def classify_project_sub(session, folders):
    """Return ``(project_key, project_label, sub_key, sub_label)``.

    The sub level never changes the project key; ``""`` means the session sits
    directly under its project. A nameless Discord thread's label comes from
    the optional ``first_user_message`` input, which the caller reads only for
    that bucket.
    """
    source = session.get("source")
    source = source if isinstance(source, str) else ""
    cwd = _proj_text(session, "cwd")
    if cwd is not None:
        hit = _proj_desktop(cwd, folders)
        if hit is not None:
            return ("desktop:" + hit[0], _proj_label(hit[1])) + _proj_desktop_sub(session, cwd, hit[2])
    key, label = _proj_rest(session, source)
    if key == "chan:discord:":
        chat_id = _proj_text(session, "chat_id")
        return (key, label) + project_thread_sub(session.get("first_user_message"), chat_id)
    return key, label, "", ""


def _proj_rest(session, source):
    repo = _proj_text(session, "git_repo_root")
    if repo is not None:
        tail = repo.rstrip("/").rsplit("/", 1)[-1] or repo
        return "repo:" + repo, _proj_label(tail)
    chat_id = _proj_text(session, "chat_id")
    if source == "mattermost" and chat_id is not None:
        label = _proj_origin_chat_name(session) or chat_id[:8]
        return "chan:mattermost:" + chat_id, _proj_label(label)
    if source == "discord":
        name = _proj_text(session, "display_name") or _proj_origin_chat_name(session)
        if name is not None:
            parts = name.split(" / ")
            channel = " / ".join(parts[:2]) if len(parts) >= 2 else parts[0]
            return "chan:discord:" + channel, _proj_label(channel)
        if chat_id is not None:
            # One shared bucket instead of dozens of single-thread rows.
            return "chan:discord:", "Discord (名前なし)"
    if source == "cron":
        title = _proj_text(session, "title")
        if title is None:
            return "cron:", "cron"
        job = title.rsplit(" · ", 1)[0] if " · " in title else title
        return "cron:" + job, _proj_label(job)
    return "none:" + source, _proj_label("(未分類) " + source)

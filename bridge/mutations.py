"""Verified mutations via the existing ``hermes sessions`` CLI.

Never writes to state.db directly. Every call: preflight the exact
profile/session identity against a read-only query, invoke the CLI with a
fixed argv (``--`` before any identifier/title so CLI-looking input is
never mistaken for a flag), then re-read the row fresh and fail closed on
any mismatch or nonzero exit.
"""

import os
import re

from bridge import scoped_cli, transport
from bridge.dbquery import read_session_row
from bridge.homes import discover_profile_homes
from bridge.sanitize import validate_identifier

MAX_TITLE_LENGTH = 240
_DEFAULT_TIMEOUT_SECONDS = 30

# Terminal controls (C0 + DEL + C1) are rejected outright, not stripped —
# titles are single-line display metadata, never a place to smuggle escape
# sequences into a cached/rendered value. Quotes, $, backticks, and all
# other printable Unicode (including Japanese) stay intact.
_CONTROL_CHAR_RE = re.compile(r"[\x00-\x1f\x7f-\x9f]")


class InvalidTarget(Exception):
    """Profile or session id does not exist; never auto-created or normalized."""


class MutationFailed(Exception):
    """The hermes CLI exited nonzero."""


class ReadbackMismatch(Exception):
    """CLI reported success but a fresh read-only read disagrees."""


def _validate_title(title):
    if not title or not title.strip():
        raise ValueError("title must not be empty")
    if len(title) > MAX_TITLE_LENGTH:
        raise ValueError(f"title must be at most {MAX_TITLE_LENGTH} characters")
    if _CONTROL_CHAR_RE.search(title):
        raise ValueError("title must not contain terminal control characters")


def _resolve_db_path(root, profile):
    validate_identifier(profile, "profile")
    if profile.startswith(("-", ".")) or "/" in profile or "\\" in profile:
        raise ValueError("invalid profile")
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise InvalidTarget(f"no such profile home: {profile!r}")
    return os.path.join(homes[profile], "state.db")


def _preflight(root, profile, session_id):
    validate_identifier(session_id, "id")
    db_path = _resolve_db_path(root, profile)
    if read_session_row(db_path, session_id) is None:
        raise InvalidTarget(f"no such session: {session_id!r} in profile {profile!r}")
    return db_path


def pin_session(root, profile, session_id, pinned, hermes_executable="hermes", timeout=_DEFAULT_TIMEOUT_SECONDS):
    if type(pinned) is not bool:
        raise ValueError("pin requires a boolean")
    db_path = _preflight(root, profile, session_id)
    try:
        scoped_cli.pin_local(root, profile, session_id, pinned, hermes_executable, timeout)
    except (scoped_cli.ScopedCliFailed, scoped_cli.operations.OperationFailed, ValueError) as exc:
        raise MutationFailed("pin did not complete; selected metadata may have committed; refresh (r)") from exc

    row = read_session_row(db_path, session_id)
    if row is None or bool(row["pinned"]) != pinned:
        raise ReadbackMismatch(f"pinned state did not update for {session_id!r}")
    return {"pinned": pinned}


def rename_session(root, profile, session_id, title, hermes_executable="hermes", timeout=_DEFAULT_TIMEOUT_SECONDS):
    _validate_title(title)

    db_path = _preflight(root, profile, session_id)
    try:
        target = scoped_cli.rename_local(root, profile, session_id, title, hermes_executable, timeout)
    except (scoped_cli.ScopedCliFailed, scoped_cli.operations.OperationFailed, ValueError) as exc:
        raise MutationFailed("managed sessions CLI rejected the rename") from exc

    row = read_session_row(db_path, target)
    if row is None or row["title"] != title:
        raise ReadbackMismatch(f"title did not update for {session_id!r}")
    return {"title": title}


def _remote_row_probe(connection, alias, root, profile, session_id, timeout):
    validate_identifier(connection.get("id"), "connection_id")
    validate_identifier(profile, "profile")
    validate_identifier(session_id, "id")
    if profile.startswith(("-", ".")) or "/" in profile or "\\" in profile:
        raise ValueError("invalid profile")
    argv = transport.build_ssh_argv(connection, alias, timeout)
    payload = {"op": "session_row_probe", "root": root, "profile": profile, "id": session_id}
    resp = transport.run_probe_over_ssh(argv, payload, timeout)
    if not resp.get("ok", False):
        raise InvalidTarget(resp.get("error", "remote preflight failed"))
    return resp


def _remote_preflight(connection, alias, root, profile, session_id, timeout):
    resp = _remote_row_probe(connection, alias, root, profile, session_id, timeout)
    if not resp.get("exists"):
        raise InvalidTarget(f"no such session: {session_id!r} in profile {profile!r}")


def pin_session_over_ssh(
    connection, alias, root, profile, session_id, pinned, timeout=_DEFAULT_TIMEOUT_SECONDS, hermes_executable="hermes"
):
    if type(pinned) is not bool:
        raise ValueError("pin requires a boolean")
    _remote_preflight(connection, alias, root, profile, session_id, timeout)
    try:
        scoped_cli.pin_over_ssh(connection, alias, root, profile, session_id, pinned, hermes_executable, timeout)
    except (scoped_cli.ScopedCliFailed, scoped_cli.operations.OperationFailed, ValueError) as exc:
        raise MutationFailed("remote pin did not complete; selected metadata may have committed; refresh (r)") from exc

    resp = _remote_row_probe(connection, alias, root, profile, session_id, timeout)
    row = resp.get("row")
    if row is None or bool(row["pinned"]) != pinned:
        raise ReadbackMismatch(f"pinned state did not update for {session_id!r}")
    return {"pinned": pinned}


def rename_session_over_ssh(
    connection, alias, root, profile, session_id, title, timeout=_DEFAULT_TIMEOUT_SECONDS, hermes_executable="hermes"
):
    _validate_title(title)

    _remote_preflight(connection, alias, root, profile, session_id, timeout)
    try:
        target = scoped_cli.rename_over_ssh(connection, alias, root, profile, session_id, title, hermes_executable, timeout)
    except (scoped_cli.ScopedCliFailed, scoped_cli.operations.OperationFailed, ValueError) as exc:
        raise MutationFailed("remote managed sessions CLI rejected the rename") from exc

    resp = _remote_row_probe(connection, alias, root, profile, target, timeout)
    row = resp.get("row")
    if row is None or row["title"] != title:
        raise ReadbackMismatch(f"title did not update for {session_id!r}")
    return {"title": title}

"""Remote-safe stdlib probe: discovers profile homes under a root and runs
read-only inventory/preview queries against their state.db files.

Runnable two ways:
  - imported in-process for the local connection (bridge/transport.py calls
    collect_inventory/collect_preview directly, no subprocess);
  - as the body of a ``python3 -c <source>`` remote command over SSH, reading
    one JSON request from stdin and writing one JSON response to stdout
    (bridge/transport.py builds that bundled source; see build_bootstrap_source).

Only stdlib imports are allowed anywhere in this module.
"""

import json
import os
import re
import sys

if __package__ in (None, ""):
    sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

from bridge.dbquery import (
    DatabaseUnavailable,
    MAX_QUERY_CHARS,
    existing_session_ids,
    query_preview_messages,
    query_sessions,
    read_session_row,
)
from bridge.homes import discover_profile_homes, is_hermes_home
from bridge.projects import load_projects
from bridge.sanitize import validate_identifier

DEFAULT_MAX_MESSAGES = 8
DEFAULT_MAX_CHARS = 4000


def _row_public_fields(row):
    return dict(row)


def collect_inventory(root, view, limit, offset, query="", restore_profile=None, restore_id=None, include_archived=False,
                      known_ids=None, identity=False):
    """Discover every profile home under *root* and query each for *view*.

    A *root* that is not a real Hermes home is a host-level error (not a
    fake empty success). A single profile's corrupt/unreadable DB is
    reported as that profile's own error without blocking its siblings.

    *root* is expanded with ``os.path.expanduser`` HERE, inside this
    process: when this module runs as the body of a remote ``python3 -c``
    bootstrap, this is the remote host's own HOME, never the local one.
    """
    validate_identifier(root, "root")
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    known_ids = _validate_known_ids(known_ids)
    if not isinstance(query, str) or len(query) > MAX_QUERY_CHARS:
        raise ValueError(f"query must be a string of at most {MAX_QUERY_CHARS} characters")
    if restore_profile is not None or restore_id is not None:
        validate_identifier(restore_profile, "restore_profile")
        validate_identifier(restore_id, "restore_id")
    if query or restore_id is not None:
        # The remote probe can also be called directly, bypassing main.py's
        # request clamps. Keep search/restore result windows bounded there too.
        if type(limit) is not int or type(offset) is not int:
            raise ValueError("limit and offset must be integers")
        limit = max(1, min(limit, 200))
        offset = max(0, min(offset, 1_000_000))
    root = os.path.expanduser(root)
    if not is_hermes_home(root):
        return {"profiles": {}, "error": f"not a Hermes home: {root}"}
    homes = discover_profile_homes(root)
    profiles = {}
    for name, home_path in homes.items():
        db_path = os.path.join(home_path, "state.db")
        folders, projects_warning = load_projects(home_path)
        try:
            result = query_sessions(
                db_path, view=view, limit=limit, offset=offset, query=query,
                restore_id=restore_id if name == restore_profile else None, include_archived=include_archived,
                folders=folders,
            )
        except DatabaseUnavailable as exc:
            profiles[name] = {"error": str(exc)}
            continue
        profiles[name] = {
            "rows": [_row_public_fields(r) for r in result.rows],
            "total_matching": result.total_matching,
            "has_more": result.has_more,
        }
        if known_ids.get(name):
            try:
                present = existing_session_ids(db_path, known_ids[name])
            except DatabaseUnavailable:
                present = None  # unknown is never "deleted"
            if present is not None:
                profiles[name]["missing_ids"] = [sid for sid in known_ids[name] if sid not in present]
        if projects_warning is not None:
            # Not "error": that key means the profile's sessions failed and
            # would swap these fresh rows for stale cached ones.
            profiles[name]["projects_warning"] = projects_warning
    result = {"profiles": profiles, "hermes_version": hermes_version(root)}
    if identity:
        result["identity"] = host_identity(root)
    return result


_VERSION_RE = re.compile(r"^[0-9A-Za-z][0-9A-Za-z.+-]{0,39}$")
_STAMP_MAX_BYTES = 64 * 1024


def hermes_version(root):
    """The installed Hermes version from ``<root>/hermes-agent/install-stamp.json``
    (displayVersion, else baseVersion), or None. Read-only, bounded; an odd
    value is rejected, never cleaned up."""
    path = os.path.join(root, "hermes-agent", "install-stamp.json")
    try:
        with open(path, "rb") as handle:
            data = json.loads(handle.read(_STAMP_MAX_BYTES + 1)[:_STAMP_MAX_BYTES].decode("utf-8-sig"))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    for key in ("displayVersion", "baseVersion"):
        value = data.get(key)
        if isinstance(value, str) and value:
            return value if _VERSION_RE.match(value) else None
    return None


def collect_preview(root, profile, session_id, max_messages=DEFAULT_MAX_MESSAGES, max_chars=DEFAULT_MAX_CHARS, include_archived=False):
    """Bounded latest messages for exactly (*profile*, *session_id*) under *root*."""
    validate_identifier(root, "root")
    validate_identifier(profile, "profile")
    validate_identifier(session_id, "id")
    root = os.path.expanduser(root)
    max_messages = max(1, min(int(max_messages), DEFAULT_MAX_MESSAGES))
    max_chars = max(1, min(int(max_chars), DEFAULT_MAX_CHARS))
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise ValueError(f"no such profile home: {profile}")
    db_path = os.path.join(homes[profile], "state.db")
    result = query_preview_messages(db_path, session_id, max_messages=max_messages, max_chars=max_chars,
                                    include_archived=include_archived)
    return {"messages": result.messages, "truncated": result.truncated}


# Public host keys: boot-independent and per machine, read only when there is
# no machine-id (macOS); only their hash leaves the host.
_HOST_KEY_GLOBS = ("/etc/ssh/ssh_host_*_key.pub", "/etc/ssh_host_*_key.pub")


def _host_key_hash():
    import glob
    import hashlib
    keys = []
    for pattern in _HOST_KEY_GLOBS:
        for path in sorted(glob.glob(pattern)):
            try:
                with open(path, "rb") as f:
                    parts = f.read(16384).split()
            except OSError:
                continue
            if len(parts) >= 2:
                keys.append(parts[0] + b" " + parts[1])
    if not keys:
        return None
    return hashlib.sha256(b"\n".join(sorted(set(keys)))).hexdigest()[:32]


def host_identity(root):
    """Which machine and Hermes home answered, so a re-pointed SSH alias can
    never serve another machine's cached transcript rows. The machine id is
    hashed; it is an identity check, not data to display."""
    import hashlib
    import platform
    machine = None
    for path in ("/etc/machine-id", "/var/lib/dbus/machine-id"):
        try:
            with open(path, "rb") as f:
                raw = f.read(256).strip()
        except OSError:
            continue
        if raw:
            machine = hashlib.sha256(raw).hexdigest()[:16]
            break
    identity = {"host": platform.node(), "machine": machine, "root": os.path.realpath(os.path.expanduser(root))}
    if machine is None:
        identity["hostkey"] = _host_key_hash()
    return identity


def collect_reader(root, profile, id, before=None, around=None, limit=40, max_chars=16000, include_archived=False,
                   after=None, before_anchor=None, digests=False, identity=False, range_from=None):
    """Page an exact profile/logical owner; cursors never cross profile homes."""
    from bridge.history import query_reader
    validate_identifier(root, "root")
    validate_identifier(profile, "profile")
    validate_identifier(id, "id")
    if type(identity) is not bool:
        raise ValueError("identity must be a boolean")
    homes = discover_profile_homes(os.path.expanduser(root))
    if profile not in homes:
        raise ValueError(f"no such profile home: {profile}")
    result = query_reader(os.path.join(homes[profile], "state.db"), id, before=before, around=around,
                          limit=limit, max_chars=max_chars, include_archived=include_archived,
                          after=after, before_anchor=before_anchor, digests=digests, range_from=range_from)
    if identity:
        result["identity"] = host_identity(root)
    return result


MAX_KNOWN_IDS = 1000


def _validate_known_ids(known_ids):
    if known_ids is None:
        return {}
    if not isinstance(known_ids, dict):
        raise ValueError("known_ids must map profile -> ids")
    for profile, ids in known_ids.items():
        validate_identifier(profile, "profile")
        if not isinstance(ids, list) or len(ids) > MAX_KNOWN_IDS:
            raise ValueError(f"known_ids must be lists of at most {MAX_KNOWN_IDS} ids")
        for value in ids:
            validate_identifier(value, "id")
    return known_ids


def collect_search(root, query, view, limit=40, offset=0, include_archived=False):
    """Existing-FTS body search per profile, never cached or indexed here."""
    from bridge.history import query_body_search
    from bridge.dbquery import VALID_VIEWS
    validate_identifier(root, "root")
    if view not in VALID_VIEWS:
        raise ValueError(f"unknown view: {view}")
    if not isinstance(query, str) or not query.strip() or len(query) > MAX_QUERY_CHARS:
        raise ValueError(f"query must be nonempty and at most {MAX_QUERY_CHARS} characters")
    if type(limit) is not int or type(offset) is not int:
        raise ValueError("limit and offset must be integers")
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    limit, offset = max(1, min(limit, 200)), max(0, min(offset, 1_000_000))
    root = os.path.expanduser(root)
    if not is_hermes_home(root):
        return {"profiles": {}, "error": f"not a Hermes home: {root}"}
    profiles = {}
    for profile, home in discover_profile_homes(root).items():
        try:
            folders, _ = load_projects(home)
            result = query_body_search(os.path.join(home, "state.db"), query, view, limit, offset, include_archived,
                                       folders=folders)
            for hit in result["hits"]:
                hit["profile"] = profile
            profiles[profile] = result
        except DatabaseUnavailable as exc:
            profiles[profile] = {"error": str(exc)}
    return {"profiles": profiles}


def probe_session_row(root, profile, session_id):
    """Fresh read-only row for exactly (*profile*, *session_id*) under *root*.

    Used remotely for mutation preflight/readback over SSH. ``exists=False``
    (not an error) when the session simply isn't there yet.
    """
    validate_identifier(root, "root")
    validate_identifier(profile, "profile")
    validate_identifier(session_id, "id")
    root = os.path.expanduser(root)
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise ValueError(f"no such profile home: {profile}")
    db_path = os.path.join(homes[profile], "state.db")
    row = read_session_row(db_path, session_id)
    return {"exists": row is not None, "row": row}


def _handle_request(req):
    op = req.get("op")
    if op == "inventory_probe":
        return {"ok": True, **collect_inventory(
            req["root"], req["view"], req["limit"], req["offset"], req.get("query", ""),
            restore_profile=req.get("restore_profile"), restore_id=req.get("restore_id"),
            include_archived=req.get("include_archived", False),
            known_ids=req.get("known_ids"), identity=req.get("identity", False) is True,
        )}
    if op == "preview_probe":
        return {
            "ok": True,
            **collect_preview(
                req["root"],
                req["profile"],
                req["id"],
                req.get("max_messages", DEFAULT_MAX_MESSAGES),
                req.get("max_chars", DEFAULT_MAX_CHARS),
                include_archived=req.get("include_archived", False),
            ),
        }
    if op == "reader_probe":
        return {"ok": True, **collect_reader(
            req["root"], req["profile"], req["id"], before=req.get("before"), around=req.get("around"),
            limit=req.get("limit", 40), max_chars=req.get("max_chars", 16000),
            include_archived=req.get("include_archived", False),
            after=req.get("after"), before_anchor=req.get("before_anchor"),
            digests=req.get("digests", False), identity=req.get("identity", False),
            range_from=req.get("range_from"),
        )}
    if op == "search_probe":
        return {"ok": True, **collect_search(
            req["root"], req["query"], req["view"], limit=req.get("limit", 40), offset=req.get("offset", 0),
            include_archived=req.get("include_archived", False),
        )}
    if op == "session_row_probe":
        return {"ok": True, **probe_session_row(req["root"], req["profile"], req["id"])}
    if op == "usage_probe":
        from bridge.usage import collect_usage
        return {"ok": True, **collect_usage(req["root"], req.get("windows"))}
    if op == "activity_probe":
        from bridge.activity import collect_activity
        return {"ok": True, **collect_activity(req["root"], owners=req.get("owners"))}
    raise ValueError(f"unknown probe op: {op!r}")


def main():
    raw = sys.stdin.read()
    try:
        req = json.loads(raw)
        resp = _handle_request(req)
    except Exception as exc:  # noqa: BLE001 - this process's only output must be one JSON object
        resp = {"ok": False, "error": str(exc)}
        sys.stdout.write(json.dumps(resp))
        sys.stdout.flush()
        sys.exit(1)
    sys.stdout.write(json.dumps(resp))
    sys.stdout.flush()


if __name__ == "__main__":
    main()

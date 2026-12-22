"""File names under a session's cwd, for the input box's ``@file`` popup.

Names only: nothing here opens a file. The walk is breadth-first, skips
dot-entries, heavy build/dependency trees and symlinked directories, and is
bounded by depth, entry count and wall time. Hermes itself resolves the
``@path`` the user inserts.

Stdlib only and free of package imports: the same file runs on remote hosts
as ``python3 -c <this source>`` with the cwd on stdin (REMOTE_SOURCE).
"""

import json
import os
import re
import sys
import time

MAX_DEPTH = 6
MAX_ENTRIES = 3000
BUDGET_SECONDS = 2.0
MAX_PATH_BYTES = 4096
SKIPPED_DIRS = frozenset({"node_modules", "target", "__pycache__", "venv", "site-packages"})
_BAD_NAME = re.compile(r"[\x00-\x1f\x7f-\x9f]")


def validate_root(value):
    """An absolute literal path without traversal or shell expansion."""
    if (not isinstance(value, str) or not value.startswith("/") or len(value.encode("utf-8")) > MAX_PATH_BYTES
            or re.search(r"[\x00-\x1f\x7f-\x9f$`~]", value)
            or any(p in (".", "..") for p in value.split("/"))):
        raise ValueError("cwd must be an absolute literal path without traversal or expansion")
    return value


def valid_item(item):
    """A relative listing entry as this module produces it."""
    return (isinstance(item, str) and item and not item.startswith("/") and len(item.encode("utf-8")) <= MAX_PATH_BYTES
            and not _BAD_NAME.search(item)
            and not any(p in (".", "..") for p in item.rstrip("/").split("/")))


def list_files(root, max_depth=MAX_DEPTH, max_entries=MAX_ENTRIES, budget_seconds=BUDGET_SECONDS,
               clock=time.monotonic):
    """{"items": sorted relative paths (dirs end with "/"), "truncated": bool}."""
    deadline = clock() + budget_seconds
    items, truncated = [], False
    level = [("", root)]
    depth = 0
    while level and not truncated:
        depth += 1
        nxt = []
        for rel, path in level:
            if clock() > deadline:
                truncated = True
                break
            try:
                with os.scandir(path) as it:
                    entries = sorted(it, key=lambda e: e.name)
            except OSError:
                continue
            for entry in entries:
                name = entry.name
                if name.startswith(".") or _BAD_NAME.search(name):
                    continue
                try:
                    is_dir = entry.is_dir(follow_symlinks=False)
                except OSError:
                    continue
                if is_dir and name in SKIPPED_DIRS:
                    continue
                if len(items) >= max_entries:
                    truncated = True
                    break
                child = rel + name
                if is_dir:
                    items.append(child + "/")
                    if depth < max_depth:
                        nxt.append((child + "/", entry.path))
                    else:
                        truncated = True
                else:
                    items.append(child)
            if truncated:
                break
        level = nxt
    return {"items": sorted(items), "truncated": truncated}


def listing_command(connection, cwd, config):
    """(ssh argv, stdin payload) listing *cwd* on a remote host: a fixed
    ``python3 -c`` source; the cwd rides on stdin."""
    from bridge import transport  # not available (nor needed) in the remote copy

    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    timeout = config.get("ssh_timeout_seconds", 12)
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", REMOTE_SOURCE])
    return argv, {"cwd": cwd}


def list_on_host(connection, cwd, config):
    """The listing of *cwd* on the connection's own host, validated."""
    from bridge import transport

    validate_root(cwd)
    if connection.get("kind") == "local":
        if not os.path.isdir(cwd):
            raise ValueError("cwd is not a directory")
        return {"ok": True, **list_files(cwd)}
    argv, payload = listing_command(connection, cwd, config)
    result = transport.run_probe_over_ssh(argv, payload, config.get("ssh_timeout_seconds", 12) + 10)
    if not isinstance(result, dict) or not result.get("ok") or not isinstance(result.get("items"), list):
        raise ValueError("remote file listing failed")
    items = [i for i in result["items"][:MAX_ENTRIES] if valid_item(i)]
    return {"ok": True, "items": items, "truncated": bool(result.get("truncated"))}


def _remote_main():
    try:
        cwd = validate_root(json.load(sys.stdin).get("cwd"))
    except (ValueError, AttributeError):
        print(json.dumps({"ok": False, "error": "bad cwd"}))
        return
    if not os.path.isdir(cwd):
        print(json.dumps({"ok": False, "error": "not a directory"}))
        return
    print(json.dumps({"ok": True, **list_files(cwd)}))


def _remote_source():
    with open(os.path.abspath(__file__), encoding="utf-8") as f:
        return f.read() + "\n_remote_main()\n"


REMOTE_SOURCE = _remote_source() if "__file__" in globals() else None

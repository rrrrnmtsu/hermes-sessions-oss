#!/usr/bin/env python3
"""Entry point Rust invokes: ``python3 bridge/main.py``, one JSON request on
stdin, one JSON response on stdout. stderr is diagnostic only.

This module owns routing *requests* to connections/mutations/launches; the
actual read-only queries and SSH transport live in bridge.probe/transport.
"""

import argparse
import json
import os
import sys

if __package__ in (None, ""):
    sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

from bridge import config as config_mod
from bridge import acp_session, files, hsm_link, inventory, launch, library_routes, mutations, probe, transport, turn
from bridge import box_store, commands_cache, diagnostics, git_diff, transcript_reads, usage  # r13-diff: git_diff
from bridge.dbquery import MAX_QUERY_CHARS

# remoteHermesPath in the Desktop registry names the remote hermes
# EXECUTABLE, not a home override; the owning host's default home is
# always this literal (expanded on the remote side, never here).
_DEFAULT_REMOTE_ROOT = "~/.hermes"

MAX_REQUEST_BYTES = 1_000_000  # bound stdin: this is a JSON control message, never a transcript
MIN_INVENTORY_LIMIT = 1
MAX_INVENTORY_LIMIT = 200
MIN_INVENTORY_OFFSET = 0
MAX_INVENTORY_OFFSET = 1_000_000


def _clamp_int(value, minimum, maximum, field_name):
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{field_name} must be an integer")
    return max(minimum, min(value, maximum))


def _load_config_for_request(req):
    return config_mod.load_config(req.get("config_path"))


def _connections_for(config):
    return config_mod.parse_registry(config.get("registry_path") or config_mod.DEFAULT_REGISTRY_PATH)


def _find_connection(connections, connection_id):
    for c in connections:
        if c["id"] == connection_id:
            return c
    raise ValueError(f"unknown connection_id: {connection_id!r}")


def _local_root(config):
    return os.path.expanduser(config.get("local_hermes_home") or inventory._default_local_root())


def _remote_root(connection):
    # remoteHermesPath is the remote hermes EXECUTABLE path, not a home
    # override (see docs/backend-review-notes.md). The owning host's own
    # default home is always `~/.hermes`, expanded on the REMOTE side by
    # the probe/CLI itself — never resolved against this local process.
    return _DEFAULT_REMOTE_ROOT


def _remote_executable(connection, config):
    return connection.get("remoteHermesPath") or config.get("hermes_executable", "hermes")


def handle_inventory(req):
    include_archived = library_routes._library_bool(req, "include_archived")
    query = req.get("query", "")
    if not isinstance(query, str) or len(query) > MAX_QUERY_CHARS:
        raise ValueError(f"query must be a string of at most {MAX_QUERY_CHARS} characters")
    restore_owner = inventory.validate_restore_owner(req.get("restore_owner"))
    cached = req.get("cached", False)
    if not isinstance(cached, bool):
        raise ValueError("cached must be a boolean")
    retry_auth = req.get("retry_auth", False)
    if type(retry_auth) is not bool:
        raise ValueError("retry_auth must be a boolean")
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    limit = _clamp_int(req.get("limit", 40), MIN_INVENTORY_LIMIT, MAX_INVENTORY_LIMIT, "limit")
    offset = _clamp_int(req.get("offset", 0), MIN_INVENTORY_OFFSET, MAX_INVENTORY_OFFSET, "offset")
    extra = {"include_archived": True} if include_archived else {}
    if retry_auth:
        extra["retry_auth"] = True
    result = inventory.run_inventory(
        connections,
        config,
        view=req.get("view", "conversations"),
        limit=limit,
        offset=offset,
        cached=cached,
        query=query,
        restore_owner=restore_owner,
        **extra,
    )
    # Why ssh reuse is off, so a lost speed-up is visible (note is None when fine/disabled).
    return {**result, "ssh_mux": transport.multiplex_note()}


def handle_preview(req):
    include_archived = library_routes._library_bool(req, "include_archived")
    cached = library_routes._library_bool(req, "cached")
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    connection = _find_connection(connections, req["connection_id"])
    profile, session_id = req["profile"], req["id"]
    if cached or connection.get("kind") != "local":
        owner = library_routes._library_owner(req)
        if cached:
            return {"ok": True, **transcript_reads.cached_read("preview", connection, config, owner, include_archived)}
        live = transcript_reads.live_read(
            "preview", connection, config, owner, include_archived,
            lambda extra: library_routes._library_probe(
                connection, config, "reader_probe", {"profile": profile, "id": session_id, **extra}),
        )
        if live is not None:
            return {"ok": True, **live}
    max_messages = req.get("max_messages", probe.DEFAULT_MAX_MESSAGES)
    max_chars = req.get("max_chars", probe.DEFAULT_MAX_CHARS)

    if connection.get("kind") == "local":
        extra = {"include_archived": True} if include_archived else {}
        result = probe.collect_preview(_local_root(config), profile, session_id, max_messages, max_chars, **extra)
        return {"ok": True, **result}

    route = transport.resolve_route(connection, config)
    payload = {
        "op": "preview_probe",
        "root": _remote_root(connection),
        "profile": profile,
        "id": session_id,
        "max_messages": max_messages,
        "max_chars": max_chars,
        "include_archived": include_archived,
    }
    resp = transport.run_probe_over_ssh(route.argv, payload, timeout=config.get("ssh_timeout_seconds", 12))
    if not resp.get("ok", False):
        raise ValueError(resp.get("error", "preview failed"))
    return {"ok": True, "messages": resp["messages"], "truncated": resp["truncated"]}


def _pin_like(req, pinned):
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    connection = _find_connection(connections, req["connection_id"])
    profile, session_id = req["profile"], req["id"]
    executable = config.get("hermes_executable", "hermes")
    timeout = config.get("ssh_timeout_seconds", 30)

    if connection.get("kind") == "local":
        result = mutations.pin_session(
            _local_root(config), profile, session_id, pinned, hermes_executable=executable, timeout=timeout
        )
        return {"ok": True, **result}

    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute(
            f"connection {connection['id']!r} has no configured ssh_alias"
        )
    result = mutations.pin_session_over_ssh(
        connection, alias, _remote_root(connection), profile, session_id, pinned,
        timeout=timeout, hermes_executable=_remote_executable(connection, config),
    )
    return {"ok": True, **result}


def handle_pin(req):
    pinned = req.get("pinned")
    if not isinstance(pinned, bool):
        raise ValueError("op=pin requires an explicit boolean 'pinned' field")
    return _pin_like(req, pinned)


def handle_unpin(req):
    return _pin_like(req, False)


def handle_rename(req):
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    connection = _find_connection(connections, req["connection_id"])
    profile, session_id, title = req["profile"], req["id"], req["title"]
    executable = config.get("hermes_executable", "hermes")
    timeout = config.get("ssh_timeout_seconds", 30)

    if connection.get("kind") == "local":
        result = mutations.rename_session(
            _local_root(config), profile, session_id, title, hermes_executable=executable, timeout=timeout
        )
        return {"ok": True, **result}

    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute(
            f"connection {connection['id']!r} has no configured ssh_alias"
        )
    result = mutations.rename_session_over_ssh(
        connection, alias, _remote_root(connection), profile, session_id, title,
        timeout=timeout, hermes_executable=_remote_executable(connection, config),
    )
    return {"ok": True, **result}


def handle_open(req):
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    connection = _find_connection(connections, req["connection_id"])
    return launch.open_session(connection, req["profile"], req["id"], config)


def handle_manager(req):
    config = _load_config_for_request(req)
    return launch.open_manager(
        req["executable"], req.get("config_path"), config, python_executable=req.get("python")
    )


_HSM_OPEN_FIELDS = frozenset({"op", "connection_id", "profile", "id", "config_path"})


def handle_hsm_open(req):
    if set(req) - _HSM_OPEN_FIELDS:
        raise ValueError("hsm_open accepts only exact owner fields")
    config = _load_config_for_request(req)
    connection = _find_connection(_connections_for(config), req.get("connection_id"))
    return hsm_link.open_in_hsm(connection, req.get("profile"), req.get("id"), config)


_FILES_FIELDS = frozenset({"op", "connection_id", "cwd", "config_path"})


def handle_files(req):
    """``@file`` candidates: names under the session cwd on its own host."""
    from bridge.sanitize import validate_identifier

    if set(req) - _FILES_FIELDS:
        raise ValueError("files accepts only connection_id/cwd/config_path")
    validate_identifier(req.get("connection_id"), "connection_id")
    files.validate_root(req.get("cwd"))
    config = _load_config_for_request(req)
    connection = _find_connection(_connections_for(config), req["connection_id"])
    return files.list_on_host(connection, req["cwd"], config)


_COMMANDS_LIST_FIELDS = frozenset({"op", "connection_id", "profile", "quick", "config_path"})


def handle_commands_list(req):
    """Slash candidates for one exact (connection, profile), read-only:
    ``quick`` = static ACP built-ins + SKILL.md scan; else the full probe
    (persisted to the private slash cache when complete)."""
    from bridge.sanitize import validate_cli_profile, validate_identifier

    if set(req) - _COMMANDS_LIST_FIELDS:
        raise ValueError("commands_list accepts only connection_id/profile/quick/config_path")
    validate_identifier(req.get("connection_id"), "connection_id")
    validate_cli_profile(req.get("profile"))
    if type(req.get("quick")) is not bool:
        raise ValueError("commands_list requires an explicit boolean quick")
    config = _load_config_for_request(req)
    connection = _find_connection(_connections_for(config), req["connection_id"])
    with transport.multiplexing(config):
        if req["quick"]:
            items, refused = commands_cache.quick_list(connection, req["profile"], config)
            partial = True
        else:
            items, refused, partial = commands_cache.full_list(connection, req["profile"], config)
    return {"ok": True, "connection_id": connection["id"], "profile": req["profile"], "quick": req["quick"],
            "items": items, "refused_aliases": sorted(refused), "partial": partial}


def handle_commands_cache_load(req):
    """Every persisted full list, for an instant popup after a restart."""
    if set(req) - {"op", "config_path"}:
        raise ValueError("commands_cache_load accepts only config_path")
    return {"ok": True, "entries": commands_cache.load_entries(_load_config_for_request(req))}


_CLEAR_FIELDS = frozenset({"op", "dry_run", "config_path"})


def handle_transcript_cache_clear(req):
    """List (dry_run) or remove only this tool's own transcript store files."""
    if set(req) - _CLEAR_FIELDS:
        raise ValueError("transcript_cache_clear accepts only dry_run/config_path")
    dry_run = req.get("dry_run")
    if type(dry_run) is not bool:
        raise ValueError("transcript_cache_clear requires an explicit boolean dry_run")
    return transcript_reads.clear(_load_config_for_request(req), dry_run)


def handle_diagnostics(req):
    """Per-host connection facts for ``--diagnose`` and the in-app sheet."""
    if set(req) - {"op", "config_path"}:
        raise ValueError("diagnostics accepts only config_path")
    config = _load_config_for_request(req)
    return diagnostics.handle(req, config, _connections_for(config))


_GIT_DIFF_FIELDS = frozenset({"op", "connection_id", "cwd", "mode", "config_path"})


def handle_git_diff(req):
    """r13-diff: read-only diff review of a session cwd on its own host."""
    from bridge.sanitize import validate_identifier

    if set(req) - _GIT_DIFF_FIELDS:
        raise ValueError("git_diff accepts only connection_id/cwd/mode/config_path")
    validate_identifier(req.get("connection_id"), "connection_id")
    git_diff.validate_root(req.get("cwd"))
    git_diff.validate_mode(req.get("mode"))
    config = _load_config_for_request(req)
    connection = _find_connection(_connections_for(config), req["connection_id"])
    result = git_diff.diff_on_host(connection, req["cwd"], req["mode"], config)
    return {**result, "connection_id": connection["id"], "cwd": req["cwd"]}


def handle_usage(req):
    """Round 12: read-only token/cost totals per host/profile/model and window."""
    if set(req) - {"op", "config_path", "windows"}:
        raise ValueError("usage accepts only windows and config_path")
    windows = usage.validate_windows(req.get("windows"))
    config = _load_config_for_request(req)
    return usage.run_usage(_connections_for(config), config, windows)


def handle_box_store(req):
    """Persisted drafts/history (B10) and last-read markers (B9)."""
    return box_store.handle(req, _load_config_for_request(req))


def handle_library(req):
    library_routes.validate_request(req)
    config = _load_config_for_request(req)
    connections = _connections_for(config)
    return library_routes.dispatch(req, config, connections)


_OPS = {
    "inventory": handle_inventory,
    "preview": handle_preview,
    "pin": handle_pin,
    "unpin": handle_unpin,
    "rename": handle_rename,
    "open": handle_open,
    "manager": handle_manager,
    "hsm_open": handle_hsm_open,
    "files": handle_files,
    "commands_list": handle_commands_list,
    "commands_cache_load": handle_commands_cache_load,
    "transcript_cache_clear": handle_transcript_cache_clear,
    "diagnostics": handle_diagnostics,
    "usage": handle_usage,
    "git_diff": handle_git_diff,  # r13-diff
    **{name: handle_box_store for name in box_store.OPS},
    **{name: handle_library for name in library_routes._LIBRARY_OPS},
}


def dispatch(req):
    op = req.get("op")
    handler = _OPS.get(op)
    if handler is None:
        raise ValueError(f"unknown op: {op!r}")
    return handler(req)


def run_turn(req, emit, preview=None):
    """``--turn``: stream one input-box turn as events (see bridge/turn.py)."""
    if not isinstance(req, dict) or req.get("op") != "turn":
        raise ValueError("--turn takes exactly one turn request")
    turn.validate_request(req)
    config = _load_config_for_request(req)
    connection = _find_connection(_connections_for(config), req["connection_id"])
    if config_mod.host_read_only(config, connection["id"]):
        # r12-look: refused before hermes runs.
        raise ValueError(f"connection {connection['id']!r} is read-only (config hosts.read_only)")
    refusal = acp_session.refusal_reason(
        req["prompt"], commands_cache.refused_aliases_for(config, connection["id"], req["profile"]))
    if refusal is not None:
        raise ValueError(refusal)
    preview = preview or (lambda owner: handle_preview({**owner, "config_path": req.get("config_path")}))
    with transport.multiplexing(config):
        turn.run(req, connection, config, preview, emit)


def _request_config_or_none(req):
    try:
        return config_mod.load_config(req.get("config_path"))
    except Exception:  # noqa: BLE001 - the handler reports config errors itself
        return None


def _emit_line(event):
    sys.stdout.write(json.dumps(event, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def _build_arg_parser():
    parser = argparse.ArgumentParser(
        prog="hermes-sessions-bridge",
        description="One JSON request on stdin, one JSON response on stdout. "
        "Used by the native hermes-sessions UI; not meant to be run interactively.",
    )
    # Internal launch-supervisor mode (bridge.launch._create_tab_and_run runs
    # this inside a herdr pane): no stdin JSON protocol, writes a process
    # lease then execs into the real command. Hidden from --help.
    parser.add_argument("--run-session", metavar="LAUNCH_ID", default=None, help=argparse.SUPPRESS)
    parser.add_argument("--cache-dir", metavar="DIR", default=None, help=argparse.SUPPRESS)
    # Streamed input-box turn: one request in, one JSON line per event out.
    parser.add_argument("--turn", action="store_true", help=argparse.SUPPRESS)
    # Long-lived input-box session over ``hermes acp``: one JSON op per stdin
    # line in, one normalized event per stdout line out (bridge/acp_session.py).
    parser.add_argument("--acp", action="store_true", help=argparse.SUPPRESS)
    return parser


def _run_session_supervisor(launch_id, cache_dir):
    """Write a PID+start-time lease, then exec() into the real command so
    the lease's PID stays valid for that command's entire lifetime — see
    bridge/launch.py for why this replaces trusting herdr's own agent
    detection (which goes back to None for an idle post-exit shell)."""
    if not cache_dir:
        sys.stderr.write("--run-session requires --cache-dir\n")
        sys.exit(1)
    pending = launch.read_pending_launch(cache_dir, launch_id)
    if pending is None:
        sys.stderr.write(f"no pending launch descriptor for {launch_id}\n")
        sys.exit(1)
    pid = os.getpid()
    start = launch.process_identity(pid)
    launch.write_lease(cache_dir, launch_id, pid, start)

    env = dict(os.environ)
    env.update(pending.get("env") or {})
    command = pending["command"]
    try:
        os.execvpe(command[0], command, env)
    except OSError as exc:
        sys.stderr.write(f"failed to exec {command!r}: {exc}\n")
        sys.exit(1)


def main(argv=None):
    args = _build_arg_parser().parse_args(sys.argv[1:] if argv is None else argv)

    if args.run_session:
        _run_session_supervisor(args.run_session, args.cache_dir)
        return

    if args.acp:
        acp_session.serve(sys.stdin, _emit_line)
        return

    if args.turn:
        try:
            raw = sys.stdin.read(MAX_REQUEST_BYTES + 1)
            if len(raw) > MAX_REQUEST_BYTES:
                raise ValueError(f"request exceeds {MAX_REQUEST_BYTES} bytes")
            run_turn(json.loads(raw), _emit_line)
        except Exception as exc:  # noqa: BLE001 - the stream must still end with one end line
            _emit_line({"event": "end", "ok": False, "error": str(exc), "session_id": None})
            sys.exit(1)
        return

    # Read one byte past the cap so an oversized request is detected
    # without ever buffering an unbounded amount of attacker/bug-controlled
    # input in memory.
    raw = sys.stdin.read(MAX_REQUEST_BYTES + 1)
    try:
        if len(raw) > MAX_REQUEST_BYTES:
            raise ValueError(f"request exceeds {MAX_REQUEST_BYTES} bytes")
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise ValueError("request must be a JSON object")
        with transport.multiplexing(_request_config_or_none(req)):
            resp = dispatch(req)
    except Exception as exc:  # noqa: BLE001 - this process's only output must be one JSON object
        error = {"ok": False, "error": str(exc)}
        if isinstance(exc, transport.HostUnreachable):
            error["kind"] = "unreachable"
        elif isinstance(exc, transport.UnsupportedRoute):
            error["kind"] = "unsupported_route"
        sys.stdout.write(json.dumps(error))
        sys.stdout.flush()
        sys.exit(1)
    sys.stdout.write(json.dumps(resp))
    sys.stdout.flush()


if __name__ == "__main__":
    main()

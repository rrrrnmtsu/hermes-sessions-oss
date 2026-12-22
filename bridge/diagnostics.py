"""Connection diagnostics (round 9, B3): bridge op ``diagnostics``.

Local facts only, no network: per host the route, whether ssh reuse is on
(and why not), whether this host's own ControlMaster answers on its local
socket (``ssh -O check``), the last recorded latency/success/failure from
the health record, the verified remote identity (a short fingerprint
prefix) and how much of the transcript store it holds. Counts and times
only: never a title, body, payload or credential.
"""

import sqlite3
import subprocess
import time

from bridge import transcript_cache, transport

_CHECK_TIMEOUT = 3
_FIELDS = frozenset({"op", "config_path"})


def _master_state(argv):
    try:
        proc = subprocess.run(transport._control_argv(argv, "check"), capture_output=True, text=True,
                              timeout=_CHECK_TIMEOUT, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        return "unknown"
    return "up" if proc.returncode == 0 else "down"


def _store_summary(config):
    if config.get("transcript_cache", True) is not True:
        return None, {"enabled": False, "state": "disabled"}
    try:
        store = transcript_cache.open_store(config, create=False)
    except transcript_cache.CacheMissing:
        return None, {"enabled": True, "state": "missing"}
    except transcript_cache.CacheUnavailable as exc:
        return None, {"enabled": True, "state": "unavailable", "reason": str(exc)}
    max_bytes = transcript_cache.max_bytes_for(config)
    try:
        conn = store.conn
        owners, total = conn.execute("SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM sessions").fetchone()
        rows = conn.execute("SELECT COUNT(*) FROM messages").fetchone()[0]
        per_host = {}
        for cid, n, size in conn.execute(
                "SELECT connection_id, COUNT(*), COALESCE(SUM(bytes), 0) FROM sessions GROUP BY connection_id"):
            per_host[cid] = {"owners": n, "bytes": size, "rows": 0}
        for cid, n in conn.execute("SELECT connection_id, COUNT(*) FROM messages GROUP BY connection_id"):
            per_host.setdefault(cid, {"owners": 0, "bytes": 0, "rows": 0})["rows"] = n
        hosts = {}
        for cid, fingerprint, verified_at in conn.execute("SELECT connection_id, fingerprint, verified_at FROM hosts"):
            hosts[cid] = {"fingerprint": fingerprint[:12], "verified_at": verified_at}
    except sqlite3.Error:
        return None, {"enabled": True, "state": "unavailable", "reason": "cache busy or unreadable"}
    finally:
        store.close()
    summary = {"enabled": True, "state": "ok", "owners": owners, "rows": rows, "bytes": total,
               "mb": round(total / (1024 * 1024), 2), "max_mb": max_bytes // (1024 * 1024)}
    return {"cache": per_host, "identity": hosts}, summary


def collect(config, connections):
    note = transport.multiplex_note()
    per_host, store = _store_summary(config)
    hosts = []
    for connection in connections:
        cid = connection["id"]
        entry = {"connection_id": cid, "label": connection.get("label", cid), "kind": connection.get("kind"),
                 "route": "local", "mux": False, "mux_reason": None, "master": None,
                 "last_latency_ms": None, "last_success_at": None, "last_failure_at": None, "last_error": None,
                 "master_resets": 0,
                 "identity": (per_host or {}).get("identity", {}).get(cid),
                 "cache": (per_host or {}).get("cache", {}).get(cid, {"owners": 0, "rows": 0, "bytes": 0})}
        if connection.get("kind") != "local":
            try:
                argv = transport.resolve_route(connection, config).argv
            except (transport.UnsupportedRoute, ValueError) as exc:
                entry.update(route="unsupported", error=str(exc))
            else:
                mux = transport._uses_our_socket(argv)
                entry.update(route="ssh", mux=mux, mux_reason=None if mux else note["reason"],
                             master=_master_state(argv) if mux else None)
                record = transport.read_health(config.get("cache_dir"), argv[-2]) or {}
                for key in ("last_latency_ms", "last_success_at", "last_failure_at", "last_error",
                            "master_resets"):
                    if record.get(key) is not None:
                        entry[key] = record[key]
        hosts.append(entry)
    return {"ok": True, "generated_at": time.time(),
            "ssh_mux": {**note, "control_dir": transport.control_dir(config)},
            "transcript_cache": store, "hosts": hosts}


def handle(req, config, connections):
    if set(req) - _FIELDS:
        raise ValueError("diagnostics accepts only config_path")
    return collect(config, connections)

"""Round 12: token and cost totals from Hermes' own ``sessions`` columns
(bridge op ``usage``; remote hosts run ``usage_probe`` through the bundled
probe). Read-only (``mode=ro`` + ``query_only``), parameterized, display
only. A session counts in a window when it started inside it. Cost per
session: ``actual_cost_usd`` when present, else ``estimated_cost_usd``
unless ``cost_status`` is ``unknown``; an unknown cost is counted apart,
never as 0. Missing token columns are null, never 0."""

import os
import sqlite3

from bridge.dbquery import DatabaseUnavailable, _connect_ro, _table_columns
from bridge.homes import discover_profile_homes, is_hermes_home
from bridge.sanitize import validate_identifier

WINDOW_KEYS = ("today", "7d", "30d")
TOKEN_COLUMNS = ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "reasoning_tokens")
MAX_SESSIONS_PER_PROFILE = 100_000
MAX_MODEL_CHARS = 120


def validate_windows(windows):
    if not isinstance(windows, dict) or set(windows) != set(WINDOW_KEYS):
        raise ValueError("windows must contain exactly today, 7d and 30d")
    out = {}
    for key in WINDOW_KEYS:
        value = windows[key]
        if isinstance(value, bool) or not isinstance(value, (int, float)) or not 0 <= value < 1e11:
            raise ValueError(f"windows.{key} must be an epoch number")
        out[key] = float(value)
    return out


def _number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def _model_text(value):
    if not isinstance(value, str):
        return None
    text = "".join(ch for ch in value if ch.isprintable())[:MAX_MODEL_CHARS]
    return text or None


def _session_cost(row, present):
    actual = _number(row["actual_cost_usd"]) if "actual_cost_usd" in present else None
    if actual is not None:
        return actual, "actual"
    status = row["cost_status"] if "cost_status" in present else None
    estimate = _number(row["estimated_cost_usd"]) if "estimated_cost_usd" in present else None
    if estimate is not None and status != "unknown":
        return estimate, "estimated"
    return None, None


def _profile_rows(db_path, profile, windows):
    conn = _connect_ro(db_path)
    try:
        present = _table_columns(conn, "sessions")
        wanted = ["model", *TOKEN_COLUMNS, "actual_cost_usd", "estimated_cost_usd", "cost_status"]
        exprs = ["started_at"] + [f'"{c}"' if c in present else f"NULL AS {c}" for c in wanted]
        try:
            rows = conn.execute(
                f"SELECT {', '.join(exprs)} FROM sessions WHERE started_at >= ? ORDER BY started_at DESC LIMIT ?",
                (min(windows.values()), MAX_SESSIONS_PER_PROFILE),
            ).fetchall()
        except sqlite3.Error as exc:
            raise DatabaseUnavailable(f"cannot read usage from {db_path}: {exc}") from exc
    finally:
        conn.close()
    buckets = {}
    for row in rows:
        started = _number(row["started_at"]) or 0.0
        model = _model_text(row["model"])
        cost, kind = _session_cost(row, present)
        for window in WINDOW_KEYS:
            if started < windows[window]:
                continue
            b = buckets.get((model, window))
            if b is None:
                b = buckets[(model, window)] = {
                    "profile": profile, "model": model, "window": window, "sessions": 0,
                    **{c: (0 if c in present else None) for c in TOKEN_COLUMNS},
                    "cost_usd": None, "cost_unknown": 0, "actual": 0, "estimated": 0,
                }
            b["sessions"] += 1
            for c in TOKEN_COLUMNS:
                if b[c] is not None:
                    b[c] += int(_number(row[c]) or 0)
            if cost is None:
                b["cost_unknown"] += 1
            else:
                b["cost_usd"] = (b["cost_usd"] or 0.0) + cost
                b[kind] += 1
    return list(buckets.values())


def collect_usage(root, windows):
    """Every profile under *root* (expanded here, i.e. on the owning host)."""
    validate_identifier(root, "root")
    windows = validate_windows(windows)
    root = os.path.expanduser(root)
    if not is_hermes_home(root):
        return {"profiles": [], "rows": [], "errors": {}, "error": f"not a Hermes home: {root}"}
    rows, errors = [], {}
    homes = discover_profile_homes(root)
    for name, home in sorted(homes.items()):
        try:
            rows.extend(_profile_rows(os.path.join(home, "state.db"), name, windows))
        except DatabaseUnavailable as exc:
            errors[name] = str(exc)
    return {"profiles": sorted(homes), "rows": rows, "errors": errors}


def run_usage(connections, config, windows):
    """Every configured host concurrently; a paused (auth) or failed host is
    a per-source error, never an empty success."""
    from concurrent.futures import ThreadPoolExecutor

    from bridge import inventory, transport

    windows = validate_windows(windows)

    def one(connection):
        cid = connection["id"]
        source = {"connection_id": cid, "ok": False, "error": None, "error_kind": None, "profiles": []}
        if connection.get("kind") == "local":
            resp = collect_usage(inventory._local_root_for(config), windows)
        else:
            paused = inventory.auth_paused_until(config, cid)
            if paused:
                source.update(error=inventory.AUTH_PAUSED_ERROR, error_kind="auth")
                return source, []
            try:
                route = transport.resolve_route(connection, config)
                resp = transport.run_probe_over_ssh(
                    route.argv, {"op": "usage_probe", "root": "~/.hermes", "windows": windows},
                    timeout=config.get("ssh_timeout_seconds", 12))
            except transport.UnsupportedRoute as exc:
                source.update(error=str(exc), error_kind="other")
                return source, []
            except transport.HostUnreachable as exc:
                source.update(error=str(exc), error_kind=exc.kind)
                return source, []
            if not resp.get("ok", False):
                source.update(error=resp.get("error", "probe failed"), error_kind="other")
                return source, []
        if resp.get("error") and not resp.get("profiles"):
            source.update(error=resp["error"], error_kind="other")
            return source, []
        source.update(ok=True, profiles=list(resp.get("profiles") or []),
                      error="; ".join(f"{k}: {v}" for k, v in sorted((resp.get("errors") or {}).items())) or None)
        rows = []
        for r in resp.get("rows") or []:
            if isinstance(r, dict) and r.get("window") in WINDOW_KEYS and isinstance(r.get("profile"), str):
                rows.append({**r, "connection_id": cid, "model": _model_text(r.get("model"))})
        return source, rows

    workers = max(1, min(len(connections), inventory.MAX_SOURCE_CONCURRENCY))
    with ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(one, connections))
    import time
    return {"ok": True, "generated_at": time.time(), "windows": windows,
            "sources": [s for s, _ in results], "rows": [r for _, rows in results for r in rows]}

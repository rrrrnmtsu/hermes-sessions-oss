"""Read-only, stdlib-only session activity projection for one host.

Physical IDs stay profile-scoped. The caller, not this module, joins verified
compression aliases. No runtime imports, actor starts, configuration, secrets,
transcript bodies or gateway requests belong on this path.

Supported installed-runtime adapters:
* session_turn_leases (agent/turn_facade_lease.py): an admitted turn, only
  while unexpired and its structured holder's PID namespace/start/liveness
  can be checked. It is not proof of model/tool progress or absence of a
  blocking prompt; same-second process births fail closed.
* session_admissions/worker_executions/runtime_epoch: negative guards only.
  Persisted started/running/queued rows never prove a running process.
* sessions.last_read_at + bounded timestamp metadata: persisted unread, as
  hermes_state_sessions.session_unread / hermes_state_common define it.

needs-input is unavailable: PendingControls and native approval/clarify
waiters are process-local. Background process/delegation checkpoints and
active_sessions.json are not live activity authorities here. idle means no
lease/pending execution observed, not universal Desktop attention coverage.
Each profile reports this coverage in `signals`; unknown is never idle.
"""

import datetime as _activity_datetime
import math as _activity_math
import os as _activity_os
from pathlib import Path as _ActivityPath
import re as _activity_re
import select as _activity_select
import sqlite3 as _activity_sqlite
import subprocess as _activity_subprocess
import sys as _activity_sys
import time as _activity_time

_ACTIVITY_MAX_PROFILES = 128
_ACTIVITY_MAX_ROWS = 10000
_ACTIVITY_MAX_OWNERS = 10000
_ACTIVITY_BUDGET_SECONDS = 3.0
_ACTIVITY_PS_BYTES = 2 * 1024 * 1024
_ACTIVITY_HOLDER_RE = _activity_re.compile(
    r"pid=([1-9][0-9]*)(?::pidns=([1-9][0-9]*))?:turn=[^:\x00-\x20]{1,128}:platform=[^:\x00-\x20]{1,64}\Z")
_ACTIVITY_TABLES = ("sessions", "session_turn_leases", "messages", "runtime_epoch",
                    "session_admissions", "worker_executions")


class _ActivityUnavailable(Exception):
    pass


def _activity_unknown(reason):
    return {"status": "unknown", "available": False, "reason": reason}


def _activity_identifier(value):
    if not isinstance(value, str) or not value or _activity_re.search(r"[\x00-\x1f\x7f-\x9f]", value):
        raise ValueError("activity owner must have exact nonempty profile/id identifiers")
    try:
        if len(value.encode("utf-8")) > 256:
            raise ValueError("activity identifier exceeds 256 bytes")
    except UnicodeEncodeError:
        raise ValueError("activity identifier must be valid UTF-8") from None
    return value


def _activity_owners(owners):
    if owners is None:
        return {}
    if not isinstance(owners, (list, tuple)) or len(owners) > _ACTIVITY_MAX_OWNERS:
        raise ValueError("activity owners must be a bounded list of profile/id entries")
    grouped = {}
    for owner in owners:
        if not isinstance(owner, dict):
            raise ValueError("activity owner must contain profile/id")
        profile = _activity_identifier(owner.get("profile"))
        sid = _activity_identifier(owner.get("id"))
        grouped.setdefault(profile, set()).add(sid)
    return grouped


def _activity_signals(leases=False, unread=False):
    return {
        "working": {"available": leases, "reason": "validated-session-turn-lease" if leases else "unsupported-turn-lease-schema"},
        "idle": {"available": leases, "reason": "no-turn-lease-only" if leases else "unsupported-turn-lease-schema"},
        "unread": {"available": unread, "reason": "persisted-read-watermark" if unread else "unsupported-unread-watermark"},
        "needs-input": {"available": False, "reason": "pending-controls-are-process-local"},
        "background": {"available": False, "reason": "no-readonly-live-process-registry-adapter"},
    }


def _activity_profile_unknown(ids, reason):
    return {"sessions": {sid: _activity_unknown(reason) for sid in sorted(ids)},
            "available": False, "reason": reason, "signals": _activity_signals()}


def _activity_discover(root):
    if not (root / "state.db").is_file():
        return {}
    homes = {"default": root}
    try:
        with _activity_os.scandir(root / "profiles") as entries:
            for entry in entries:
                if entry.name.startswith(".") or entry.name == "default" or not entry.is_dir(follow_symlinks=False):
                    continue
                _activity_identifier(entry.name)
                home = root / "profiles" / entry.name
                if (home / "state.db").is_file():
                    homes[entry.name] = home
                    if len(homes) > _ACTIVITY_MAX_PROFILES:
                        raise _ActivityUnavailable("activity-profile-limit-exceeded")
    except FileNotFoundError:
        pass
    return homes


def _activity_rows(conn, sql, params=()):
    rows = conn.execute(sql + " LIMIT ?", (*params, _ACTIVITY_MAX_ROWS + 1)).fetchall()
    if len(rows) > _ACTIVITY_MAX_ROWS:
        raise _ActivityUnavailable("activity-row-limit-exceeded")
    return rows


def _activity_ledger(conn, columns, sessions):
    """Persisted admissions/executions are uncertainty guards, not liveness.

    `started`/`running` survive an owner crash. Even a matching epoch cannot
    substitute for a currently valid turn lease and verified holder process.
    Never deserialize payload_json, lineage_json or worker receipts.
    """
    required = {
        "runtime_epoch": {"singleton", "epoch"},
        "session_admissions": {"target_session_id", "status", "owner_epoch", "generation"},
        "worker_executions": {"session_id", "status", "owner_epoch", "generation"},
    }
    if not any(name in columns for name in required):
        return {}
    if (any(not wanted <= columns.get(name, set()) for name, wanted in required.items())
            or "runtime_generation" not in columns["sessions"]):
        raise _ActivityUnavailable("unsupported-runtime-ledger-schema")
    epochs = conn.execute("SELECT epoch FROM runtime_epoch WHERE singleton=1 LIMIT 2").fetchall()
    epoch = epochs[0][0] if len(epochs) == 1 and type(epochs[0][0]) is int and epochs[0][0] > 0 else None
    pending = {}
    for table, key, states in (
        ("session_admissions", "target_session_id", {"queued", "started", "unknown"}),
        ("worker_executions", "session_id", {"registered", "running", "unknown"}),
    ):
        sql = "SELECT " + key + " AS id, status, owner_epoch, generation FROM " + table + " WHERE status != 'terminal' OR status IS NULL"
        for row in _activity_rows(conn, sql):
            sid = _activity_identifier(row["id"])
            state, generation = row["status"], row["generation"]
            reason = None
            if state not in states:
                reason = "unsupported-runtime-state"
            elif state == "unknown":
                reason = "runtime-execution-unknown"
            elif epoch is None or row["owner_epoch"] != epoch:
                reason = "runtime-epoch-unverified"
            elif state != "queued" and (type(generation) is not int or generation < 1):
                reason = "runtime-generation-unverified"
            elif table == "session_admissions" and state == "started" and generation != sessions.get(sid, {}).get("runtime_generation"):
                reason = "runtime-generation-unverified"
            # Preserve the first doubt; a later queued row never masks it.
            if sid not in pending or pending[sid] is None:
                pending[sid] = reason
    return pending


def _activity_read(home, deadline):
    """One bounded read transaction, never a SessionDB constructor or migration."""
    conn = _activity_sqlite.connect((home / "state.db").resolve().as_uri() + "?mode=ro", uri=True, timeout=0.05)
    try:
        conn.execute("PRAGMA query_only=ON")
        conn.execute("PRAGMA trusted_schema=OFF")
        conn.set_progress_handler(lambda: int(_activity_time.monotonic() >= deadline), 1000)
        conn.execute("BEGIN")
        conn.row_factory = _activity_sqlite.Row
        tables = {r[0] for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name IN (?,?,?,?,?,?)", _ACTIVITY_TABLES)}
        columns = {name: {r[1] for r in conn.execute('PRAGMA table_info("' + name + '")')}
                   for name in _ACTIVITY_TABLES if name in tables}
        if not {"id", "started_at"} <= columns.get("sessions", set()):
            raise _ActivityUnavailable("unsupported-session-schema")
        unread_schema = {"last_read_at", "last_activity_at"} <= columns["sessions"] and {
            "session_id", "timestamp"} <= columns.get("messages", set())
        # Mirror hermes_state_common._sql_session_last_active's metadata only:
        # valid heartbeat/message timestamps win, started_at is fallback. The
        # runtime's epoch window is 0..4_200_000_000. No message bodies/roles.
        selected = "s.id"
        if "runtime_generation" in columns["sessions"]:
            selected += ", s.runtime_generation"
        if unread_schema:
            selected += (", s.started_at, s.last_read_at, s.last_activity_at, "
                "(SELECT MAX(m.timestamp) FROM messages m WHERE m.session_id=s.id "
                "AND typeof(m.timestamp) IN ('real','integer') "
                "AND m.timestamp BETWEEN 0 AND 4200000000) AS newest_message_at")
        sessions = {}
        for row in _activity_rows(conn, "SELECT " + selected + " FROM sessions s"):
            sessions[_activity_identifier(row["id"])] = dict(row)
        lease_schema = {"conversation_id", "holder", "acquired_at", "expires_at"} <= columns.get("session_turn_leases", set())
        leases = []
        if lease_schema:
            leases = [dict(row) for row in _activity_rows(conn,
                "SELECT conversation_id, CASE WHEN length(holder)<=1024 THEN holder END AS holder, "
                "acquired_at, expires_at FROM session_turn_leases")]
            for lease in leases:
                _activity_identifier(lease["conversation_id"])
        return {"sessions": sessions, "leases": leases, "lease_schema": lease_schema,
                "unread_schema": unread_schema, "pending": _activity_ledger(conn, columns, sessions)}
    finally:
        conn.close()


def _activity_pid_namespace():
    if _activity_sys.platform != "linux":
        return False, None
    try:
        match = _activity_re.fullmatch(r"pid:\[([0-9]+)\]", _activity_os.readlink("/proc/self/ns/pid"))
        return True, match.group(1) if match else None
    except OSError:
        return True, None


def _activity_ps_output():
    """Identity-only ps, capped on the pipe before allocation; reap our child."""
    # Do not copy the agent's environment (it can carry provider credentials).
    env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C", "TZ": "UTC"}
    proc = None
    try:
        proc = _activity_subprocess.Popen(["ps", "-axo", "pid=,stat=,lstart="],
            stdin=_activity_subprocess.DEVNULL, stdout=_activity_subprocess.PIPE,
            stderr=_activity_subprocess.DEVNULL, env=env, close_fds=True)
        pipe = proc.stdout
        if pipe is None:
            return None
        deadline = _activity_time.monotonic() + 1.0
        data = bytearray()
        while True:
            remaining = deadline - _activity_time.monotonic()
            if remaining <= 0 or not _activity_select.select([pipe], [], [], remaining)[0]:
                return None
            chunk = _activity_os.read(pipe.fileno(), min(65536, _ACTIVITY_PS_BYTES + 1 - len(data)))
            if not chunk:
                break
            data.extend(chunk)
            if len(data) > _ACTIVITY_PS_BYTES:
                return None
        if proc.wait(timeout=max(0.001, deadline - _activity_time.monotonic())) != 0:
            return None
        return data.decode("ascii", errors="replace")
    except (OSError, ValueError, _activity_subprocess.TimeoutExpired):
        return None
    finally:
        if proc is not None:
            if proc.poll() is None:
                proc.kill()  # Only this probe's identity-only ps, never a runtime/holder.
                proc.wait(timeout=1.0)
            if proc.stdout is not None:
                proc.stdout.close()


def _activity_process_snapshot():
    """One host-wide PID/start snapshot; never command lines or environment output.

    POSIX ps start times have one-second precision. Lease validation below
    deliberately rejects a birth in the lease's acquisition second instead
    of letting same-second PID reuse pass. No Windows signal-zero probing.
    """
    if _activity_os.name != "posix":
        return None
    try:
        output = _activity_ps_output()
        if output is None or len(output) > _ACTIVITY_PS_BYTES:
            return None
        months = {month: index for index, month in enumerate(
            ("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"), 1)}
        result = {}
        for line in output.splitlines():
            parts = line.split()
            if len(parts) != 7 or parts[1].startswith(("Z", "X")):
                continue
            pid, state, dayname, month, day, clock, year = parts
            hour, minute, second = map(int, clock.split(":"))
            born = _activity_datetime.datetime(int(year), months[month], int(day), hour, minute, second,
                                              tzinfo=_activity_datetime.timezone.utc).timestamp()
            result[int(pid)] = born
        return result
    except (OSError, ValueError, KeyError, _activity_subprocess.TimeoutExpired):
        return None


def _activity_number(value):
    return type(value) in (float, int) and _activity_math.isfinite(value)


def _activity_unread(row):
    watermark = row.get("last_read_at")
    if watermark is None:
        return False
    if not _activity_number(watermark) or not 0 <= watermark <= 4200000000:
        return None
    activity = [row.get("last_activity_at"), row.get("newest_message_at")]
    activity = [v for v in activity if _activity_number(v) and 0 <= v <= 4200000000]
    latest = max(activity) if activity else row.get("started_at")
    if not _activity_number(latest) or not 0 <= latest <= 4200000000:
        return None
    return latest > watermark


def _activity_lease_status(lease, now, processes, namespace):
    acquired, expires = lease["acquired_at"], lease["expires_at"]
    if not _activity_number(acquired) or not _activity_number(expires) or acquired < 0 or acquired > now or expires <= acquired:
        return _activity_unknown("invalid-turn-lease")
    if expires <= now:
        return _activity_unknown("expired-turn-lease")
    holder = lease["holder"]
    match = _ACTIVITY_HOLDER_RE.fullmatch(holder) if isinstance(holder, str) else None
    if match is None:
        return _activity_unknown("unsupported-turn-lease-holder")
    pid, stamp = int(match.group(1)), match.group(2)
    supported, local = namespace
    if (supported and (local is None or stamp != local)) or (not supported and stamp is not None):
        return _activity_unknown("turn-lease-pid-namespace-unverified")
    if processes is None:
        return _activity_unknown("process-snapshot-unavailable")
    birth = processes.get(pid)
    if birth is None:
        return _activity_unknown("turn-lease-process-not-live")
    if not _activity_number(birth) or birth + 1 >= acquired:
        return _activity_unknown("turn-lease-process-identity-unverified")
    return {"status": "working", "available": True, "reason": "live-turn-lease"}


def collect_activity(root, owners=None):
    """All-source host snapshot, with optional exact profile/id roster hints.

    Hints do NOT filter the source scan or grant alias authority: physical
    IDs, including lease roots, are returned unchanged and profile-scoped.
    `available` means at least one supported signal, NOT universal attention
    coverage. See each profile's `signals`; needs-input/background are not
    inferred from leases, historical messages, gateway PIDs or checkpoints.
    """
    requested = _activity_owners(owners)
    root = _ActivityPath(_activity_os.path.expanduser(_activity_os.fspath(root)))
    profiles, snapshots = {}, {}
    deadline = _activity_time.monotonic() + _ACTIVITY_BUDGET_SECONDS
    try:
        homes = _activity_discover(root)
    except (_ActivityUnavailable, OSError, ValueError) as exc:
        reason = str(exc) if isinstance(exc, _ActivityUnavailable) else "profile-discovery-unavailable"
        return {"profiles": {p: _activity_profile_unknown(ids, reason) for p, ids in requested.items()},
                "available": False, "reason": reason}
    if not homes:
        return {"profiles": {p: _activity_profile_unknown(ids, "home-unavailable") for p, ids in requested.items()},
                "available": False, "reason": "home-unavailable"}
    used_rows = 0
    for profile, home in sorted(homes.items()):
        try:
            if _activity_time.monotonic() >= deadline:
                raise _ActivityUnavailable("activity-deadline-exceeded")
            if used_rows >= _ACTIVITY_MAX_ROWS:
                raise _ActivityUnavailable("activity-host-row-limit-exceeded")
            snapshot = _activity_read(home, deadline)
            used_rows += len(snapshot["sessions"]) + len(snapshot["leases"]) + len(snapshot["pending"])
            if used_rows > _ACTIVITY_MAX_ROWS:
                raise _ActivityUnavailable("activity-host-row-limit-exceeded")
            snapshots[profile] = snapshot
        except (_activity_sqlite.Error, OSError, ValueError, _ActivityUnavailable) as exc:
            reason = str(exc) if isinstance(exc, _ActivityUnavailable) else "activity-database-unavailable"
            profiles[profile] = _activity_profile_unknown(requested.get(profile, ()), reason)
    processes = _activity_process_snapshot() if any(s["leases"] for s in snapshots.values()) else None
    namespace, now = _activity_pid_namespace(), _activity_time.time()
    for profile, snapshot in snapshots.items():
        supported = snapshot["lease_schema"]
        sessions = {sid: ({"status": "idle", "available": True, "reason": "no-active-turn-lease"}
                          if supported else _activity_unknown("unsupported-turn-lease-schema"))
                    for sid in snapshot["sessions"]}
        if snapshot["unread_schema"]:
            for sid, row in snapshot["sessions"].items():
                unread = _activity_unread(row)
                if unread is True:
                    sessions[sid] = {"status": "unread", "available": True, "reason": "persisted-read-watermark"}
                elif unread is None:
                    sessions[sid] = _activity_unknown("invalid-read-watermark")
        for lease in snapshot["leases"]:
            sessions[lease["conversation_id"]] = _activity_lease_status(lease, now, processes, namespace)
        for sid, reason in snapshot["pending"].items():
            if reason is not None:
                sessions[sid] = _activity_unknown(reason)
            elif sessions.get(sid, {}).get("status") != "working":
                sessions[sid] = _activity_unknown("runtime-pending-without-live-turn-lease")
        for sid in requested.get(profile, ()):
            sessions.setdefault(sid, _activity_unknown("session-not-found"))
        available = supported or snapshot["unread_schema"]
        profiles[profile] = {"sessions": sessions, "available": available,
                             "signals": _activity_signals(supported, snapshot["unread_schema"])}
        if not available:
            profiles[profile]["reason"] = "unsupported-turn-lease-schema"
    for profile, ids in requested.items():
        if profile not in profiles:
            profiles[profile] = _activity_profile_unknown(ids, "profile-unavailable")
    return {"profiles": profiles, "available": any(p["available"] for p in profiles.values())}

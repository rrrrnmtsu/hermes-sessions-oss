"""herdr open/reuse and manager launch: create or focus a dedicated tab in
the 'Hermes Sessions' workspace, running the existing Hermes CLI/TUI.

Owner identity is always the exact (connection_id, profile, session_id)
tuple (or a fixed manager key) — never profile or session id alone. Cached
tab mappings are re-validated against a live herdr snapshot AND a process
lease (PID + start time, written by a tiny exec-wrapper supervisor —
``bridge/main.py --run-session``) before reuse: herdr's own agent_session
detection goes to None once a TUI exits back to an idle shell, so None can
never mean "still ours forever". Anything stale, foreign, or unconfirmed
is discarded in favor of a fresh tab, never focused as if it were still ours.
"""

import fcntl
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
import time
import uuid

from bridge import cache, transport
from bridge.dbquery import read_session_row
from bridge.homes import discover_profile_homes
from bridge.sanitize import validate_cli_profile

_DEFAULT_TIMEOUT = 15
_LOCK_WAIT_SECONDS = 10
_MANAGER_OWNER = ("manager",)
_BRIDGE_MAIN_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "main.py")


def resolve_python_executable(explicit=None):
    """Priority: *explicit* (e.g. a manager request's own "python" field)
    > HERMES_SESSIONS_PYTHON (the parent-owned launcher's override, see
    docs/integration-notes.md) > sys.executable (the interpreter already
    running THIS process, which Rust launched via the managed runtime).

    Never falls back to a bare "python3": on this host that resolves to
    the system interpreter, which docs/integration-notes.md found cannot
    even read a just-closed WAL fixture the managed runtime wrote.
    """
    return explicit or os.environ.get("HERMES_SESSIONS_PYTHON") or sys.executable


class LaunchFailed(Exception):
    """herdr CLI failed, or the just-created tab/pane couldn't be confirmed
    alive by a fresh snapshot — never report created/focused on a guess."""


class InvalidTarget(Exception):
    """Profile or session id does not exist; never auto-created or normalized."""


def _mapping_key(*parts):
    raw = "\x00".join(str(p) for p in parts)
    return "launch_" + hashlib.sha256(raw.encode("utf-8")).hexdigest()


def _run_herdr(argv, timeout=_DEFAULT_TIMEOUT, allow_empty_success=False):
    """Run a herdr CLI call and return its JSON ``result``.

    Verified live: ``pane run``/``pane send-keys`` succeed with exit 0 and
    EMPTY stdout AND stderr — there is no JSON envelope to parse for these
    fire-and-forget actions. ``allow_empty_success`` opts a call site into
    that shortcut; it must stay False for creation/snapshot/focus calls,
    which always return structured JSON, and it never masks a nonzero exit
    or non-empty (garbage/error) output — those still fail normally.
    """
    try:
        proc = subprocess.run(argv, capture_output=True, timeout=timeout, text=True)
    except (subprocess.TimeoutExpired, OSError) as exc:
        raise LaunchFailed(f"herdr command failed to run: {exc.__class__.__name__}") from exc
    if allow_empty_success and proc.returncode == 0 and not proc.stdout.strip() and not proc.stderr.strip():
        return {}
    try:
        parsed = json.loads(proc.stdout)
    except ValueError as exc:
        raise LaunchFailed(f"herdr returned non-JSON output (exit {proc.returncode})") from exc
    if proc.returncode != 0:
        raise LaunchFailed(f"herdr command exited {proc.returncode}")
    return parsed.get("result", {})


def _snapshot(timeout=_DEFAULT_TIMEOUT):
    result = _run_herdr(["herdr", "api", "snapshot"], timeout)
    return result.get("snapshot", {})


# ---------------------------------------------------------------------------
# Preflight: never launch into a profile/session that does not actually
# exist, and never silently fall back to a real default while testing an
# isolated fixture.
# ---------------------------------------------------------------------------


def _local_preflight(root, profile, session_id):
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise InvalidTarget(f"no such profile home: {profile!r} under {root!r}")
    db_path = os.path.join(homes[profile], "state.db")
    if read_session_row(db_path, session_id) is None:
        raise InvalidTarget(f"no such session: {session_id!r} in profile {profile!r}")


def _remote_preflight(connection, alias, profile, session_id, timeout):
    argv = transport.build_ssh_argv(connection, alias, timeout)
    payload = {"op": "session_row_probe", "root": "~/.hermes", "profile": profile, "id": session_id}
    resp = transport.run_probe_over_ssh(argv, payload, timeout)
    if not resp.get("ok", False):
        raise InvalidTarget(resp.get("error", "remote preflight failed"))
    if not resp.get("exists"):
        raise InvalidTarget(f"no such session: {session_id!r} in profile {profile!r}")


_REMOTE_LAUNCH_ENV = ("env", "-u", "HERMES_HOME", "-u", "HERMES_DATA_DIR_SUFFIX")


def build_resume_command(connection, profile, session_id, config):
    """The argv run inside the pane to resume exactly this owner's session.

    Honors ``hermes_executable``/``local_hermes_home`` fixture overrides —
    a local fixture test must never fall through to the real default home.
    """
    validate_cli_profile(profile)
    if connection.get("kind") == "local":
        cmd = [config.get("hermes_executable", "hermes"), "-p", profile]
        return cmd + ["--tui", "--resume", session_id]

    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if not alias:
        raise transport.UnsupportedRoute(
            f"connection {connection['id']!r} has no configured ssh_alias; cannot open a TUI on it"
        )
    remote_profile = profile
    remote_executable = connection.get("remoteHermesPath") or "hermes"
    remote_cmd = [*_REMOTE_LAUNCH_ENV, remote_executable, "-p", remote_profile]
    remote_cmd += ["--tui", "--resume", session_id]
    # Collapsed into one safely-quoted shell command (with -t for the TUI's
    # pty) by transport.build_ssh_cli_argv — a raw multi-element trailing
    # argv would let OpenSSH re-join it unquoted for the remote shell,
    # exactly the injection class fixed for the probe/CLI mutation paths.
    timeout = config.get("ssh_timeout_seconds", 12)
    return transport.build_ssh_cli_argv(connection, alias, timeout, remote_cmd, pty=True)


def _workspace_alive(snapshot, workspace_id):
    return any(w.get("workspace_id") == workspace_id for w in snapshot.get("workspaces", []))


def _tab_alive(snapshot, workspace_id, tab_id):
    return any(
        t.get("tab_id") == tab_id and t.get("workspace_id") == workspace_id
        for t in snapshot.get("tabs", [])
    )


def _pane_matches_identity(snapshot, tab_id, pane_id, expected_identity):
    """True unless herdr positively reports a DIFFERENT agent occupying the
    pane. ``agent_session is None`` only means "nothing contradicts us" —
    it is NOT proof of liveness; that comes from the process lease."""
    for pane in snapshot.get("panes", []):
        if pane.get("pane_id") != pane_id or pane.get("tab_id") != tab_id:
            continue
        agent_session = pane.get("agent_session")
        if agent_session is not None and agent_session.get("value") != expected_identity:
            return False
        return True
    return False  # pane no longer exists at all


# ---------------------------------------------------------------------------
# Process lease: PID + process start time, written by the exec-wrapper
# supervisor AFTER herdr runs it in the pane, BEFORE it execs into the real
# command. Because exec() replaces the process image without changing the
# PID, this identity stays valid for the real command's entire lifetime —
# and goes stale the instant it exits back to an idle shell (a NEW process
# with a different PID/start time, or no process at all).
# ---------------------------------------------------------------------------


def _lease_key(owner_key):
    return f"{owner_key}.lease"


def _pending_key(owner_key):
    return f"{owner_key}.pending"


def write_pending_launch(cache_dir, owner_key, command, env=None):
    cache.write_cache(cache_dir, _pending_key(owner_key), {"command": command, "env": env or {}})


def read_pending_launch(cache_dir, owner_key):
    return cache.read_cache(cache_dir, _pending_key(owner_key))


def write_lease(cache_dir, owner_key, pid, start):
    cache.write_cache(cache_dir, _lease_key(owner_key), {"pid": pid, "start": start})


def process_identity(pid):
    """A string identifying *this specific* running process (PID reused by
    the OS later will have a different start time), or None if not running."""
    try:
        proc = subprocess.run(
            ["ps", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True, timeout=5
        )
    except (subprocess.TimeoutExpired, OSError):
        return None
    if proc.returncode != 0:
        return None
    output = proc.stdout.strip()
    return output or None


def _lease_is_alive(cache_dir, owner_key):
    lease = cache.read_cache(cache_dir, _lease_key(owner_key))
    if not lease:
        return False
    pid, expected_start = lease.get("pid"), lease.get("start")
    if not pid or not expected_start:
        return False
    return process_identity(pid) == expected_start


def _mapping_is_live(cache_dir, owner_key, snapshot, mapping, expected_identity):
    launch_id = mapping.get("launch_id")
    if mapping.get("owner_key") != owner_key or not isinstance(launch_id, str) or not re.fullmatch(r"run_[0-9a-f]{32}", launch_id):
        return False
    return (
        _workspace_alive(snapshot, mapping.get("workspace_id"))
        and _tab_alive(snapshot, mapping.get("workspace_id"), mapping.get("tab_id"))
        and _pane_matches_identity(snapshot, mapping.get("tab_id"), mapping.get("pane_id"), expected_identity)
        and _lease_is_alive(cache_dir, launch_id)
    )


# ---------------------------------------------------------------------------
# Locking: fcntl advisory locks instead of age-based reaping. The OS
# releases a flock automatically when its holder's file descriptors close
# for ANY reason (clean exit, crash, kill -9), so a dead holder can never
# wedge this open — there is no "stale after N seconds" heuristic to tune
# or get wrong.
# ---------------------------------------------------------------------------


def _with_lock(cache_dir, lock_key, fn, timeout=_LOCK_WAIT_SECONDS):
    os.makedirs(cache_dir, mode=0o700, exist_ok=True)
    lock_path = os.path.join(cache_dir, f"{lock_key}.lock")
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        deadline = time.time() + timeout
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.time() > deadline:
                    raise LaunchFailed(f"timed out waiting for a concurrent operation on {lock_key}")
                time.sleep(0.05)
        return fn()
    finally:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)


def ensure_workspace(cache_dir, label, cwd, timeout, snapshot=None):
    """Return a live workspace_id for *label*, reusing our own prior record
    only if the live snapshot still has it (never claims an unrelated
    same-label workspace it didn't create). Fenced so two concurrent opens
    cannot each create their own duplicate workspace."""
    key = _mapping_key("workspace", label)

    def _do():
        snap = snapshot if snapshot is not None else _snapshot(timeout)
        cached = cache.read_cache(cache_dir, key)
        if cached and _workspace_alive(snap, cached["workspace_id"]):
            return cached["workspace_id"]
        result = _run_herdr(
            ["herdr", "workspace", "create", "--cwd", cwd, "--label", label, "--no-focus"], timeout
        )
        # herdr api schema: workspace create -> {type, workspace:{workspace_id,...}, tab:{...}, root_pane:{...}}
        workspace_id = result["workspace"]["workspace_id"]
        cache.write_cache(cache_dir, key, {"workspace_id": workspace_id})
        return workspace_id

    return _with_lock(cache_dir, key, _do, timeout=timeout)


def _wrapper_command(cache_dir, owner_key, python_executable):
    return [python_executable, _BRIDGE_MAIN_PATH, "--run-session", owner_key, "--cache-dir", cache_dir]


# Bounded startup handshake: the exec-wrapper supervisor needs a moment
# after `herdr pane run` to actually start and register its PID+start-time
# lease. ~4s total (verified live startup is not instant); this only polls
# our own lease file — it never resends the command, which could otherwise
# feed extra input to a TUI that started slowly but did come up.
_HANDSHAKE_ATTEMPTS = 40
_HANDSHAKE_INTERVAL_SECONDS = 0.1


def _await_lease(cache_dir, owner_key):
    for _ in range(_HANDSHAKE_ATTEMPTS):
        if _lease_is_alive(cache_dir, owner_key):
            return True
        time.sleep(_HANDSHAKE_INTERVAL_SECONDS)
    return False


def _focus_and_verify(tab_id, timeout):
    """Focus *tab_id*, then read back a FRESH snapshot to confirm it
    actually became focused — never trust the focus call's own exit code
    as proof, and never focus an idle shell based on agent_session=None."""
    _run_herdr(["herdr", "tab", "focus", tab_id], timeout)  # structured JSON (result.type=tab_info)
    fresh = _snapshot(timeout)
    if fresh.get("focused_tab_id") != tab_id:
        raise LaunchFailed(f"tab {tab_id!r} did not become focused")
    return fresh


def _create_tab_and_run(
    cache_dir, owner_key, workspace_id, cwd, tab_label, command, identity, timeout, *, env=None, python_executable=None
):
    """Create a tab/pane and launch *command* in it via a tiny exec-wrapper
    supervisor (so we get a real PID+start lease for liveness fencing).
    Never reports created without: a live process lease (bounded startup
    handshake), the tab/workspace present in a fresh snapshot, AND a fresh
    focus readback confirming it."""
    # A stable owner key would let a delayed older wrapper consume this
    # launch's descriptor, or its old live lease acknowledge our new pane.
    launch_id = "run_" + uuid.uuid4().hex
    write_pending_launch(cache_dir, launch_id, command, env)
    wrapper = _wrapper_command(cache_dir, launch_id, resolve_python_executable(python_executable))

    result = _run_herdr(
        ["herdr", "tab", "create", "--workspace", workspace_id, "--cwd", cwd, "--label", tab_label, "--no-focus"],
        timeout,
    )
    # herdr api schema: tab create -> {type, tab:{tab_id,...}, root_pane:{pane_id,...}}
    tab_id = result["tab"]["tab_id"]
    pane_id = result["root_pane"]["pane_id"]

    # A freshly created OWNED pane's shell can already have a prefilled
    # command line (verified live: a stray "mkcd" sitting there made our
    # command append into "mkcd<our command>" and fail). Clear it with one
    # ctrl+u on this exact pane we just created — never on a reused or
    # unrelated pane, and never repeated.
    _run_herdr(["herdr", "pane", "send-keys", pane_id, "ctrl+u"], timeout, allow_empty_success=True)

    # herdr pane run executes a shell command: our own argv must be
    # pre-quoted into exactly one safe token, the same reasoning as the SSH
    # remote-command boundary in transport.py (paths/labels may contain
    # spaces or shell metacharacters). Verified live: this call succeeds
    # with exit 0 and EMPTY stdout/stderr — there is no JSON envelope here.
    # A leading absolute-path slash activates the user's interactive zsh
    # slash picker; a shell builtin prefix avoids that widget entirely.
    _run_herdr(["herdr", "pane", "run", pane_id, "command " + shlex.join(wrapper)], timeout, allow_empty_success=True)

    if not _await_lease(cache_dir, launch_id):
        raise LaunchFailed(f"launch supervisor for {launch_id!r} did not register a live process lease")

    mapping = {"workspace_id": workspace_id, "tab_id": tab_id, "pane_id": pane_id, "session_id": identity, "owner_key": owner_key, "launch_id": launch_id}
    cache.write_cache(cache_dir, owner_key, mapping)

    fresh = _focus_and_verify(tab_id, timeout)
    if not (_workspace_alive(fresh, workspace_id) and _tab_alive(fresh, workspace_id, tab_id)):
        raise LaunchFailed(f"created tab {tab_id!r} did not appear in a fresh snapshot")

    return {"action": "created", "workspace_id": workspace_id, "tab_id": tab_id, "pane_id": pane_id}


def open_session(connection, profile, session_id, config):
    validate_cli_profile(profile)
    cache_dir = config["cache_dir"]
    timeout = config.get("ssh_timeout_seconds", _DEFAULT_TIMEOUT)
    label = config.get("workspace_label", "Hermes Sessions")
    owner_key = _mapping_key("session", connection["id"], profile, session_id)

    if connection.get("kind") == "local":
        root = _local_launch_root(config)
        _local_preflight(root, profile, session_id)
        env = {"HERMES_HOME": root}
    else:
        alias = (config.get("ssh_aliases") or {}).get(connection["id"])
        if connection.get("kind") == "remote" and not alias:
            raise transport.UnsupportedRoute(
                f"connection {connection['id']!r} has no configured ssh_alias"
            )
        _remote_preflight(connection, alias, profile, session_id, timeout)
        env = None

    def _do():
        snap = _snapshot(timeout)
        cached = cache.read_cache(cache_dir, owner_key)
        if cached and _mapping_is_live(cache_dir, owner_key, snap, cached, session_id):
            _focus_and_verify(cached["tab_id"], timeout)
            return {
                "ok": True,
                "action": "focused",
                "workspace_id": cached["workspace_id"],
                "tab_id": cached["tab_id"],
                "pane_id": cached["pane_id"],
            }

        local_cwd = os.path.expanduser("~")
        workspace_id = ensure_workspace(cache_dir, label, local_cwd, timeout, snapshot=snap)
        command = build_resume_command(connection, profile, session_id, config)
        tab_label = f"{connection.get('label', connection['id'])}:{profile}:{session_id[:8]}"
        result = _create_tab_and_run(
            cache_dir, owner_key, workspace_id, local_cwd, tab_label, command, session_id, timeout,
            env=env, python_executable=config.get("python"),
        )
        return {"ok": True, **result}

    return _with_lock(cache_dir, owner_key, _do, timeout=timeout)


def _validate_explicit_path(value, field="path"):
    if (not isinstance(value, str) or not value.startswith("/") or len(value.encode("utf-8")) > 4096
            or re.search(r"[\x00-\x1f\x7f-\x9f$`~]", value)
            or any(p in (".", "..") for p in value.split("/"))):
        raise ValueError(f"{field} must be an absolute literal path without traversal or expansion")
    return value


def _validate_draft_scope(connection, profile, cwd, config):
    from bridge.sanitize import validate_identifier
    validate_identifier(connection.get("id"), "connection_id")
    validate_cli_profile(profile)
    _validate_explicit_path(cwd, "cwd")
    executable = connection.get("remoteHermesPath") if connection.get("kind") != "local" else config.get("hermes_executable")
    if executable not in (None, "hermes"):
        _validate_explicit_path(executable, "hermes_executable")


_DRAFT_PREFLIGHT_SOURCE = '''import json, os, sys
p = json.load(sys.stdin)
root = os.path.expanduser("~/.hermes")
profile = p["profile"]
home = root if profile == "default" else os.path.join(root, "profiles", profile)
print(json.dumps({"ok": bool(os.path.isfile(os.path.join(root, "state.db")) and os.path.isfile(os.path.join(home, "state.db")) and os.path.isdir(p["cwd"]))}))
'''


def _remote_draft_preflight(connection, alias, profile, cwd, timeout):
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", _DRAFT_PREFLIGHT_SOURCE])
    result = transport.run_probe_over_ssh(argv, {"profile": profile, "cwd": cwd}, timeout)
    if not result.get("ok"):
        raise InvalidTarget("remote profile or cwd does not exist")


def open_new_session(connection, profile, cwd, config):
    """Open a NEW unpersisted TUI draft, never a fabricated stored owner.

    Every explicit request gets its own draft key and existing per-launch
    supervisor nonce. Drafts are never reused as a real session mapping.
    """
    _validate_draft_scope(connection, profile, cwd, config)
    cache_dir = config["cache_dir"]
    timeout = config.get("ssh_timeout_seconds", _DEFAULT_TIMEOUT)
    command = [config.get("hermes_executable", "hermes"), "-p", profile]
    command += ["--tui", "--in", cwd]
    if connection.get("kind") == "local":
        root = _local_launch_root(config)
        if profile not in discover_profile_homes(root) or not os.path.isdir(cwd):
            raise InvalidTarget("no such profile home or cwd")
        env = {"HERMES_HOME": root}
        pane_cwd = cwd
    else:
        alias = (config.get("ssh_aliases") or {}).get(connection["id"])
        if connection.get("kind") == "remote" and not alias:
            raise transport.UnsupportedRoute("remote connection has no ssh alias")
        _remote_draft_preflight(connection, alias, profile, cwd, timeout)
        command[0] = connection.get("remoteHermesPath") or "hermes"
        command = [*_REMOTE_LAUNCH_ENV, *command]
        command = transport.build_ssh_cli_argv(connection, alias, timeout, command, pty=True)
        env = None
        pane_cwd = os.path.expanduser("~")
    draft_id = "draft_" + uuid.uuid4().hex
    owner_key = _mapping_key("draft", connection["id"], profile, draft_id)

    def _do():
        snap = _snapshot(timeout)
        workspace_id = ensure_workspace(cache_dir, config.get("workspace_label", "Hermes Sessions"), pane_cwd, timeout, snapshot=snap)
        result = _create_tab_and_run(
            cache_dir, owner_key, workspace_id, pane_cwd, f"{connection['id']}:{profile}:new", command, None, timeout,
            env=env, python_executable=config.get("python"),
        )
        mapping = cache.read_cache(cache_dir, owner_key)
        if mapping is None:
            raise LaunchFailed("draft launch mapping was not persisted")
        mapping.update({"draft_id": draft_id, "connection_id": connection["id"], "profile": profile, "cwd": cwd})
        cache.write_cache(cache_dir, owner_key, mapping)
        return {"ok": True, **result, "draft": True, "draft_id": draft_id, "id": None}

    return _with_lock(cache_dir, owner_key, _do, timeout=timeout)


def _default_local_root():
    return os.environ.get("HERMES_HOME") or os.path.expanduser("~/.hermes")


def _local_launch_root(config):
    root = os.path.expanduser(config.get("local_hermes_home") or _default_local_root())
    _validate_explicit_path(root, "local_hermes_home")
    if root != root.strip():
        raise InvalidTarget("local_hermes_home must not contain surrounding whitespace")
    # Core strips a profile-shaped env home to its common root for -p.
    # Reject it rather than preflighting one DB and launching another.
    if os.path.basename(os.path.dirname(root.rstrip(os.sep))) == "profiles":
        raise InvalidTarget("local_hermes_home must be the common root, not a named profile home")
    return root


def open_manager(executable, config_path, config, python_executable=None):
    cache_dir = config["cache_dir"]
    timeout = config.get("ssh_timeout_seconds", _DEFAULT_TIMEOUT)
    label = config.get("workspace_label", "Hermes Sessions")
    owner_key = _mapping_key(*_MANAGER_OWNER)
    # Explicit request field > config > HERMES_SESSIONS_PYTHON env >
    # sys.executable — never the herdr-server's own bare "python3", which
    # may resolve to an incompatible system interpreter (see
    # docs/integration-notes.md). Propagated to BOTH the exec-wrapper
    # supervisor and the regular native child's own environment, so a
    # child that later shells back into bridge/main.py sees it too.
    resolved_python = resolve_python_executable(python_executable or config.get("python"))

    def _do():
        snap = _snapshot(timeout)
        cached = cache.read_cache(cache_dir, owner_key)
        if cached and _mapping_is_live(cache_dir, owner_key, snap, cached, "manager"):
            _focus_and_verify(cached["tab_id"], timeout)
            return {
                "ok": True,
                "action": "focused",
                "workspace_id": cached["workspace_id"],
                "tab_id": cached["tab_id"],
                "pane_id": cached["pane_id"],
            }

        local_cwd = os.path.expanduser("~")
        workspace_id = ensure_workspace(cache_dir, label, local_cwd, timeout, snapshot=snap)
        # Regular interactive UI launch — must NOT pass --herdr, which would
        # make the native binary re-enter this manager-launch codepath.
        command = [executable]
        if config_path:
            command += ["--config", config_path]
        result = _create_tab_and_run(
            cache_dir, owner_key, workspace_id, local_cwd, label, command, "manager", timeout,
            env={"HERMES_SESSIONS_PYTHON": resolved_python},
            python_executable=resolved_python,
        )
        return {"ok": True, **result}

    return _with_lock(cache_dir, owner_key, _do, timeout=timeout)

"""Host routing and transport: local in-process probe calls, or a bounded SSH
subprocess that ships a fixed, self-contained Python bootstrap and exchanges
exactly one JSON request/response pair over stdin/stdout.

Untrusted payload (the JSON request) always travels via stdin. OpenSSH
joins trailing command-line arguments with plain spaces and re-parses them
in the remote user's shell, so the remote command is always collapsed into
exactly one argv element via shlex.join — never multiple raw arguments,
and never a string built by naive interpolation of request data.
"""

import hashlib
import json
import os
import re
import shlex
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

from bridge import cache

_BRIDGE_DIR = Path(__file__).resolve().parent
_BUNDLE_MODULES = (
    "sanitize.py", "homes.py", "projects.py", "dbquery.py", "conversations.py",
    "history.py", "activity.py", "usage.py", "probe.py",
)
_CROSS_IMPORT_RE = re.compile(r"^(from|import)\s+bridge\.")
_PATH_SHIM_RE = re.compile(r"^if __package__ in \(None, \"\"\):$")

_bootstrap_source_cache: Optional[str] = None


class UnsupportedRoute(Exception):
    """A connection cannot be reached safely (e.g. a remote/url kind with no
    registered SSH alias) — report this, never fall back to decrypting
    Desktop credentials."""


class HostUnreachable(Exception):
    """SSH transport itself failed (timeout, auth, network). Message is
    sanitized: never includes raw stderr or token-bearing text. ``kind`` is
    one of FAILURE_KINDS (round 12: the host strip's reason)."""

    def __init__(self, message, kind="unreachable"):
        super().__init__(message)
        self.kind = kind if kind in FAILURE_KINDS else "other"


FAILURE_KINDS = ("auth", "timeout", "unreachable", "version", "other")
# Matched against ssh/remote stderr only to pick a kind; the text itself is
# never copied into a message.
_KIND_PATTERNS = (
    ("auth", re.compile(r"Permission denied|Authentication failed|Too many authentication failures|"
                        r"Host key verification failed|REMOTE HOST IDENTIFICATION HAS CHANGED", re.I)),
    ("timeout", re.compile(r"Operation timed out|Connection timed out", re.I)),
    ("unreachable", re.compile(r"Could not resolve hostname|Connection refused|No route to host|"
                               r"Network is unreachable|Connection closed by|Connection reset", re.I)),
    ("version", re.compile(r"SyntaxError|python3: (command )?not found|python3: No such file", re.I)),
)
_KIND_MESSAGES = {
    "auth": "ssh authentication failed (check keys / host key with plain ssh)",
    "timeout": "ssh connection timed out",
    "unreachable": "host unreachable",
    "version": "remote python3 missing or too old for the probe",
}


def classify_failure(stderr):
    """The failure kind for a transport-level failure's stderr."""
    text = stderr if isinstance(stderr, str) else ""
    for kind, pattern in _KIND_PATTERNS:
        if pattern.search(text):
            return kind
    return "other"


@dataclass
class Route:
    kind: str  # "local" or "ssh"
    argv: Optional[list] = None


def build_remote_bootstrap_source():
    """Concatenate the stdlib-only probe modules into one self-contained
    script, suitable for ``python3 -c <source>`` on a host with no bridge/
    package installed. Strips only this package's own cross-file imports
    and the local sys.path shim (irrelevant once bundled into one file)."""
    global _bootstrap_source_cache
    if _bootstrap_source_cache is not None:
        return _bootstrap_source_cache
    parts = []
    for name in _BUNDLE_MODULES:
        text = (_BRIDGE_DIR / name).read_text(encoding="utf-8")
        lines = text.splitlines()
        kept = []
        skip_next = 0
        in_cross_import_parens = False
        for line in lines:
            if in_cross_import_parens:
                if line.rstrip().endswith(")"):
                    in_cross_import_parens = False
                continue
            if skip_next:
                skip_next -= 1
                continue
            stripped = line.strip()
            if _CROSS_IMPORT_RE.match(stripped):
                if stripped.endswith("(") and not stripped.endswith(")"):
                    in_cross_import_parens = True
                continue
            if _PATH_SHIM_RE.match(stripped):
                skip_next = 1  # also drop the sys.path.insert(...) body line
                continue
            kept.append(line)
        parts.append("\n".join(kept))
    _bootstrap_source_cache = "\n\n".join(parts)
    return _bootstrap_source_cache


def _validate_host(host):
    if not host or not isinstance(host, str) or host.startswith("-"):
        raise ValueError(f"refusing option-like SSH target: {host!r}")
    return host


# ControlMaster options for this process's own ssh invocations, set once per
# bridge request by configure_multiplexing (None = plain connections, the
# historical behaviour every caller that never configures keeps).
_MULTIPLEX = None
# sun_path is 104 bytes on macOS; ssh appends ".XXXXXXXXXXXXXXXX" while
# binding, and %C expands to 40 hex characters.
_SOCKET_PATH_BUDGET = 100


def control_dir(config):
    return config.get("ssh_control_dir") or f"/tmp/hs-cm-{os.geteuid()}"


def _private_socket_dir(path):
    import stat as stat_mod
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        try:
            os.mkdir(path, 0o700)
            os.chmod(path, 0o700)
            st = os.lstat(path)
        except OSError:
            return False
    except OSError:
        return False
    return (stat_mod.S_ISDIR(st.st_mode) and not stat_mod.S_ISLNK(st.st_mode)
            and st.st_uid == os.geteuid() and stat_mod.S_IMODE(st.st_mode) & 0o077 == 0)


# Why reuse is off, for the visible note: "disabled" is the user's own choice
# and stays silent; the others mean a speed-up was lost.
_MUX_NOTES = {
    "invalid_dir": "SSH 接続の再利用を停止中: ソケット用ディレクトリ {dir} が使えません (絶対パス・短いパスが必要です)",
    "unsafe_dir": "SSH 接続の再利用を停止中: ソケット用ディレクトリ {dir} が安全ではありません"
                  " (自分の所有・0700・シンボリックリンク不可)",
}
# A mux client inherits no keep-alive from ConnectTimeout: without these a
# master whose TCP died (sleep, Wi-Fi change) hangs every call to the timeout.
_KEEPALIVE = ["-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=2"]


def multiplex_status(config):
    """``(options, reason)``: ``-o`` options for connection reuse, or None
    with why (``disabled`` / ``invalid_dir`` / ``unsafe_dir``).

    The master that ControlPersist backgrounds is daemonized by ssh into its
    own session, so killing a bridge request's process group on timeout
    ends only that request's mux client, never the shared master.
    """
    if not config or config.get("ssh_control_master", True) is not True:
        return None, "disabled"
    path = control_dir(config)
    if (not os.path.isabs(path) or any(ch.isspace() or ch == "%" for ch in path)
            or len(path) + len("/cm-") + 40 + 17 > _SOCKET_PATH_BUDGET):
        return None, "invalid_dir"
    if not _private_socket_dir(path):
        return None, "unsafe_dir"
    return ["-o", "ControlMaster=auto", "-o", f"ControlPath={path}/cm-%C", "-o", "ControlPersist=300",
            *_KEEPALIVE], None


def multiplex_options(config):
    return multiplex_status(config)[0]


_MUX_STATE = {"enabled": False, "reason": "disabled", "dir": None}
_HEALTH_DIR = None


def configure_multiplexing(config):
    global _MULTIPLEX, _HEALTH_DIR
    if config:
        _MULTIPLEX, reason = multiplex_status(config)
        _MUX_STATE.update(enabled=_MULTIPLEX is not None, reason=reason, dir=control_dir(config))
        _HEALTH_DIR = config.get("cache_dir") or None
    else:
        _MULTIPLEX, _HEALTH_DIR = None, None
        _MUX_STATE.update(enabled=False, reason="disabled", dir=None)
    return _MULTIPLEX


def mux_note_for(reason, path):
    template = _MUX_NOTES.get(reason)
    return template.format(dir=path) if template else None


def multiplex_note():
    """``{enabled, reason, note}`` for the current request; ``note`` is a
    one-line Japanese message only when reuse was lost unexpectedly."""
    return {"enabled": _MUX_STATE["enabled"], "reason": _MUX_STATE["reason"],
            "note": mux_note_for(_MUX_STATE["reason"], _MUX_STATE["dir"])}


class multiplexing:
    """Scope connection reuse to one request: ``with multiplexing(config):``."""

    def __init__(self, config):
        self.config = config

    def __enter__(self):
        self.previous = (_MULTIPLEX, _HEALTH_DIR, dict(_MUX_STATE))
        try:
            return configure_multiplexing(self.config)
        except Exception:  # noqa: BLE001 - reuse is an optimisation, never a failure
            return configure_multiplexing(None)

    def __exit__(self, exc_type, exc, tb):
        global _MULTIPLEX, _HEALTH_DIR
        _MULTIPLEX, _HEALTH_DIR, state = self.previous
        _MUX_STATE.clear()
        _MUX_STATE.update(state)
        return False


def multiplex_options_in_effect():
    return list(_MULTIPLEX) if _MULTIPLEX else None


def ssh_prefix_argv(connection, alias, timeout_seconds, pty=False):
    """Fixed ``ssh ... <target>`` argv for *connection*, with no remote
    command yet appended. Prefers *alias* (a pre-configured ``ssh_aliases``
    entry whose own ssh config already carries identity/port/proxy
    options); falls back to raw registry fields, validated. *pty* adds
    ``-t`` (needed for an interactive TUI resume; never used for the
    one-shot JSON probe/CLI mutation paths, which have no terminal)."""
    base = ["ssh", "-o", "BatchMode=yes", "-o", f"ConnectTimeout={timeout_seconds}"] + (_MULTIPLEX or [])
    if pty:
        base = base + ["-t"]
    if alias:
        return base + [_validate_host(alias)]
    host = _validate_host(connection.get("host"))
    user = connection.get("user")
    target = f"{user}@{host}" if user else host
    extra = []
    port = connection.get("port")
    if port:
        extra += ["-p", str(port)]
    key_path = connection.get("keyPath")
    if key_path:
        extra += ["-i", os.path.expanduser(key_path)]
    return base + extra + [target]


# OpenSSH does NOT shell-quote trailing command arguments: it joins them
# with plain spaces and hands the result to the remote user's shell
# (`sh -c "<joined>"`). A Python subprocess argv list is therefore NOT
# enough — the remote shell still re-tokenizes the joined string. The only
# safe fix is to pre-quote everything ourselves into exactly one argv
# element using POSIX shell quoting (shlex.join), so the remote shell's
# re-parse reconstructs the identical tokens, including any `$()`/`;`/
# backtick text as inert literal characters inside single quotes.
#
# Fixed (non-interpolated) PATH prelude: SSH's non-login shell often lacks
# the user's usual PATH, so `hermes` installed under ~/.local/bin or ~/bin
# would not resolve. `$HOME`/`$PATH` here are deliberately left unquoted so
# the REMOTE shell expands them at run time; this text is a constant we
# control, never built from request data.
_REMOTE_PATH_PRELUDE = 'PATH="$HOME/.local/bin:$HOME/bin:$PATH"'


def build_ssh_cli_argv(connection, alias, timeout_seconds, remote_argv, pty=False):
    """SSH argv that runs a fixed, already-built remote command list (e.g.
    an existing ``hermes sessions ...`` CLI invocation, or an interactive
    ``hermes --tui --resume`` with *pty*) as a single, safely quoted shell
    command — never multiple trailing argv elements, which OpenSSH would
    re-join unquoted for the remote shell."""
    remote_command = f"{_REMOTE_PATH_PRELUDE} {shlex.join(list(remote_argv))}"
    return ssh_prefix_argv(connection, alias, timeout_seconds, pty=pty) + [remote_command]


def build_ssh_argv(connection, alias, timeout_seconds):
    """SSH argv that runs our fixed, self-contained probe bootstrap via
    ``python3 -c``; the per-request JSON payload travels separately over
    stdin (see run_probe_over_ssh), never embedded in this command line."""
    bootstrap = build_remote_bootstrap_source()
    return build_ssh_cli_argv(connection, alias, timeout_seconds, ["python3", "-c", bootstrap])


def resolve_route(connection, config):
    """Pick how to reach *connection*: local in-process, or a fixed SSH argv.

    A remote/url-kind connection with no alias is an actionable
    UnsupportedRoute, never a silent attempt to decrypt Desktop credentials.
    """
    if connection.get("kind") == "local":
        return Route(kind="local")
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    timeout = config.get("ssh_timeout_seconds", 12)
    if connection.get("kind") == "remote" and not alias:
        raise UnsupportedRoute(
            f"connection {connection['id']!r} has no configured ssh_alias; "
            "cannot route to it without decrypting Desktop credentials"
        )
    argv = build_ssh_argv(connection, alias, timeout)
    return Route(kind="ssh", argv=argv)


_CONTROL_TIMEOUT = 3


def _control_argv(argv, command):
    """``ssh <same options> -O <command> <same target>``: the same options
    make ``%C`` name this host's own socket, never another host's."""
    return [argv[0], *argv[1:-2], "-O", command, argv[-2]]


def _uses_our_socket(argv):
    return bool(_MULTIPLEX) and len(argv) >= 3 and any(
        isinstance(a, str) and a.startswith("ControlPath=") for a in argv[1:-2])


def _drop_dead_master(argv):
    """After a timeout: if this host's master answers locally, ask it to stop
    accepting new sessions so the next call connects fresh. True when a master
    was stopped. `-O exit` would also cut live ACP turns riding the master."""
    try:
        check = subprocess.run(_control_argv(argv, "check"), capture_output=True, text=True,
                               timeout=_CONTROL_TIMEOUT, stdin=subprocess.DEVNULL)
        if check.returncode != 0:
            return False
        subprocess.run(_control_argv(argv, "stop"), capture_output=True, text=True,
                       timeout=_CONTROL_TIMEOUT, stdin=subprocess.DEVNULL)
        return True
    except (OSError, subprocess.SubprocessError):
        return False


def health_key(target):
    return hashlib.sha256(json.dumps(["ssh-health", 1, target]).encode()).hexdigest()


def read_health(cache_dir, target):
    if not cache_dir or not isinstance(target, str):
        return None
    record = cache.read_cache(cache_dir, health_key(target))
    return record if isinstance(record, dict) else None


def _record_health(argv, ok, latency=None, error=None, reset=False):
    """Per-target counters for diagnostics: latency/time/short error only,
    never the remote command, payload or stderr. Never fails the call."""
    if not _HEALTH_DIR or len(argv) < 2:
        return
    target = argv[-2]
    try:
        record = read_health(_HEALTH_DIR, target) or {}
        now = time.time()
        record["mux"] = bool(_uses_our_socket(argv))
        if ok:
            record.update(last_success_at=now, last_latency_ms=int(round(latency * 1000)))
        else:
            record.update(last_failure_at=now, last_error=error)
        if reset:
            record["master_resets"] = int(record.get("master_resets") or 0) + 1
            record["last_master_reset_at"] = now
        cache.write_cache(_HEALTH_DIR, health_key(target), record)
    except Exception:  # noqa: BLE001 - diagnostics are best effort
        pass


def _run_once(argv, payload, timeout):
    started = time.monotonic()
    proc = subprocess.run(argv, input=json.dumps(payload), capture_output=True, timeout=timeout, text=True)
    return proc, time.monotonic() - started


def run_probe_over_ssh(argv, payload, timeout):
    """Run *argv* (already a fixed, validated list), writing *payload* as the
    only data sent over stdin, and parse a JSON response from stdout.

    A nonzero exit with valid JSON on stdout is returned as-is (the probe's
    own reported error); a nonzero exit with no parseable JSON, or a
    timeout, is a transport failure (HostUnreachable) whose message never
    includes raw stderr. A timeout through a still-answering ControlMaster
    closes that host's master and retries once on a fresh connection."""
    reset = False
    try:
        try:
            proc, latency = _run_once(argv, payload, timeout)
        except subprocess.TimeoutExpired:
            if not (_uses_our_socket(argv) and _drop_dead_master(argv)):
                raise
            reset = True
            proc, latency = _run_once(argv, payload, timeout)
    except subprocess.TimeoutExpired as exc:
        message = (f"host did not respond within {timeout}s (stale SSH connection was reset; retry also timed out)"
                   if reset else f"host did not respond within {timeout}s")
        _record_health(argv, False, error=message, reset=reset)
        raise HostUnreachable(message, kind="timeout") from exc
    except OSError as exc:
        message = f"failed to start ssh: {exc.__class__.__name__}"
        _record_health(argv, False, error=message)
        raise HostUnreachable(message) from exc
    try:
        resp = json.loads(proc.stdout)
    except ValueError as exc:
        kind = classify_failure(proc.stderr)
        message = (f"{_KIND_MESSAGES[kind]} (exit {proc.returncode})" if kind in _KIND_MESSAGES
                   else f"host unreachable or probe failed (exit {proc.returncode})")
        _record_health(argv, False, error=message, reset=reset)
        raise HostUnreachable(message, kind=kind) from exc
    _record_health(argv, True, latency=latency, reset=reset)
    return resp

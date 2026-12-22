"""Every slash command one profile's gateway answers, for the input box's popup.

Hermes ACP's ``available_commands_update`` lists 14 built-ins, yet the
gateway dispatches every registry command, plugin command, quick command
and skill sent as a prompt. This asks Hermes itself: the installed launcher
(``<root>/.hermes/bin/hermes``) prints its interpreter and bootstrap with
``--print-runtime-command``; the bootstrap up to ``runpy.run_module`` is
reused to run PROBE (the hsm collector's approach) with ``HERMES_HOME`` set
to the profile's home, and its ``{"kind": "command", ...}`` lines are parsed
and re-validated here.

Platform ``local``: an ACP session is a gateway session on
``Platform.LOCAL`` (source ``acp`` is a policy label, not a platform), so
the gateway's per-platform skill filter (``skills.platform_disabled``) uses
``local`` when it dispatches the box's prompt. ``_is_gateway_available``
takes no platform at all.

Stdlib only and free of package imports: the same file runs on remote hosts
as ``python3 -c <this source>`` with the profile on stdin (REMOTE_SOURCE).
"""

import json
import os
import re
import shutil
import signal
import subprocess
import sys

PLATFORM = "local"
SOURCES = ("builtin", "plugin", "quick", "skill")
# Never offered: yolo flips a standing approval bypass and approvals sets the
# standing approval mode; approve/deny answer approvals (the box has its own
# one-time modal); restart restarts the gateway; update/login/topup change
# the installation or billing.
EXCLUDED = frozenset({"yolo", "approvals", "approve", "deny", "restart", "update", "login", "topup"})
# Refused by the bridge's prompt op even when typed by hand.
REFUSED = frozenset({"yolo", "approvals", "approve", "deny", "restart"})
MAX_ITEMS = 1000
MAX_OUTPUT_BYTES = 2_000_000
MAX_DESC_CHARS = 160
MAX_HINT_CHARS = 80
MAX_ALIASES = 16
RUNTIME_TIMEOUT_SECONDS = 30
PROBE_TIMEOUT_SECONDS = 90
_MAX_HOPS = 8
_NAME_RE = re.compile(r"[a-z0-9_-]{1,64}\Z")
_PROFILE_RE = re.compile(r"[a-z0-9][a-z0-9_-]{0,63}\Z")
_CONTROL_RE = re.compile("[\x00-\x1f\x7f-\x9f​-‏ -‮⁦-⁩﻿]")
_ESCAPE_RE = re.compile(r"\x1b(\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(\x07|\x1b\\)?|.)")
_LAUNCHER_RE = re.compile(r"/\.hermes/bin/hermes\Z")

PROBE = r'''
import json
def row(name, args, desc, src, aliases=()):
    print(json.dumps({"kind": "command", "name": name, "args": args or "",
                      "desc": (desc or "").split("\n")[0][:160], "src": src,
                      "aliases": list(aliases or ())}, ensure_ascii=False), flush=True)
from hermes_cli.commands import COMMAND_REGISTRY, _is_gateway_available, _resolve_config_gates, _iter_plugin_command_entries
gates = _resolve_config_gates()
for c in COMMAND_REGISTRY:
    if _is_gateway_available(c, gates):
        row(c.name, c.args_hint, c.describe(), "builtin", c.aliases)
try:
    from hermes_cli.config import read_raw_config
    for k, v in (read_raw_config().get("quick_commands") or {}).items():
        row(k, "", (v.get("description") or v.get("command")) if isinstance(v, dict) else str(v), "quick")
except Exception:
    pass
for name, desc, args in _iter_plugin_command_entries():
    row(name, args, desc, "plugin")
try:
    from agent.skill_commands import get_skill_commands
    try:
        from agent.skill_utils import get_disabled_skill_names
        off = get_disabled_skill_names(platform=PLATFORM)
    except Exception:
        off = set()
    for k, v in get_skill_commands().items():
        if v.get("name") not in off:
            row(k.lstrip("/"), "", v.get("description"), "skill")
except Exception:
    pass
'''


class ProbeError(Exception):
    """The full list could not be gathered; the caller falls back."""


def clean_text(value, limit):
    """One display line: escapes and control characters out, cut to *limit*."""
    if not isinstance(value, str):
        return ""
    text = _CONTROL_RE.sub(" ", _ESCAPE_RE.sub("", value))
    text = " ".join(text.split())
    return text if len(text) <= limit else text[:limit - 1] + "…"


def parse_probe_lines(lines):
    """(items, aliases) from probe output lines. Items are
    ``{name, desc, hint, src}`` in probe order, first name wins, at most
    MAX_ITEMS; *aliases* maps a valid alias to its command name. Anything
    malformed is dropped, never repaired."""
    items, seen, aliases = [], set(), {}
    for line in lines:
        if not isinstance(line, str) or not line.startswith("{"):
            continue
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if not isinstance(row, dict) or row.get("kind") != "command":
            continue
        name, src = row.get("name"), row.get("src")
        if not isinstance(name, str) or not _NAME_RE.match(name) or src not in SOURCES:
            continue
        raw_aliases = row.get("aliases") if isinstance(row.get("aliases"), list) else []
        for alias in raw_aliases[:MAX_ALIASES]:
            if isinstance(alias, str) and _NAME_RE.match(alias):
                aliases.setdefault(alias, name)
        if name in seen or len(items) >= MAX_ITEMS:
            continue
        seen.add(name)
        items.append({"name": name, "desc": clean_text(row.get("desc"), MAX_DESC_CHARS),
                      "hint": clean_text(row.get("args"), MAX_HINT_CHARS), "src": src})
    return items, aliases


def find_launcher(candidates):
    """The installed launcher (realpath ``.../.hermes/bin/hermes``) reached
    from *candidates*, following ``exec /path/hermes`` wrappers depth first
    (a wrapper is followed before the next candidate is tried); None."""
    todo, seen, hops = [c for c in candidates if c], set(), 0
    while todo and hops < _MAX_HOPS * 4:
        hops += 1
        path = todo.pop(0)
        if path in seen or not os.path.isfile(path):
            continue
        seen.add(path)
        real = os.path.realpath(path)
        if _LAUNCHER_RE.search(real):
            return real
        try:
            with open(path, "rb") as f:
                head = f.read(4096).decode("utf-8", "replace")
        except OSError:
            continue
        todo[:0] = re.findall(r"(/[^\s\"'`;]*hermes)\b", head)
    return None


def _run(argv, timeout, env=None, cwd=None):
    """stdout (capped) of a bounded run in its own process group, which is
    killed on timeout; stdin is closed so nothing waits for input."""
    try:
        proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, env=env, cwd=cwd, start_new_session=True)
    except OSError as exc:
        raise ProbeError(f"could not start {os.path.basename(argv[0])}: {exc.__class__.__name__}") from exc
    try:
        out, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        proc.communicate()
        raise ProbeError(f"{os.path.basename(argv[0])} did not finish within {timeout}s") from None
    return out[:MAX_OUTPUT_BYTES].decode("utf-8", "replace")


def runtime_bootstrap(launcher, timeout=RUNTIME_TIMEOUT_SECONDS):
    """(interpreter argv, bootstrap prefix) from ``--print-runtime-command``:
    its last line is a JSON argv whose last element is the bootstrap source
    ending in ``runpy.run_module(...)``."""
    out = _run([launcher, "--print-runtime-command"], timeout)
    try:
        argv = json.loads(out.strip().splitlines()[-1])
        boot = argv[-1]
        if not (isinstance(argv, list) and len(argv) >= 2 and all(isinstance(a, str) for a in argv)):
            raise ValueError
        return argv[:-1], boot[: boot.index("runpy.run_module")]
    except (ValueError, IndexError, TypeError, AttributeError):
        raise ProbeError("unexpected --print-runtime-command output") from None


def run_probe(launcher, home, runtime_timeout=RUNTIME_TIMEOUT_SECONDS, probe_timeout=PROBE_TIMEOUT_SECONDS):
    """Probe output lines for the profile whose home is *home*."""
    if not os.path.isdir(home):
        raise ProbeError("profile home does not exist")
    interpreter, prefix = runtime_bootstrap(launcher, runtime_timeout)
    script = f"{prefix}\nPLATFORM = {PLATFORM!r}\n{PROBE}"
    env = {**os.environ, "HERMES_HOME": home, "HERMES_PLATFORM": PLATFORM}
    out = _run([*interpreter, script], probe_timeout, env=env, cwd=home)
    lines = [line for line in out.splitlines() if line.startswith('{"kind": "command"')]
    if not lines:
        raise ProbeError("the command probe printed nothing")
    return lines


def profile_home(root, profile):
    return root if profile == "default" else os.path.join(root, "profiles", profile)


def _remote_main():
    try:
        profile = json.load(sys.stdin).get("profile")
    except (ValueError, AttributeError):
        profile = None
    if not isinstance(profile, str) or not _PROFILE_RE.match(profile):
        print(json.dumps({"kind": "error", "error": "bad profile"}))
        return
    launcher = find_launcher([shutil.which("hermes"), os.path.expanduser("~/.local/bin/hermes")])
    if not launcher:
        print(json.dumps({"kind": "error", "error": "hermes launcher not found"}))
        return
    try:
        lines = run_probe(launcher, profile_home(os.path.expanduser("~/.hermes"), profile))
    except ProbeError as exc:
        print(json.dumps({"kind": "error", "error": str(exc)}))
        return
    items, aliases = parse_probe_lines(lines)
    by_name = {}
    for alias, name in aliases.items():
        by_name.setdefault(name, []).append(alias)
    for item in items:
        print(json.dumps({"kind": "command", "name": item["name"], "args": item["hint"], "desc": item["desc"],
                          "src": item["src"], "aliases": by_name.get(item["name"], [])}, ensure_ascii=False))


def _remote_source():
    with open(os.path.abspath(__file__), encoding="utf-8") as f:
        return f.read() + "\n_remote_main()\n"


# Run remotely via ``python3 -c`` there is no __file__ (and no need for it).
REMOTE_SOURCE = _remote_source() if "__file__" in globals() else None

"""The input box's long-lived session: ``bridge/main.py --acp``.

One bridge process per input-box thread. It keeps one ``hermes -p <profile>
acp`` (Agent Client Protocol: newline-delimited JSON-RPC 2.0 over stdio)
alive between turns, so follow-ups skip the plugin start-up and Hermes can
ask the user questions mid-turn.

Rust → bridge, one JSON op per stdin line::

    {"op":"open", connection_id, profile, resume_id | cwd, config_path?}   first, exactly once
    {"op":"prompt", "text", "images"?, "ref"?}   the typed text (+ pasted images); never argv, only this pipe;
                                   ``ref`` (1-64 chars [A-Za-z0-9_-]) is echoed on the receipts
                                   while a reply runs only ``/steer <text>`` is accepted
    {"op":"cancel"}
    {"op":"answer", "rid", "value" | "option_id" | "decline": true}
    {"op":"set_model", "value"}    one of the offered model values, idle only
    {"op":"close"}
    {"op":"fork"}                  r11: ACP ``session/fork`` of this session, idle only
    {"op":"btw", "text"}           r13: a side question: ``session/fork`` of this session, then
                                   ``session/prompt`` in the fork on this same process, idle only;
                                   streamed as ``btw_session`` ``btw_text`` ``btw_done`` (and
                                   ``ask`` with ``"btw": true``), never as box events
    {"op":"btw_cancel"}            r13: ``session/cancel`` of the running side question

Prewarm (round 11): the first op may instead be
``{"op":"warm", connection_id, profile, config_path?}``. The bridge then
starts ``hermes acp`` and runs ONLY ``initialize`` (no session/new, no
session/resume, no prompt: no session is created and no lease is touched),
emits ``{"ev":"warm"}`` and waits for ``open`` with the same
connection/profile/config_path, which continues on the same process. An
unclaimed warm process is killed (whole group) after
``acp_warm_idle_seconds`` (default 300); a failed start is ``warm_failed``.

Bridge → Rust, one normalized event per stdout line (``{"ev": ...}``):
``session`` ``ready`` ``commands`` ``text`` ``thought`` ``tool`` ``tool_done``
``title`` ``usage`` ``model`` ``ask`` ``done`` ``error`` and ``fallback`` (the agent
could not start; Rust re-runs the turn through ``--turn``).

Delivery receipts (round 9): ``{"ev":"sent","seq",ref?,steer?}`` once the
prompt was written to the agent's stdin; ``{"ev":"accepted","seq",ref?}``
on the agent's first update/question for it (a steer: when its request is
answered); ``done`` then carries the same ``seq``/``ref``. No receipt is
ever inferred: a connection that dies before ``accepted`` leaves it unknown,
and persistence is only what the next history read shows.

Hermes' stderr is plugin noise: it is drained continuously (or the child
blocks) and only its last line is kept, for errors. The whole process group
is killed on close, stdin EOF, turn timeout and idle timeout.
"""

import base64
import binascii
import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time

from bridge import config as config_mod
import shutil

from bridge import commands_probe, skills, transport, turn
from bridge.launch import _local_launch_root, _validate_explicit_path
from bridge.sanitize import strip_control_sequences, validate_cli_profile, validate_identifier

DEFAULT_IDLE_SECONDS = 900
DEFAULT_START_SECONDS = 120
DEFAULT_ABSOLUTE_TURN_SECONDS = 7200
# Room for MAX_IMAGES base64 images; text-only ops stay tiny.
MAX_OP_BYTES = 32_000_000
MAX_IMAGES = 4
MAX_IMAGE_BYTES = 5 * 1024 * 1024
_IMAGE_MAGIC = {
    "image/png": (b"\x89PNG\r\n\x1a\n",),
    "image/jpeg": (b"\xff\xd8\xff",),
    "image/gif": (b"GIF87a", b"GIF89a"),
    "image/webp": (b"RIFF",),
}
STEER_PREFIX = "/steer "
# Hermes acknowledges a steer by streaming this into the running turn.
STEER_ACK_PREFIX = "\u23e9 Steer queued"
MAX_ANSWER_CHARS = 4_000
MAX_TOOL_OUTPUT_CHARS = 20_000
MAX_DIFF_CHARS = 20_000
MAX_DIFFS = 8
MAX_PATHS = 8
MAX_DETAIL_CHARS = 8_000
MAX_MODEL_OPTIONS = 500
MAX_PLAN_ENTRIES = 50
MAX_PLAN_CONTENT_CHARS = 200
PLAN_STATUSES = ("pending", "in_progress", "completed")
PLAN_PRIORITIES = ("high", "medium", "low")
# Bidi overrides/isolates and zero-width characters: harmless to a terminal but
# able to make one todo line read as another.
_INVISIBLE = dict.fromkeys(
    [0x061C, 0x180E, 0xFEFF, *range(0x200B, 0x2010), *range(0x202A, 0x202F), *range(0x2060, 0x2070)])
# The only config option the box may read or set. Hermes also advertises
# edit_approval_policy ("Accept Edits" / "Don't Ask"): a standing permission,
# never shown and never sent from here.
MODEL_CONFIG_ID = "model"
PROTOCOL_VERSION = 1
CLIENT_CAPABILITIES = {
    "fs": {"readTextFile": False, "writeTextFile": False},
    "terminal": False,
    "elicitation": {"form": {}},
}
# Hermes names allow_always "Allow for session" / "Allow always"; the box
# answers one request at a time and never widens a grant beyond it.
_SHOWN_APPROVAL_KINDS = ("allow_once", "reject_once")

_OPEN_FIELDS = frozenset({"op", "connection_id", "profile", "resume_id", "cwd", "config_path"})
_WARM_FIELDS = frozenset({"op", "connection_id", "profile", "config_path"})
DEFAULT_WARM_IDLE_SECONDS = 300
_OP_FIELDS = {
    "prompt": frozenset({"op", "text", "images", "ref"}),
    "cancel": frozenset({"op"}),
    "close": frozenset({"op"}),
    "answer": frozenset({"op", "rid", "value", "option_id", "decline"}),
    "set_model": frozenset({"op", "value"}),
    "fork": frozenset({"op"}),
    "btw": frozenset({"op", "text"}),  # r13-btw
    "btw_cancel": frozenset({"op"}),  # r13-btw
}


class OpError(ValueError):
    """A refused op; the message is safe to show."""


def validate_open(op):
    if not isinstance(op, dict) or op.get("op") != "open":
        raise OpError("the first op must be open")
    if set(op) - _OPEN_FIELDS:
        raise OpError("open accepts only connection_id/profile/resume_id/cwd/config_path")
    validate_identifier(op.get("connection_id"), "connection_id")
    validate_cli_profile(op.get("profile"))
    resume_id, cwd = op.get("resume_id"), op.get("cwd")
    if resume_id is None and cwd is None:
        raise OpError("open either resumes a session or starts one in an explicit cwd")
    if resume_id is not None:
        turn.validate_session_id(resume_id)
    if cwd is not None:
        _validate_explicit_path(cwd, "cwd")
    path = op.get("config_path")
    if path is not None and (not isinstance(path, str) or not path):
        raise OpError("config_path must be a non-empty string")


def validate_warm(op):
    if set(op) - _WARM_FIELDS:
        raise OpError("warm accepts only connection_id/profile/config_path")
    validate_identifier(op.get("connection_id"), "connection_id")
    validate_cli_profile(op.get("profile"))
    path = op.get("config_path")
    if path is not None and (not isinstance(path, str) or not path):
        raise OpError("config_path must be a non-empty string")


def same_scope(warm, open_op):
    """An ``open`` may claim a warm process only for exactly its scope."""
    return all(warm.get(k) == open_op.get(k) for k in ("connection_id", "profile", "config_path"))


def validate_prompt(text):
    if not isinstance(text, str) or not text.strip():
        raise OpError("prompt must be nonempty text")
    if len(text) > turn.MAX_PROMPT_CHARS:
        raise OpError(f"prompt exceeds {turn.MAX_PROMPT_CHARS} characters")
    return text


def validate_images(images):
    """ACP image content blocks for the prompt op's ``images``: at most
    MAX_IMAGES of {mime, data(base64)}, each a real image of its declared
    type and at most MAX_IMAGE_BYTES."""
    if not isinstance(images, list) or len(images) > MAX_IMAGES:
        raise OpError(f"images must be a list of at most {MAX_IMAGES}")
    blocks = []
    for image in images:
        if not isinstance(image, dict) or set(image) != {"mime", "data"}:
            raise OpError("each image is exactly {mime, data}")
        mime, data = image["mime"], image["data"]
        if mime not in _IMAGE_MAGIC:
            raise OpError(f"image type must be one of {sorted(_IMAGE_MAGIC)}")
        if not isinstance(data, str) or not data or len(data) > (MAX_IMAGE_BYTES * 4) // 3 + 4:
            raise OpError(f"image data must be base64 of at most {MAX_IMAGE_BYTES} bytes")
        try:
            raw = base64.b64decode(data, validate=True)
        except (binascii.Error, ValueError):
            raise OpError("image data is not valid base64") from None
        if not raw or len(raw) > MAX_IMAGE_BYTES:
            raise OpError(f"image must be 1..{MAX_IMAGE_BYTES} bytes")
        if not raw.startswith(_IMAGE_MAGIC[mime]) or (mime == "image/webp" and raw[8:12] != b"WEBP"):
            raise OpError(f"image data is not {mime}")
        blocks.append({"type": "image", "mimeType": mime, "data": data})
    return blocks


def build_command(connection, profile, config):
    """(argv, env, cwd) of ``hermes -p <profile> acp``, built exactly like
    the one-shot turn (local common root, or the fixed quoted SSH command)."""
    return turn.hermes_command(connection, config, ["-p", profile, "acp"])


def skill_listing_command(connection, profile, config):
    """(ssh argv, stdin payload) listing a remote profile's skill commands:
    a fixed ``python3 -c`` source; the profile rides on stdin."""
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    timeout = config.get("ssh_timeout_seconds", 12)
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", skills.REMOTE_SOURCE])
    return argv, {"profile": profile}


def list_profile_skills(connection, profile, config, timeout=None):
    """The profile's skill commands on its own host (see bridge/skills.py)."""
    if connection.get("kind") == "local":
        skills_dir, config_yaml = skills.profile_paths(_local_launch_root(config), profile)
        return skills.list_skill_commands(skills_dir, config_yaml)
    argv, payload = skill_listing_command(connection, profile, config)
    if timeout is None:
        timeout = config.get("ssh_timeout_seconds", 12) + 20
    result = transport.run_probe_over_ssh(argv, payload, timeout)
    if not isinstance(result, dict) or not result.get("ok") or not isinstance(result.get("items"), list):
        raise ValueError("remote skill listing failed")
    items = []
    for item in result["items"][:skills.MAX_SKILLS]:
        if isinstance(item, dict) and isinstance(item.get("name"), str) and skills.slugify(item["name"]) == item["name"]:
            items.append({"name": item["name"], "desc": _text(item.get("desc"))[:skills.MAX_DESC_CHARS],
                          "hint": "", "src": "skill"})
    return items


def commands_probe_command(connection, profile, config):
    """(ssh argv, stdin payload) probing a remote profile's full command
    list: a fixed ``python3 -c`` source; the profile rides on stdin."""
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    timeout = config.get("ssh_timeout_seconds", 12)
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", commands_probe.REMOTE_SOURCE])
    return argv, {"profile": profile}


def run_capped(argv, payload, timeout):
    """stdout of a bounded ssh run, *payload* on stdin, capped at
    MAX_OUTPUT_BYTES; the process group is killed on timeout."""
    try:
        proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, start_new_session=True)
    except OSError as exc:
        raise transport.HostUnreachable(f"failed to start ssh: {exc.__class__.__name__}") from exc
    try:
        out, _ = proc.communicate(json.dumps(payload).encode(), timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        proc.communicate()
        raise transport.HostUnreachable(f"host did not respond within {timeout}s") from None
    return out[:commands_probe.MAX_OUTPUT_BYTES].decode("utf-8", "replace")


def _local_probe_start(config):
    exe = config.get("commands_probe_executable") or config.get("hermes_executable", "hermes")
    return exe if os.sep in exe else shutil.which(exe)


def probe_profile_commands(connection, profile, config, runtime_timeout=commands_probe.RUNTIME_TIMEOUT_SECONDS,
                           probe_timeout=commands_probe.PROBE_TIMEOUT_SECONDS, remote_timeout=None):
    """(items, refused aliases) from Hermes' own registry on the profile's
    host (see bridge/commands_probe.py). Raises when nothing came back."""
    if connection.get("kind") == "local":
        launcher = commands_probe.find_launcher([_local_probe_start(config)])
        if not launcher:
            raise commands_probe.ProbeError("hermes launcher not found")
        home = commands_probe.profile_home(_local_launch_root(config), profile)
        lines = commands_probe.run_probe(launcher, home, runtime_timeout, probe_timeout)
    else:
        argv, payload = commands_probe_command(connection, profile, config)
        if remote_timeout is None:
            remote_timeout = config.get("ssh_timeout_seconds", 12) + commands_probe.RUNTIME_TIMEOUT_SECONDS \
                + commands_probe.PROBE_TIMEOUT_SECONDS
        lines = run_capped(argv, payload, remote_timeout).splitlines()
    items, aliases = commands_probe.parse_probe_lines(lines)
    if not items:
        raise commands_probe.ProbeError("the command probe returned nothing")
    refused = {alias for alias, name in aliases.items() if name in commands_probe.REFUSED}
    return items, refused


def _gather_skills(connection, profile, config, timeout=None):
    try:
        return list_profile_skills(connection, profile, config, timeout)
    except Exception as exc:  # noqa: BLE001 - optional garnish, never a user-facing error
        sys.stderr.write(f"acp: skill listing failed: {exc.__class__.__name__}: {exc}\n")
        return []


def gather_commands(connection, profile, config, deadline=None, **probe_timeouts):
    """(items, refused aliases, partial): the full list from Hermes'
    registry, topped up with the SKILL.md scan when the probe lists no
    skills; the scan alone (partial) when the probe fails. A *deadline*
    bounds the scan that follows the probe."""
    def skills_timeout():
        return None if deadline is None else max(2.0, deadline - time.monotonic())
    try:
        items, refused = probe_profile_commands(connection, profile, config, **probe_timeouts)
    except Exception as exc:  # noqa: BLE001 - optional garnish, never a user-facing error
        sys.stderr.write(f"acp: command probe failed: {exc.__class__.__name__}: {exc}\n")
        return _gather_skills(connection, profile, config, skills_timeout()), set(), True
    if not any(i["src"] == "skill" for i in items):
        items = items + _gather_skills(connection, profile, config, skills_timeout())
    return items, refused, False


# What each refused command would do, for the refusal message.
_REFUSAL_WHY = {
    "yolo": "危険なコマンドの承認を常に飛ばす設定になる",
    "approvals": "承認モードを常設で変える",
    "approve": "承認は入力欄の確認ダイアログで「1回だけ許可」か「拒否」で答える",
    "deny": "承認は入力欄の確認ダイアログで「1回だけ許可」か「拒否」で答える",
    "restart": "ゲートウェイを再起動する",
}


def refusal_reason(text, refused_aliases=()):
    """A Japanese refusal when *text* starts with a command the box never
    sends (standing approval, approval answers, gateway restart), else None."""
    if not isinstance(text, str):
        return None
    words = text.split(None, 1)
    if not words or not words[0].startswith("/"):
        return None
    name = words[0][1:].split("@", 1)[0].lower()
    if name in commands_probe.REFUSED:
        why = _REFUSAL_WHY[name]
    elif name in refused_aliases:
        why = "常設の承認やゲートウェイを変えるコマンドの別名"
    else:
        return None
    return f"/{name} は入力欄からは送れません（{why}ため）。必要なら Hermes TUI のタブで使ってください"


def merge_commands(builtins, extra_items, refused_aliases=()):
    """ACP built-ins first, then the probe's built-ins/plugin/quick commands
    and skills in that order; the first entry of a name wins and excluded
    names (and refused aliases) never appear."""
    out, taken = [], set(commands_probe.EXCLUDED) | set(refused_aliases)
    ordered = list(builtins) + [c for c in extra_items if c.get("src") != "skill"] \
        + [c for c in extra_items if c.get("src") == "skill"]
    for item in ordered:
        if item["name"] in taken:
            continue
        taken.add(item["name"])
        out.append({**item, "src": item.get("src") or "builtin"})
    return out


# ---------------------------------------------------------------- normalizing

def _text(value):
    return value if isinstance(value, str) else ""


def _tool_output(update):
    parts = []
    for item in update.get("content") or []:
        if isinstance(item, dict) and item.get("type") == "content":
            inner = item.get("content")
            if isinstance(inner, dict) and isinstance(inner.get("text"), str):
                parts.append(inner["text"])
    return "\n".join(parts)[:MAX_TOOL_OUTPUT_CHARS]


def _diffs(content):
    """ACP ``{"type":"diff","path","oldText","newText"}`` items, bounded."""
    diffs = []
    for item in content if isinstance(content, list) else []:
        if len(diffs) >= MAX_DIFFS:
            break
        if not isinstance(item, dict) or item.get("type") != "diff":
            continue
        path, old, new = item.get("path"), item.get("oldText"), item.get("newText")
        if (not isinstance(path, str) or not path or not isinstance(new, str)
                or not (old is None or isinstance(old, str))):
            continue
        diff = {"path": path[:4096], "old": old if old is None else old[:MAX_DIFF_CHARS], "new": new[:MAX_DIFF_CHARS]}
        if len(new) > MAX_DIFF_CHARS or (old is not None and len(old) > MAX_DIFF_CHARS):
            diff["truncated"] = True
        diffs.append(diff)
    return diffs


def _paths(locations):
    paths = []
    for loc in locations if isinstance(locations, list) else []:
        if isinstance(loc, dict) and isinstance(loc.get("path"), str) and loc["path"] and len(paths) < MAX_PATHS:
            paths.append(loc["path"][:4096])
    return paths


def _with_extras(ev, **extras):
    """*ev* plus the extras that are non-empty (older events keep their shape)."""
    for key, value in extras.items():
        if value:
            ev[key] = value
    return ev


def model_event(config_options):
    """``{"ev":"model", current, options}`` from an ACP configOptions list, or
    None when it has no model option. Only the ``model`` option is read."""
    if not isinstance(config_options, list):
        return None
    option = next((o for o in config_options if isinstance(o, dict) and o.get("id") == MODEL_CONFIG_ID), None)
    if option is None or not isinstance(option.get("currentValue"), str):
        return None
    options = []
    for o in option.get("options") or []:
        if isinstance(o, dict) and isinstance(o.get("value"), str) and o["value"] and len(options) < MAX_MODEL_OPTIONS:
            options.append({"value": o["value"], "name": _text(o.get("name")) or o["value"]})
    return {"ev": "model", "current": option["currentValue"], "options": options}


def plan_event(entries):
    """``{"ev":"plan","entries":[...]}`` from an ACP plan, or None when the
    entries are not a list. Each update replaces the whole list, so an empty
    list is a real (cleared) plan. Malformed entries are dropped, never
    repaired; content is flattened to one line and bounded."""
    if not isinstance(entries, list):
        return None
    out = []
    for entry in entries:
        if len(out) >= MAX_PLAN_ENTRIES:
            break
        if not isinstance(entry, dict) or entry.get("status") not in PLAN_STATUSES:
            continue
        content = entry.get("content")
        if not isinstance(content, str):
            continue
        content = " ".join(strip_control_sequences(content).translate(_INVISIBLE).split())
        if not content:
            continue
        item = {"content": content[:MAX_PLAN_CONTENT_CHARS], "status": entry["status"]}
        if entry.get("priority") in PLAN_PRIORITIES:
            item["priority"] = entry["priority"]
        out.append(item)
    return {"ev": "plan", "entries": out}


def normalize_update(update):
    """The normalized event for one ``session/update`` body, or None."""
    if not isinstance(update, dict):
        return None
    kind = update.get("sessionUpdate")
    content = update.get("content")
    if kind in ("agent_message_chunk", "agent_thought_chunk"):
        text = _text(content.get("text")) if isinstance(content, dict) else ""
        if not text:
            return None
        return {"ev": "text" if kind == "agent_message_chunk" else "thought", "text": text}
    if kind == "tool_call":
        return _with_extras({"ev": "tool", "id": _text(update.get("toolCallId")), "title": _text(update.get("title")),
                             "kind": _text(update.get("kind"))},
                            paths=_paths(update.get("locations")), diffs=_diffs(update.get("content")))
    if kind == "tool_call_update":
        status = update.get("status")
        if status not in ("completed", "failed"):
            return None
        return _with_extras({"ev": "tool_done", "id": _text(update.get("toolCallId")), "ok": status != "failed",
                             "output": _tool_output(update)}, diffs=_diffs(update.get("content")))
    if kind == "available_commands_update":
        items = []
        for cmd in update.get("availableCommands") or []:
            if not isinstance(cmd, dict) or not isinstance(cmd.get("name"), str):
                continue
            hint = cmd.get("input") if isinstance(cmd.get("input"), dict) else {}
            items.append({"name": cmd["name"], "desc": _text(cmd.get("description")),
                          "hint": _text(hint.get("hint")), "src": "builtin"})
        return {"ev": "commands", "items": items}
    if kind == "session_info_update" and isinstance(update.get("title"), str):
        return {"ev": "title", "title": update["title"]}
    if kind == "usage_update":
        used, size = update.get("used"), update.get("size")
        if isinstance(used, int) and isinstance(size, int):
            return {"ev": "usage", "used": used, "size": size}
    if kind == "config_option_update":
        return model_event(update.get("configOptions"))
    if kind == "plan":
        return plan_event(update.get("entries"))
    return None


def fork_offered(init_result):
    """Whether ``initialize`` advertised ``sessionCapabilities.fork``."""
    caps = init_result.get("agentCapabilities")
    session = caps.get("sessionCapabilities") if isinstance(caps, dict) else None
    return isinstance(session, dict) and session.get("fork") is not None


def hermes_session_id(result, fallback):
    """The id the session list knows: Hermes' current session (it moves on
    compression), else the ACP session id."""
    meta = result.get("_meta") if isinstance(result, dict) else None
    prov = ((meta or {}).get("hermes") or {}).get("sessionProvenance") or {}
    for candidate in (prov.get("currentHermesSessionId"), result.get("sessionId") if isinstance(result, dict) else None,
                      fallback):
        if isinstance(candidate, str):
            try:
                return turn.validate_session_id(candidate)
            except ValueError:
                continue
    return None


class _Ask:
    """One agent request awaiting the user's answer."""

    def __init__(self, rid, kind, *, choices=(), multi=False, options=None):
        self.rid = rid
        self.kind = kind  # "clarify" | "approval"
        self.choices = list(choices)
        self.multi = multi
        self.options = options or []  # approval: offered [{optionId, name, kind}]

    def reply(self, op):
        """The JSON-RPC result for an ``answer`` op, or OpError."""
        given = [k for k in ("value", "option_id", "decline") if k in op]
        if len(given) != 1:
            raise OpError("answer carries exactly one of value/option_id/decline")
        if "decline" in op and op["decline"] is not True:
            raise OpError("decline must be true")
        if self.kind == "clarify":
            if "decline" in op:
                return {"action": "decline"}
            if "value" not in op:
                raise OpError("a question is answered with a value")
            value = op["value"]
            if self.multi:
                if (not isinstance(value, list) or not value
                        or not all(isinstance(v, str) for v in value)):
                    raise OpError("a multi-select answer is a nonempty list of choices")
                if any(v not in self.choices for v in value):
                    raise OpError("answer includes a choice that was not offered")
                return {"action": "accept", "content": {"answer": value}}
            if not isinstance(value, str) or not value.strip() or len(value) > MAX_ANSWER_CHARS:
                raise OpError(f"answer must be nonempty text of at most {MAX_ANSWER_CHARS} characters")
            return {"action": "accept", "content": {"answer": value}}
        if "decline" in op:
            reject = next((o for o in self.options if o.get("kind") == "reject_once"), None)
            if reject is None:
                return {"outcome": {"outcome": "cancelled"}}
            return {"outcome": {"outcome": "selected", "optionId": reject["optionId"]}}
        if "option_id" not in op:
            raise OpError("an approval is answered with an option_id")
        if op["option_id"] not in [o["optionId"] for o in self.options]:
            raise OpError("option was not offered")
        return {"outcome": {"outcome": "selected", "optionId": op["option_id"]}}


_REF_CHARS = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")


def _valid_ref(ref):
    return isinstance(ref, str) and 1 <= len(ref) <= 64 and set(ref) <= _REF_CHARS


def _rid_key(rid):
    return json.dumps(rid, sort_keys=True)


def _clarify_ask(rid, params):
    schema = params.get("requestedSchema") if isinstance(params.get("requestedSchema"), dict) else {}
    answer = ((schema.get("properties") or {}).get("answer")) or {}
    multi = answer.get("type") == "array"
    enum = (answer.get("items") or {}).get("enum") if multi else answer.get("enum")
    choices = [c for c in enum if isinstance(c, str)] if isinstance(enum, list) else []
    if multi and not choices:
        return None
    return _Ask(rid, "clarify", choices=choices, multi=multi), {
        "ev": "ask", "rid": rid, "kind": "clarify", "question": _text(params.get("message")),
        "choices": choices, "multi": multi}


def _approval_ask(rid, params):
    tool = params.get("toolCall") if isinstance(params.get("toolCall"), dict) else {}
    clarify_card = _text(tool.get("toolCallId")).startswith("clarify-")
    offered = []
    for o in params.get("options") or []:
        if not isinstance(o, dict) or not isinstance(o.get("optionId"), str):
            continue
        kind = o.get("kind")
        if kind == "allow_always":
            continue
        if clarify_card or kind in _SHOWN_APPROVAL_KINDS:
            offered.append({"optionId": o["optionId"], "name": _text(o.get("name")) or o["optionId"],
                            "kind": kind})
    if not offered:
        return None
    if clarify_card:
        # Its options are the question's choices, whatever kind they carry.
        choices = [{"id": o["optionId"], "label": o["name"]} for o in offered]
        default = None
    else:
        choices = [{"id": o["optionId"], "label": o["name"], "kind": o["kind"]} for o in offered]
        default = next((o["optionId"] for o in offered if o["kind"] == "reject_once"), None)
    ev = {"ev": "ask", "rid": rid, "kind": "approval", "question": _text(tool.get("title")), "choices": choices}
    return _Ask(rid, "approval", options=offered), _with_extras(
        ev, default=default, tool_kind=_text(tool.get("kind")),
        detail=_tool_output(tool)[:MAX_DETAIL_CHARS], diffs=_diffs(tool.get("content")))


# ---------------------------------------------------------------- the session

class Session:
    def __init__(self, emit):
        self.emit = emit
        self.items = queue.Queue()
        self.child = None
        self.last_err = ""
        self._err_lock = threading.Lock()
        self.next_id = 1
        self.acp_session_id = None
        self.prompt_rid = None
        self.steer_rids = set()
        # The running turn's clock: when it was sent and when the agent last
        # said anything (or the user last answered a question).
        self.turn_started = None
        self.turn_activity = None
        self.turn_seconds = turn.DEFAULT_TIMEOUT_SECONDS
        self.turn_absolute_seconds = DEFAULT_ABSOLUTE_TURN_SECONDS
        self.asks = {}
        self.builtin_commands = None
        self.extra_commands = []
        self.refused_aliases = set()
        self.model = None  # the last model event sent
        self.model_rids = {}  # set_config_option request id -> picked value
        self.receipt_seq = 0
        self.receipt = None  # the running prompt's {"seq", "ref"?}
        self.accepted = False
        self.steer_receipts = {}  # steer request id -> receipt
        self.last_send_ok = True
        self.warm_op = None  # r11: the warm first op, until open claims it
        self.open_op = None
        self.connection = None
        self.can_fork = False
        self.fork_rid = None
        # r13-btw: the side question's fork request, its ACP session, its
        # prompt request, its clock and the asks that belong to it.
        self.btw_fork_rid = None
        self.btw_sid = None
        self.btw_text = None
        self.btw_prompt_rid = None
        self.btw_started = None
        self.btw_activity = None
        self.btw_asks = set()
        self.btw_sids = set()  # every fork a side question ran in

    # -- plumbing
    def _read_ops(self, stdin):
        while True:
            line = stdin.readline(MAX_OP_BYTES + 1)
            if not line:
                break
            if len(line) > MAX_OP_BYTES:
                self.items.put(("op", OpError(f"op exceeds {MAX_OP_BYTES} bytes")))
                continue
            if not line.strip():
                continue
            try:
                value = json.loads(line)
                if not isinstance(value, dict):
                    raise ValueError("an op must be a JSON object")
            except ValueError as exc:
                value = OpError(str(exc))
            self.items.put(("op", value))
        self.items.put(("stdin_eof", None))

    def _read_agent(self):
        for line in self.child.stdout:
            self.items.put(("agent", line))
        self.items.put(("agent_eof", None))

    def _drain_err(self):
        for line in self.child.stderr:
            if line.strip():
                with self._err_lock:
                    self.last_err = line.strip()

    def _stderr_tail(self):
        with self._err_lock:
            return self.last_err

    def _send(self, message):
        try:
            self.child.stdin.write(json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False) + "\n")
            self.child.stdin.flush()
        except (OSError, ValueError):
            self.last_send_ok = False
            return False  # a dead child shows up as agent_eof
        self.last_send_ok = True
        return True

    def _request(self, method, params):
        rid = self.next_id
        self.next_id += 1
        self._send({"id": rid, "method": method, "params": params})
        return rid

    def kill(self):
        if self.child is None:
            return
        try:
            os.killpg(self.child.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        try:
            self.child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass

    def _died_reason(self):
        try:
            code = self.child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            code = None
        return self._stderr_tail() or f"exit {code}"

    def gather_skills(self, connection, profile, config):
        """The profile's skills, or [] (with a debug line) when listing fails;
        the popup then offers the built-ins only."""
        return _gather_skills(connection, profile, config)

    def gather_commands(self, connection, profile, config):
        """(items, refused aliases); see the module-level gather_commands.
        Never a user-facing error."""
        items, refused, _partial = gather_commands(connection, profile, config)
        return items, refused

    def _start_command_listing(self, connection, profile, config):
        def work():
            items, refused, partial = gather_commands(connection, profile, config)
            if not partial:
                # Keep the box's restart cache fresh; the static ACP list
                # stands in for this session's identical advertisement.
                from bridge import commands_cache
                try:
                    commands_cache.save_entry(config, connection["id"], profile, merge_commands(
                        commands_cache.ACP_BUILTINS, items, refused), refused)
                except Exception as exc:  # noqa: BLE001 - the cache is optional
                    sys.stderr.write(f"acp: slash cache not saved: {exc.__class__.__name__}\n")
            self.items.put(("skills", (items, refused)))
        threading.Thread(target=work, daemon=True).start()

    def _emit_commands(self):
        self.emit({"ev": "commands", "items": merge_commands(self.builtin_commands or [], self.extra_commands,
                                                             self.refused_aliases)})

    # -- main loop
    def run(self, stdin):
        threading.Thread(target=self._read_ops, args=(stdin,), daemon=True).start()
        kind, op = self.items.get()
        if kind != "op":
            return
        try:
            if isinstance(op, Exception):
                raise op
            if isinstance(op, dict) and op.get("op") == "warm":
                validate_warm(op)
                self.warm_op = op
            else:
                validate_open(op)
                self.open_op = op
            config = config_mod.load_config(op.get("config_path"))
            connections = config_mod.parse_registry(config.get("registry_path") or config_mod.DEFAULT_REGISTRY_PATH)
            connection = next((c for c in connections if c["id"] == op["connection_id"]), None)
            if connection is None:
                raise OpError(f"unknown connection_id: {op['connection_id']!r}")
            if config_mod.host_read_only(config, connection["id"]):
                # r12-look: refused before anything starts.
                raise OpError(f"connection {connection['id']!r} is read-only (config hosts.read_only)")
            with transport.multiplexing(config):
                argv, env, cwd = build_command(connection, op["profile"], config)
        except Exception as exc:  # noqa: BLE001 - refused before anything runs
            self.emit({"ev": "error", "error": str(exc)})
            return
        try:
            self.child = subprocess.Popen(
                argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                env=env, cwd=cwd, text=True, encoding="utf-8", errors="replace", start_new_session=True,
            )
        except OSError as exc:
            self._start_failed(f"could not start hermes acp: {exc}")
            return
        threading.Thread(target=self._read_agent, daemon=True).start()
        threading.Thread(target=self._drain_err, daemon=True).start()
        self.connection = connection
        try:
            self._serve(connection, config)
        finally:
            self.kill()

    def _start_failed(self, error):
        """A start that did not finish: a claimed process falls back to the
        one-shot path; an unclaimed warm one only says it is gone."""
        self.emit({"ev": "warm_failed" if self.open_op is None else "fallback", "error": error})

    def _claim(self, op):
        """``open`` on a warm process: validated, and only for its own scope."""
        validate_open(op)
        if not same_scope(self.warm_op, op):
            raise OpError("open does not match the warm connection/profile")
        self.open_op = op

    def _open_session(self, connection):
        params = {"cwd": self._session_cwd(self.open_op, connection), "mcpServers": []}
        if self.open_op.get("resume_id") is not None:
            return self._request("session/resume", {"sessionId": self.open_op["resume_id"], **params})
        return self._request("session/new", params)

    def _session_cwd(self, op, connection):
        if op.get("cwd") is not None:
            return op["cwd"]
        # Resuming restores the session's own state; ACP still wants a cwd.
        return os.path.expanduser("~") if connection.get("kind") == "local" else "/tmp"

    def _serve(self, connection, config):
        start_deadline = time.monotonic() + config.get("acp_start_timeout_seconds", DEFAULT_START_SECONDS)
        idle_seconds = config.get("acp_idle_timeout_seconds", DEFAULT_IDLE_SECONDS)
        warm_seconds = config.get("acp_warm_idle_seconds", DEFAULT_WARM_IDLE_SECONDS)
        warm_deadline = None
        self.turn_seconds = config.get("turn_timeout_seconds", turn.DEFAULT_TIMEOUT_SECONDS)
        self.turn_absolute_seconds = config.get("turn_absolute_timeout_seconds", DEFAULT_ABSOLUTE_TURN_SECONDS)
        from bridge import commands_cache
        # Aliases the last full list refused are refused before this
        # session's own probe answers (seconds after the first prompt).
        self.refused_aliases |= commands_cache.refused_aliases_for(config, connection["id"], (self.open_op or self.warm_op)["profile"])
        phase = "initialize"
        deferred = []
        pending = self._request("initialize", {"protocolVersion": PROTOCOL_VERSION,
                                               "clientCapabilities": CLIENT_CAPABILITIES})
        idle_deadline = None
        while True:
            now = time.monotonic()
            if phase == "warm":
                deadline = warm_deadline
            elif phase != "ready":
                deadline = start_deadline
            elif self.prompt_rid is not None:
                deadline = self._turn_deadline()
                if self._btw_active():
                    deadline = min(deadline, self._btw_deadline())  # r13-btw
            elif self._btw_active():
                deadline = self._btw_deadline()  # r13-btw
            else:
                deadline = idle_deadline
            try:
                kind, item = self.items.get(timeout=max(0.0, deadline - now))
            except queue.Empty:
                if phase == "warm":
                    return  # unclaimed: the finally kills the whole group
                if phase != "ready":
                    self._start_failed("hermes acp did not start in time")
                elif self._btw_active() and time.monotonic() >= self._btw_deadline():
                    # r13-btw: only the side question stops; the box stays.
                    self._btw_timeout()
                    idle_deadline = time.monotonic() + idle_seconds
                    continue
                elif self.prompt_rid is not None:
                    if self._btw_active():
                        self._btw_end(None, "the box's turn timed out and the session was stopped")
                    self._end_turn(None, self._timeout_reason())
                return
            if kind == "stdin_eof":
                return
            if kind == "skills":
                self.extra_commands = item[0]
                # Never narrower than the cached refusal seeded at open.
                self.refused_aliases = set(item[1]) | self.refused_aliases
                if self.extra_commands:
                    self._emit_commands()
                continue
            if kind == "agent_eof":
                reason = self._died_reason()
                if phase != "ready":
                    self._start_failed(f"hermes acp が終了した: {reason}")
                elif self.prompt_rid is not None or self._btw_active():
                    if self._btw_active():
                        self._btw_end(None, f"hermes acp が終了した: {reason}")  # r13-btw
                    if self.prompt_rid is not None:
                        self._end_turn(None, f"hermes acp が終了した: {reason}")
                else:
                    self.emit({"ev": "error", "error": f"hermes acp が終了した: {reason}"})
                return
            if kind == "op":
                if isinstance(item, dict) and item.get("op") == "close" and phase != "ready":
                    return
                if self.open_op is None:
                    # Warm: only the claiming open is accepted; anything else
                    # (a prompt before open) is refused and the process ends.
                    try:
                        if not (isinstance(item, dict) and item.get("op") == "open"):
                            raise OpError("this session is not open yet")
                        self._claim(item)
                    except (OpError, ValueError) as exc:
                        self.emit({"ev": "error", "error": str(exc)})
                        return
                    if phase == "warm":
                        phase = "session"
                        start_deadline = time.monotonic() + config.get(
                            "acp_start_timeout_seconds", DEFAULT_START_SECONDS)
                        pending = self._open_session(connection)
                    continue
                if phase != "ready":
                    deferred.append(item)
                    continue
                if self._op(item) == "close":
                    return
                if self.prompt_rid is None and not self._btw_active():
                    idle_deadline = time.monotonic() + idle_seconds
                continue
            message = self._parse(item)
            if message is None:
                continue
            # r13-btw: each clock moves only for its own session's messages.
            for_btw = self._btw_message(message)
            if self.prompt_rid is not None and not for_btw:
                self.turn_activity = time.monotonic()
            if self._btw_active() and for_btw:
                self.btw_activity = time.monotonic()
            if "method" in message:
                self._agent_message(message)
                continue
            if phase == "ready":
                if message.get("id") in self.steer_rids:
                    self._steer_result(message)
                elif self.prompt_rid is not None and message.get("id") == self.prompt_rid:
                    self._prompt_result(message)
                    idle_deadline = time.monotonic() + idle_seconds
                elif _rid_key(message.get("id")) in self.model_rids:
                    self._model_result(message)
                elif self.fork_rid is not None and message.get("id") == self.fork_rid:
                    self._fork_result(message)
                elif self.btw_fork_rid is not None and message.get("id") == self.btw_fork_rid:
                    self._btw_fork_result(message)  # r13-btw
                elif self.btw_prompt_rid is not None and message.get("id") == self.btw_prompt_rid:
                    self._btw_prompt_result(message)  # r13-btw
                    idle_deadline = time.monotonic() + idle_seconds
                continue
            if message.get("id") != pending:
                continue
            if "result" not in message or not isinstance(message["result"], dict):
                error = (message.get("error") or {}).get("message") if isinstance(message.get("error"), dict) else None
                self._start_failed(f"hermes acp {phase} failed: {error or 'no result'}")
                return
            result = message["result"]
            if phase == "initialize":
                self.can_fork = fork_offered(result)
                if self.open_op is None:
                    phase = "warm"
                    warm_deadline = time.monotonic() + warm_seconds
                    self.emit({"ev": "warm"})
                    continue
                phase = "session"
                pending = self._open_session(connection)
                continue
            open_op = self.open_op
            self.acp_session_id = result.get("sessionId") if isinstance(result.get("sessionId"), str) else open_op.get("resume_id")
            if not isinstance(self.acp_session_id, str):
                self.emit({"ev": "fallback", "error": "hermes acp returned no session id"})
                return
            sid = hermes_session_id(result, self.acp_session_id)
            if sid is not None:
                self.emit({"ev": "session", "id": sid})
            phase = "ready"
            self._emit_model(model_event(result.get("configOptions")))
            self.emit({"ev": "ready", "fork": self.can_fork})
            # Off the hot path: prompts never wait for the listing.
            self._start_command_listing(connection, open_op["profile"], config)
            idle_deadline = time.monotonic() + idle_seconds
            for op in deferred:
                if self._op(op) == "close":
                    return
            deferred = []

    def _turn_cap(self):
        return self.turn_started + self.turn_absolute_seconds

    def _turn_deadline(self):
        """Inactivity deadline, paused while a question waits on the user,
        never past the absolute cap."""
        if any(k not in self.btw_asks for k in self.asks):
            return self._turn_cap()
        return min(self.turn_activity + self.turn_seconds, self._turn_cap())

    def _timeout_reason(self):
        if time.monotonic() >= self._turn_cap():
            return f"turn timed out after {self.turn_absolute_seconds:g}s in total and was stopped"
        return f"turn timed out after {self.turn_seconds:g}s without progress and was stopped"

    @staticmethod
    def _parse(line):
        try:
            value = json.loads(line)
        except ValueError:
            return None
        return value if isinstance(value, dict) else None

    # -- ops from Rust
    def _op(self, op):
        try:
            if isinstance(op, Exception):
                raise op
            name = op.get("op")
            fields = _OP_FIELDS.get(name)
            if fields is None:
                raise OpError(f"unknown op: {name!r}")
            if set(op) - fields:
                if name == "prompt":
                    return self._refuse_prompt(f"{name} accepts only {sorted(fields)}")
                raise OpError(f"{name} accepts only {sorted(fields)}")
            if name == "close":
                return "close"
            if name == "prompt":
                if "ref" in op and not _valid_ref(op["ref"]):
                    return self._refuse_prompt("ref must be 1-64 characters of A-Z a-z 0-9 _ -")
                return self._prompt(op.get("text"), op.get("images"), op.get("ref"))
            if name == "set_model":
                return self._set_model(op.get("value"))
            if name == "fork":
                return self._fork()
            if name == "btw":
                return self._btw(op.get("text"))  # r13-btw
            if name == "btw_cancel":
                if self.btw_prompt_rid is not None:
                    self._send({"method": "session/cancel", "params": {"sessionId": self.btw_sid}})
                return None
            if name == "cancel":
                if self.prompt_rid is not None:
                    self._send({"method": "session/cancel", "params": {"sessionId": self.acp_session_id}})
                return None
            return self._answer(op)
        except (OpError, ValueError) as exc:
            self.emit({"ev": "error", "error": str(exc)})
        return None

    def _refuse_prompt(self, error):
        if self.prompt_rid is not None:
            self.emit({"ev": "error", "error": error})
        else:
            self.emit({"ev": "done", "stop": None, "error": error})

    def _new_receipt(self, ref, steer=False):
        self.receipt_seq += 1
        receipt = {"seq": self.receipt_seq, **({"ref": ref} if ref is not None else {}),
                   **({"steer": True} if steer else {})}
        self.emit({"ev": "sent", **receipt})
        return receipt

    def _accept(self):
        if self.receipt is not None and not self.accepted:
            self.accepted = True
            self.emit({"ev": "accepted", **self.receipt})

    def _prompt(self, text, images, ref=None):
        refusal = refusal_reason(text, self.refused_aliases)
        if refusal is not None:
            return self._refuse_prompt(refusal)
        if self.prompt_rid is not None:
            # Hermes folds a mid-turn ``/steer`` into the running turn and
            # answers it at once; anything else waits for the reply.
            if (images is None and isinstance(text, str) and text.startswith(STEER_PREFIX)
                    and text[len(STEER_PREFIX):].strip()):
                validate_prompt(text)
                rid = self._request("session/prompt", {
                    "sessionId": self.acp_session_id, "prompt": [{"type": "text", "text": text}]})
                self.steer_rids.add(rid)
                if self.last_send_ok:
                    self.steer_receipts[_rid_key(rid)] = self._new_receipt(ref, steer=True)
                return None
            raise OpError("a reply is still running; send when it is done")
        try:
            validate_prompt(text)
            blocks = validate_images(images) if images is not None else []
        except OpError as exc:
            self.emit({"ev": "done", "stop": None, "error": str(exc)})
            return None
        self.prompt_rid = self._request("session/prompt", {
            "sessionId": self.acp_session_id, "prompt": [{"type": "text", "text": text}, *blocks]})
        self.accepted = False
        self.receipt = self._new_receipt(ref) if self.last_send_ok else None
        self.turn_started = self.turn_activity = time.monotonic()
        return None

    def _fork(self):
        """ACP ``session/fork`` of this session; the reply names the copy."""
        if not self.can_fork:
            self.emit({"ev": "forked", "ok": False, "error": "unsupported"})
            return None
        if self.prompt_rid is not None or self.fork_rid is not None or self._btw_active():
            self.emit({"ev": "forked", "ok": False, "error": "a reply is still running; fork when it is done"})
            return None
        self.fork_rid = self._request("session/fork", {
            "sessionId": self.acp_session_id,
            "cwd": self._session_cwd(self.open_op, self.connection or {}), "mcpServers": []})
        return None

    def _fork_result(self, message):
        self.fork_rid = None
        result = message.get("result")
        sid = result.get("sessionId") if isinstance(result, dict) else None
        if not isinstance(sid, str) or not sid:
            error = message.get("error")
            text = error.get("message") if isinstance(error, dict) else None
            self.emit({"ev": "forked", "ok": False, "error": strip_control_sequences(str(text or "no session id"))[:300]})
            return
        hid = hermes_session_id(result, sid)
        try:
            turn.validate_session_id(hid)
        except Exception:  # noqa: BLE001 - an id we could not resume is a failed fork
            self.emit({"ev": "forked", "ok": False, "error": "the agent returned an invalid session id"})
            return
        self.emit({"ev": "forked", "ok": True, "id": hid})

    # -- r13-btw: the side question
    def _btw_active(self):
        return self.btw_fork_rid is not None or self.btw_prompt_rid is not None

    def _btw_message(self, message):
        """Whether an agent message belongs to the side question."""
        if "method" in message:
            params = message.get("params") if isinstance(message.get("params"), dict) else {}
            sid = params.get("sessionId")
            return isinstance(sid, str) and (sid in self.btw_sids
                                             or self.btw_fork_rid is not None and sid != self.acp_session_id)
        rid = message.get("id")
        return rid is not None and rid in (self.btw_fork_rid, self.btw_prompt_rid)

    def _btw_deadline(self):
        cap = self.btw_started + self.turn_absolute_seconds
        if self.btw_asks:
            return cap
        return min(self.btw_activity + self.turn_seconds, cap)

    def _btw(self, text):
        """``session/fork`` of this session, then the question in the fork.
        The box's own session never sees it."""
        def refuse(error):
            self.emit({"ev": "btw_done", "ok": False, "error": error})
        if not self.can_fork:
            return refuse("unsupported")
        refusal = refusal_reason(text, self.refused_aliases)
        if refusal is not None:
            return refuse(refusal)
        try:
            validate_prompt(text)
        except OpError as exc:
            return refuse(str(exc))
        if self.fork_rid is not None or self._btw_active():
            # The box's own running turn is fine: the fork is its own session.
            return refuse("a side question is still running; ask when it is done")
        self.btw_text = text
        self.btw_sid = None
        self.btw_started = self.btw_activity = time.monotonic()
        self.btw_fork_rid = self._request("session/fork", {
            "sessionId": self.acp_session_id,
            "cwd": self._session_cwd(self.open_op, self.connection or {}), "mcpServers": []})
        return None

    def _btw_fork_result(self, message):
        self.btw_fork_rid = None
        result = message.get("result")
        sid = result.get("sessionId") if isinstance(result, dict) else None
        if not isinstance(sid, str) or not sid:
            error = message.get("error")
            text = error.get("message") if isinstance(error, dict) else None
            return self._btw_end(None, strip_control_sequences(str(text or "no session id"))[:300])
        hid = hermes_session_id(result, sid)
        if hid is None:
            return self._btw_end(None, "the agent returned an invalid session id")
        self.btw_sid = sid
        self.btw_sids.add(sid)
        self.emit({"ev": "btw_session", "id": hid})
        self.btw_prompt_rid = self._request("session/prompt", {
            "sessionId": sid, "prompt": [{"type": "text", "text": self.btw_text}]})
        return None

    def _btw_prompt_result(self, message):
        result = message.get("result")
        if isinstance(result, dict):
            stop = result.get("stopReason") if isinstance(result.get("stopReason"), str) else None
            return self._btw_end(stop, None)
        error = message.get("error")
        text = error.get("message") if isinstance(error, dict) else None
        return self._btw_end(None, strip_control_sequences(str(text or "the side question failed"))[:300])

    def _btw_timeout(self):
        if self.btw_prompt_rid is not None and self.btw_sid is not None:
            self._send({"method": "session/cancel", "params": {"sessionId": self.btw_sid}})
        self._btw_end(None, f"side question timed out after {self.turn_seconds:g}s without progress and was stopped")

    def _btw_end(self, stop, error):
        for key in self.btw_asks:
            self.asks.pop(key, None)
        self.btw_asks = set()
        self.btw_fork_rid = self.btw_prompt_rid = None
        self.btw_started = self.btw_activity = None
        self.btw_text = None
        if error is None:
            self.emit({"ev": "btw_done", "ok": True, "stop": stop})
        else:
            self.emit({"ev": "btw_done", "ok": False, "error": error})
        return None

    def _emit_model(self, ev):
        if ev is not None and ev != self.model:
            self.model = ev
            self.emit(ev)

    def _set_model(self, value):
        """``session/set_config_option`` with configId ``model`` and a value
        Hermes offered; nothing else is ever set from the box."""
        if self.prompt_rid is not None or self._btw_active():
            raise OpError("a reply is still running; change the model when it is done")
        if self.model is None:
            raise OpError("no model list has arrived yet")
        if not isinstance(value, str) or value not in [o["value"] for o in self.model["options"]]:
            raise OpError("that model was not offered")
        if value == self.model.get("current"):
            # Hermes answers a switch to the model already in use with "Internal error".
            self.emit(dict(self.model))
            return None
        rid = self._request("session/set_config_option",
                            {"sessionId": self.acp_session_id, "configId": MODEL_CONFIG_ID, "value": value})
        self.model_rids[_rid_key(rid)] = value
        return None

    def _model_result(self, message):
        value = self.model_rids.pop(_rid_key(message.get("id")))
        result = message.get("result")
        if not isinstance(result, dict):
            error = message.get("error")
            text = error.get("message") if isinstance(error, dict) else None
            self.emit({"ev": "error", "error": f"model change failed: {text or 'no result'}"})
            return
        ev = model_event(result.get("configOptions"))
        if ev is None and self.model is not None:
            # A reply without the list (the non-gateway adapter answers []).
            ev = dict(self.model, current=value)
        self._emit_model(ev)

    def _answer(self, op):
        if "rid" not in op:
            raise OpError("answer needs the rid of the question")
        ask = self.asks.get(_rid_key(op["rid"]))
        if ask is None:
            raise OpError("no such question is waiting")
        result = ask.reply(op)
        key = _rid_key(op["rid"])
        del self.asks[key]
        if key in self.btw_asks:
            self.btw_asks.discard(key)
            self.btw_activity = time.monotonic()
        elif self.prompt_rid is not None:
            self.turn_activity = time.monotonic()
        self._send({"id": ask.rid, "result": result})

    # -- messages from the agent
    def _agent_message(self, message):
        method = message.get("method")
        params = message.get("params") if isinstance(message.get("params"), dict) else {}
        on_btw = self.btw_sid is not None and params.get("sessionId") == self.btw_sid
        if "id" not in message:
            sid = params.get("sessionId")
            if method == "session/update" and (
                    (isinstance(sid, str) and sid in self.btw_sids)
                    or (self._btw_active() and sid != self.acp_session_id)):
                # r13-btw: the fork's own updates go to the side sheet only;
                # whatever it replays before the fork answers is dropped.
                ev = normalize_update(params.get("update")) if on_btw else None
                if ev is not None and ev["ev"] == "text" and self.btw_prompt_rid is not None:
                    self.emit({"ev": "btw_text", "text": ev["text"]})
                return
            if method == "session/update":
                ev = normalize_update(params.get("update"))
                # session/resume replays the whole history before it answers; none of it is this turn.
                if ev is not None and ev["ev"] == "commands":
                    self.builtin_commands = ev["items"]
                    self._emit_commands()
                elif ev is not None and ev["ev"] == "model":
                    if self.acp_session_id is not None:
                        self._emit_model(ev)
                elif ev is not None and (self.acp_session_id is not None or ev["ev"] == "title"):
                    if self.steer_rids and ev["ev"] == "text" and ev["text"].startswith(STEER_ACK_PREFIX):
                        ev = {"ev": "steer", "text": ev["text"].strip()}
                    if self.prompt_rid is not None and ev["ev"] != "title":
                        self._accept()
                    self.emit(ev)
            return
        rid = message["id"]
        made = None
        req_sid = params.get("sessionId")
        late_btw = ((not on_btw or self.btw_prompt_rid is None)
                    and isinstance(req_sid, str) and req_sid in self.btw_sids)
        if late_btw and method == "elicitation/create":
            self._send({"id": rid, "result": {"action": "decline"}})
            return
        if late_btw and method == "session/request_permission":
            # r13-btw: a finished side question never asks the user.
            self._send({"id": rid, "result": {"outcome": {"outcome": "cancelled"}}})
            return
        if method == "elicitation/create":
            made = _clarify_ask(rid, params)
            if made is None:
                self._send({"id": rid, "result": {"action": "decline"}})
                return
        elif method == "session/request_permission":
            made = _approval_ask(rid, params)
            if made is None:
                self._send({"id": rid, "result": {"outcome": {"outcome": "cancelled"}}})
                return
        else:
            self._send({"id": rid, "error": {"code": -32601, "message": "not supported"}})
            return
        ask, ev = made
        self.asks[_rid_key(rid)] = ask
        if on_btw:
            self.btw_asks.add(_rid_key(rid))
            ev = {**ev, "btw": True}
        elif self.prompt_rid is not None:
            self._accept()
        self.emit(ev)

    def _steer_result(self, message):
        self.steer_rids.discard(message.get("id"))
        receipt = self.steer_receipts.pop(_rid_key(message.get("id")), None)
        if isinstance(message.get("result"), dict) and receipt is not None:
            self.emit({"ev": "accepted", **receipt})
        if not isinstance(message.get("result"), dict):
            error = message.get("error")
            text = error.get("message") if isinstance(error, dict) else None
            self.emit({"ev": "error", "error": f"割り込みが届かなかった: {text or 'error'}"})

    def _prompt_result(self, message):
        result = message.get("result")
        if isinstance(result, dict):
            stop = result.get("stopReason") if isinstance(result.get("stopReason"), str) else None
            self._end_turn(stop, None)
        else:
            error = message.get("error")
            text = error.get("message") if isinstance(error, dict) else None
            self._end_turn(None, str(text or "the turn failed"))

    def _end_turn(self, stop, error):
        self.prompt_rid = None
        self.turn_started = self.turn_activity = None
        # r13-btw: a side question's pending approval outlives the box turn.
        self.asks = {k: v for k, v in self.asks.items() if k in self.btw_asks}
        receipt, self.receipt, self.accepted = self.receipt, None, False
        self.emit({"ev": "done", "stop": stop, "error": error, **(receipt or {})})


def serve(stdin, emit):
    """``--acp``: run one input-box session until close, EOF or a timeout."""
    Session(emit).run(stdin)

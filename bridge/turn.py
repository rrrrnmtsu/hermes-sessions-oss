"""One input-box turn, streamed: ``bridge/main.py --turn``.

Unlike every other op this one does not answer with a single JSON object.
It runs ``hermes -p <profile> chat --format stream-json -Q`` on the owning
host and relays each event as one JSON line on stdout while it streams, so
the native UI can show the reply as it is written. The final line is always
``{"event": "end", ...}`` and carries the re-read preview of the session,
so the UI never has to schedule a second read that could race the turn.

The prompt never rides in argv: it is fed on stdin and Hermes reads it with
``--query-file /dev/stdin``, so quotes, ``$(...)`` and newlines reach Hermes
byte for byte, over SSH included (OpenSSH re-joins argv for the remote shell).
"""

import json
import os
import queue
import re
import signal
import subprocess
import threading

from bridge import transport
from bridge.commands_probe import REFUSED as _REFUSED_COMMANDS
from bridge.launch import _REMOTE_LAUNCH_ENV, _local_launch_root, _validate_explicit_path
from bridge.sanitize import validate_cli_profile, validate_identifier

MAX_PROMPT_CHARS = 32_000
# A turn can legitimately run tools for a long time; this only bounds a hang.
DEFAULT_TIMEOUT_SECONDS = 1800
_SESSION_ID_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.:-]{0,199}")
_TURN_FIELDS = frozenset({"op", "connection_id", "profile", "resume_id", "cwd", "prompt", "config_path"})


def validate_session_id(value):
    if not isinstance(value, str) or _SESSION_ID_RE.fullmatch(value) is None:
        raise ValueError("session id must be a plain Hermes session id")
    return value


def validate_request(req):
    if set(req) - _TURN_FIELDS:
        raise ValueError("turn accepts only connection_id/profile/resume_id/cwd/prompt")
    validate_identifier(req.get("connection_id"), "connection_id")
    validate_cli_profile(req.get("profile"))
    prompt = req.get("prompt")
    if not isinstance(prompt, str) or not prompt.strip():
        raise ValueError("prompt must be nonempty text")
    if len(prompt) > MAX_PROMPT_CHARS:
        raise ValueError(f"prompt exceeds {MAX_PROMPT_CHARS} characters")
    first = prompt.split(None, 1)[0]
    if first.startswith("/") and first[1:].split("@", 1)[0].lower() in _REFUSED_COMMANDS:
        # The fallback path must refuse what the ACP session refuses.
        raise ValueError(f"{first.split('@', 1)[0]} は入力欄からは送れません")
    resume_id, cwd = req.get("resume_id"), req.get("cwd")
    if (resume_id is None) == (cwd is None):
        raise ValueError("a turn either resumes a session or starts one in an explicit cwd")
    if resume_id is not None:
        validate_session_id(resume_id)
    else:
        _validate_explicit_path(cwd, "cwd")


def build_command(connection, profile, resume_id, cwd, config):
    """(argv, env, cwd) of the process that runs the turn."""
    chat = ["-p", profile, "chat", "--query-file", "/dev/stdin", "--format", "stream-json", "-Q"]
    # A new session is tagged as an ordinary CLI conversation: -Q alone would
    # record it as 'oneshot', which the Conversations view treats as
    # non-interactive and hides. A resumed session keeps its own source.
    chat += ["--resume", resume_id] if resume_id is not None else ["--in", cwd, "--source", "cli"]
    return hermes_command(connection, config, chat)


def hermes_command(connection, config, hermes_args):
    """(argv, env, cwd) running ``hermes <hermes_args>`` on the owning host:
    the configured common HERMES_HOME locally, the fixed quoted resume-style
    SSH command remotely. Shared by ``--turn`` and ``--acp``."""
    if connection.get("kind") == "local":
        root = _local_launch_root(config)
        argv = [config.get("hermes_executable", "hermes"), *hermes_args]
        return argv, {**os.environ, "HERMES_HOME": root}, os.path.expanduser("~")
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    remote = [*_REMOTE_LAUNCH_ENV, connection.get("remoteHermesPath") or "hermes", *hermes_args]
    timeout = config.get("ssh_timeout_seconds", 12)
    return transport.build_ssh_cli_argv(connection, alias, timeout, remote), None, None


def _first_line(text, limit=80):
    lines = text.splitlines() or [""]
    out = lines[0][:limit]
    return out + "…" if len(lines[0]) > limit or len(lines) > 1 else out


def _tool_summary(tool_input):
    if isinstance(tool_input, dict):
        for key in ("command", "path", "file_path", "query", "url", "pattern"):
            if isinstance(tool_input.get(key), str):
                return _first_line(tool_input[key])
    return "" if tool_input is None else _first_line(json.dumps(tool_input, ensure_ascii=False))


def _tool_ok(output):
    """A terminal tool reports failure (including a blocked command) inside its JSON output."""
    try:
        value = json.loads(output)
    except (TypeError, ValueError):
        return True
    if not isinstance(value, dict):
        return True
    code = value.get("exit_code")
    return value.get("error") is None and (code is None or code == 0)


def parse_line(line):
    """Events in one line of Hermes output. The ``Session:`` banner comes on
    stderr, early; the closing ``result`` repeats the id."""
    line = line.strip()
    if line.startswith("Session: "):
        sid = line[len("Session: "):].strip()
        return [{"event": "session", "id": sid}] if _SESSION_ID_RE.fullmatch(sid) else []
    if not line.startswith("{"):
        return []
    try:
        value = json.loads(line)
    except ValueError:
        return []
    if not isinstance(value, dict):
        return []
    kind = value.get("type")
    if kind == "text":
        return [{"event": "text", "text": str(value.get("text") or "")}]
    if kind == "tool_use":
        return [{"event": "tool", "name": str(value.get("name") or ""), "what": _tool_summary(value.get("input"))}]
    if kind == "tool_result":
        return [{"event": "tool_done", "name": str(value.get("name") or ""), "ok": _tool_ok(value.get("output"))}]
    if kind == "result":
        out = []
        sid = value.get("session_id")
        if isinstance(sid, str) and _SESSION_ID_RE.fullmatch(sid):
            out.append({"event": "session", "id": sid})
        code = value.get("exit_code") or 0
        out.append({"event": "done", "error": None if code == 0 else f"hermes exited with code {code}"})
        return out
    return []


def stream(argv, env, cwd, prompt, emit, timeout):
    """Run the turn, emitting events; returns (session id, error or None).

    The process gets its own group so a timeout also ends what Hermes or SSH
    started; the turn is bounded like every other bridge subprocess.
    """
    try:
        child = subprocess.Popen(
            argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=env, cwd=cwd, text=True, encoding="utf-8", errors="replace", start_new_session=True,
        )
    except OSError as exc:
        return None, f"could not start hermes: {exc}"
    timed_out = threading.Event()

    def kill():
        timed_out.set()
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    timer = threading.Timer(timeout, kill)
    timer.daemon = True
    timer.start()
    lines = queue.Queue()

    def pump(pipe, is_err):
        for line in pipe:
            lines.put((is_err, line))
        lines.put(None)

    readers = [threading.Thread(target=pump, args=(p, e), daemon=True)
               for p, e in ((child.stdout, False), (child.stderr, True))]
    for reader in readers:
        reader.start()
    try:
        child.stdin.write(prompt)
        child.stdin.close()
    except OSError:
        pass
    session, error, done, last_err, open_pipes = None, None, False, "", 2
    while open_pipes:
        item = lines.get()
        if item is None:
            open_pipes -= 1
            continue
        is_err, line = item
        if is_err and line.strip() and "Command helper" not in line and not line.startswith("Session: "):
            last_err = line.strip()
        for ev in parse_line(line):
            if done:
                break
            if ev["event"] == "session":
                if session is not None:
                    continue
                session = ev["id"]
            if ev["event"] == "done":
                done, error = True, ev["error"]
                continue
            emit(ev)
    for reader in readers:
        reader.join()
    child.stdout.close()
    child.stderr.close()
    code = child.wait()
    timer.cancel()
    if timed_out.is_set():
        return session, f"turn timed out after {timeout:g}s and was stopped"
    if not done:
        error = last_err or f"hermes ended without a reply (exit {code})"
    return session, error


def run(req, connection, config, preview, emit):
    """Stream one turn, then the re-read preview in the closing ``end`` line."""
    validate_request(req)
    argv, env, cwd = build_command(connection, req["profile"], req.get("resume_id"), req.get("cwd"), config)
    timeout = config.get("turn_timeout_seconds", DEFAULT_TIMEOUT_SECONDS)
    session, error = stream(argv, env, cwd, req["prompt"], emit, timeout)
    end = {"event": "end", "ok": error is None, "error": error, "session_id": session}
    if session is not None:
        try:
            end["preview"] = preview({
                "connection_id": req["connection_id"], "profile": req["profile"], "id": session,
            })
        except Exception as exc:  # noqa: BLE001 - the turn already happened; report, don't hide it
            end["preview_error"] = str(exc)
    emit(end)

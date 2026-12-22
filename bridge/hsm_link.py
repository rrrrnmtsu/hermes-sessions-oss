"""Hand an exact owner to the external ``hsm`` companion's chat pane.

hsm owns herdr pane creation/de-duplication; this module only validates the
exact owner, runs one bounded argv and reports hsm's one-line result.
"""
import os
import signal
import subprocess
import tempfile

from bridge.operations import _scope
from bridge.sanitize import strip_control_sequences

HSM_TIMEOUT_SECONDS = 30
MAX_OUTPUT_BYTES = 64 * 1024
MAX_MESSAGE_CHARS = 200
REAP_SECONDS = 2


class HsmFailed(Exception):
    """Safe, sanitized hsm failure for the status line."""


def validate_owner(connection, profile, session_id):
    _scope(connection, profile, session_id)
    # Positional argv values starting with "-" would be parsed as hsm flags.
    # Rejecting is validation; prefixing "--" would change hsm's exact argv.
    for field, value in (("connection_id", connection["id"]), ("id", session_id)):
        if value.startswith("-"):
            raise ValueError(f"{field} must not start with '-'")


def _executable(config):
    from bridge.operations import _literal_path
    # Validated here, not in load_config, so a bad hsm_path cannot block other ops.
    try:
        path = _literal_path(config.get("hsm_path"))
    except ValueError as exc:
        raise HsmFailed(f"config hsm_path is invalid: {exc}") from exc
    if not os.path.isfile(path):
        raise HsmFailed(f"hsm not found at {path}")
    if not os.access(path, os.X_OK):
        raise HsmFailed(f"hsm at {path} is not executable")
    return path


def _first_line(output):
    output.seek(0)
    text = strip_control_sequences(output.read(MAX_OUTPUT_BYTES).decode("utf-8", errors="replace"))
    line = next((part.strip() for part in text.splitlines() if part.strip()), "")
    return line[:MAX_MESSAGE_CHARS]


def _kill_group(process):
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        # macOS: EPERM while the exited leader is unreaped. Reap it, then the
        # group (still holding any grandchildren) can be signalled again.
        try:
            process.wait(timeout=REAP_SECONDS)
        except subprocess.TimeoutExpired:
            process.kill()
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    try:
        process.wait(timeout=REAP_SECONDS)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=REAP_SECONDS)


def open_in_hsm(connection, profile, session_id, config, timeout=HSM_TIMEOUT_SECONDS):
    validate_owner(connection, profile, session_id)
    argv = [_executable(config), "chat", "--open", connection["id"], profile, session_id]
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        try:
            # Own session so a timeout kills herdr helpers hsm started too.
            process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=stdout,
                                       stderr=stderr, start_new_session=True)
        except OSError as exc:
            raise HsmFailed(f"hsm could not start: {exc.strerror or type(exc).__name__}") from exc
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            try:
                _kill_group(process)
            except (OSError, subprocess.TimeoutExpired):
                pass  # cleanup is bounded best effort; the result stays a timeout
            raise HsmFailed(f"hsm timed out after {timeout:g}s") from exc
        if code:
            # Errors conventionally go to stderr; stdout may hold progress lines.
            line = _first_line(stderr) or _first_line(stdout)
            raise HsmFailed(f"hsm exited with code {code}" + (f": {line}" if line else ""))
        # stderr warnings must never stand in for hsm's actual result line.
        line = _first_line(stdout)
    return {"ok": True, "message": line or "hsm chat pane opened",
            "connection_id": connection["id"], "profile": profile, "id": session_id}

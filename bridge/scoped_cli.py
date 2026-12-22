"""Exact-owner pin/rename adapter for the existing sessions CLI, not a SQL writer.

Only the published managed-runtime script seam is adapted. Unknown Core/CLI
source shapes are unsupported before a normal SessionDB constructor is called.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile

from bridge import operations, transport
from bridge.conversations import resolve_conversation
from bridge.homes import discover_profile_homes
from bridge.sanitize import validate_identifier


class ScopedCliFailed(Exception):
    """Sanitized managed sessions CLI refusal/failure."""


def prepare_pin(root, profile, session_id, pinned):
    validate_identifier(profile, "profile")
    validate_identifier(session_id, "id")
    if (profile.startswith(("-", ".")) or "/" in profile or "\\" in profile
            or type(pinned) is not bool):
        raise ValueError("invalid pin owner or flag")
    root = os.path.abspath(os.path.expanduser(root))
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise ValueError("profile unavailable")
    home = os.path.realpath(homes[profile])
    owner = resolve_conversation(os.path.join(home, "state.db"), session_id, include_archived=True)
    if owner["root_id"] != session_id:
        raise ValueError("pin requires the stable logical root")
    return {"root": root, "profile": profile, "id": session_id, "pinned": pinned,
            "profile_home": home, "lineage_ids": owner["lineage_ids"]}


# These functions are executed unchanged in the private managed CLI program.
_PIN_FUNCTIONS = r'''
def require_pin_cli_contract(core, commands, parser, *, rename=False):
    import functools, hashlib, inspect, textwrap
    require_archive_transaction_contract(core)
    methods = {
        "__init__": "b10e79f03f1e4e05009d2bea540252c593522deb53dd61c445590729be7f993b",
        "set_session_pinned": "cf0189edec2a7618055640877607a258719582c877a6146ac553ab9a054a73bd",
        "_set_lineage_column": "efbced550fb2e12f3908da69ba733917273b3d0882b9d9e68e99dd7a5c791966",
        "resolve_session_id": "b92609e3c7d094224d4e208012dd8769df437e0d161ddd5e5e8d14f9f8962bd9",
    }
    functions = [(getattr(core, name, None), digest) for name, digest in methods.items()]
    functions += [
        (commands.cmd_sessions, "2e672e58cfbce57dab94385fd38689794e4b8f9e39e6d8ba7d77696e9529e3cf"),
        (commands._cmd_pin, "181b15d35261ee6dd88658c4ddf640c509bb19adc01ca4dad40565eeeb474bb4"),
        # Refreshed from Core f0d94882e89 (pinned text was b5eb5ee7a8a; since then only
        # refresh-prompts, optimize-storage help text and one blank line changed).
        (parser.build_sessions_parser, "c150b81c34dda316195fe20907986eb67adf3137070896986eeefc6b95affdfa"),
    ]
    from hermes_cli import profiles
    functions += [
        (profiles.resolve_profile_env, "e493c87fc963b6793b3e0122d039ed551ecd325f40760deb064f76ae83ea1379"),
        (profiles.profile_root_for_env_home, "07a79a11b9119069492d7862aa479ef8f1bb7c66d56ec03b9dceb6bf0deedc7f"),
    ]
    if rename:
        functions += [
            (core.set_session_title, "e718a572eea33aca1ce2c6c7eeaaaaa8264e0845060b1de886b625c2da2289f5"),
            (core._set_session_title, "0ea7176ba1301678169bfb1cc3a5637cfcae135279a9a1ae847f062456530a36"),
            (core._set_session_title_in_transaction, "45f99bf1e7488e0ecef5ef4cb04a74829d170aa612bcc3e253d6afb7ce68d25c"),
            (core.sanitize_title, "2e3cf2a1d2d41fbba1810a2abcc7ec6ccab7e49a32a9b8d535927bb602b5ecce"),
            (core._resolve_title_conflict, "35d0de89f46f7c70206cf9db5a5a82f544ae9f181e3f58471f51d7cf0a808024"),
            (commands._cmd_rename, "8d71bf8c334d627e3404724f7a3f1134d7c1607749e51365b2171abbe0b13375"),
        ]
    for function, digest in functions:
        if (not inspect.isfunction(function)
                or hashlib.sha256(textwrap.dedent(inspect.getsource(function)).encode("utf-8")).hexdigest() != digest):
            raise ValueError("unsupported Core pin CLI contract")
    for action, flag in (("pin", True), ("unpin", False)):
        handler = commands._DB_HANDLERS.get(action)
        if (not isinstance(handler, functools.partial) or handler.func is not commands._cmd_pin
                or handler.args or handler.keywords != {"pinning": flag}
                or action in commands._PRE_DB_HANDLERS or action in commands._OBSERVATIONAL_DB_ACTIONS):
            raise ValueError("unsupported Core pin CLI dispatch")
    if rename and (commands._DB_HANDLERS.get("rename") is not commands._cmd_rename
                   or "rename" in commands._PRE_DB_HANDLERS or "rename" in commands._OBSERVATIONAL_DB_ACTIONS):
        raise ValueError("unsupported Core rename CLI dispatch")


def guarded_pin_class(core, request):
    from pathlib import Path
    from hermes_constants import get_hermes_home
    home = Path(request["profile_home"])
    expected = request["lineage_ids"]
    target = request["id"]

    class GuardedSessionDB(core):
        _pin_guard_active = False
        _rename_guard_active = False

        def __init__(self, *args, **kwargs):
            # The CLI owns construction. Check its actual selection BEFORE any
            # normal constructor/storage initialization, never redirect it here.
            if (args or set(kwargs) != {"db_path", "read_only"}
                    or kwargs["read_only"] is not False
                    or Path(kwargs["db_path"]).resolve() != (home / "state.db").resolve()
                    or Path(get_hermes_home()).resolve() != home.resolve()):
                raise ValueError("CLI selected a different profile/database")
            if "title" not in request:
                assert_archive_api_scope(home / "state.db", target, expected)
            current = prepare_pin(request["root"], request["profile"], target, request["pinned"])
            if current["lineage_ids"] != expected or current["profile_home"] != request["profile_home"]:
                raise ValueError("CLI logical owner changed before construction")
            super().__init__(**kwargs)

        def set_session_pinned(self, session_id, pinned):
            if session_id != target or pinned is not request["pinned"]:
                raise ValueError("CLI selected a different pin target")
            self._pin_guard_active = True
            try:
                return super().set_session_pinned(session_id, pinned)
            finally:
                # Pin(True) has TWO transactions. Never clear after the first.
                self._pin_guard_active = False

        def set_session_title(self, session_id, title):
            if (session_id != expected[-1] or title != request.get("title")
                    or self.sanitize_title(title) != title):
                raise ValueError("CLI selected a different rename target")
            self._rename_guard_active = True
            try:
                return super().set_session_title(session_id, title)
            finally:
                self._rename_guard_active = False

        def _execute_write(self, fn, *args, **kwargs):
            if not (self._pin_guard_active or self._rename_guard_active):
                return super()._execute_write(fn, *args, **kwargs)
            def guarded(conn):
                if not conn.in_transaction:
                    raise ValueError("Core pin callback is not atomic")
                if self._rename_guard_active:
                    from bridge.conversations import _conv_index, _conv_resolve
                    current = _conv_resolve(_conv_index(conn), target, include_archived=True)
                    if current["root_id"] != target or current["lineage_ids"] != expected:
                        raise ValueError("rename logical ownership changed")
                    # Core may clear an existing title holder as part of a
                    # rename. Never let that touch another logical owner.
                    conflicts = conn.execute("SELECT id FROM sessions WHERE title = ?", (request["title"],)).fetchall()
                    if any(row[0] not in expected for row in conflicts):
                        raise ValueError("rename title belongs to another owner")
                else:
                    assert_archive_connection_scope(conn, target, expected)
                return fn(conn)
            # Core owns BEGIN IMMEDIATE, retries, storage/lease checks, commit,
            # rollback and accounting. This wrapper adds only a read fence.
            return super()._execute_write(guarded, *args, **kwargs)

    return GuardedSessionDB


def execute_pin_cli(request):
    import argparse, os
    import hermes_state
    from hermes_cli import sessions_cmd as commands
    from hermes_cli.subcommands import sessions as parser
    from hermes_cli.profiles import resolve_profile_env
    from pathlib import Path
    rename = "title" in request
    require_pin_cli_contract(hermes_state.SessionDB, commands, parser, rename=rename)
    adapter = guarded_pin_class(hermes_state.SessionDB, request)
    original = hermes_state.SessionDB
    hermes_state.SessionDB = adapter
    try:
        cli = argparse.ArgumentParser(prog="hermes")
        cli.add_argument("-p", "--profile", required=True)
        parser.build_sessions_parser(cli.add_subparsers(dest="command"), cmd_sessions=commands.cmd_sessions)
        argv = ["-p", request["profile"], "sessions"]
        argv += (["rename", "--", request["lineage_ids"][-1], request["title"]] if rename
                 else ["pin" if request["pinned"] else "unpin", "--", request["id"]])
        args = cli.parse_args(argv)
        # Explicit default is mandatory: omitted -p would inherit sticky or
        # named HERMES_HOME. Use Core's real root/profile resolver unchanged.
        os.environ["HERMES_HOME"] = request["root"]
        selected = resolve_profile_env(args.profile)
        if Path(selected).resolve() != Path(request["profile_home"]).resolve():
            raise ValueError("CLI profile selection differs from requested owner")
        os.environ["HERMES_HOME"] = selected
        status = commands.cmd_sessions(args)
        if status not in (None, 0):
            raise ValueError("sessions CLI refused pin")
    finally:
        hermes_state.SessionDB = original
'''


def _read_bundle():
    # Same read-only classifiers locally and remotely; no Core bootstrap here.
    names = ("sanitize", "homes", "projects", "dbquery", "conversations", "history")
    sources = {name: (Path(__file__).parent / (name + ".py")).read_text(encoding="utf-8") for name in names}
    return ("import sys, types\n"
            "pkg = types.ModuleType('bridge'); pkg.__path__ = []; sys.modules['bridge'] = pkg\n"
            + "sources = " + repr(sources) + "\n"
            + "for name, source in sources.items():\n"
            + " m = types.ModuleType('bridge.' + name); m.__file__ = '<bundled-' + name + '>'; sys.modules[m.__name__] = m; setattr(pkg, name, m); exec(compile(source, m.__file__, 'exec'), m.__dict__)\n")


def pin_program():
    import inspect
    return (_read_bundle() + "import json, os, contextlib\n"
            + "from bridge.sanitize import validate_identifier\nfrom bridge.homes import discover_profile_homes\nfrom bridge.conversations import resolve_conversation\n"
            + inspect.getsource(prepare_pin) + operations._CORE_ARCHIVE_SCOPE_GUARD + _PIN_FUNCTIONS
            + '''
request = json.load(sys.stdin)
result = {"ok": False}
try:
    current = prepare_pin(request["root"], request["profile"], request["id"], request["pinned"])
    if any(current[key] != request[key] for key in ("profile_home", "lineage_ids") if key in request):
        raise ValueError("logical pin owner changed")
    if "title" in request:
        title = request["title"]
        if (not isinstance(title, str) or not title.strip() or len(title) > 240
                or any(ord(ch) < 32 or 127 <= ord(ch) <= 159 for ch in title)):
            raise ValueError("invalid rename title")
        current["title"] = title
    os.environ["HERMES_HOME"] = current["profile_home"]
    with open(os.devnull, "w") as quiet, contextlib.redirect_stdout(quiet), contextlib.redirect_stderr(quiet):
        execute_pin_cli(current)
    after = prepare_pin(current["root"], current["profile"], current["id"], current["pinned"])
    if after["lineage_ids"] != current["lineage_ids"] or after["profile_home"] != current["profile_home"]:
        raise ValueError("logical owner changed before readback")
    result = {"ok": True, "target": current["lineage_ids"][-1] if "title" in current else current["id"]}
except Exception:
    pass
print(json.dumps(result))
''')


def _capture(argv, timeout, *, env=None, payload=None):
    with tempfile.TemporaryFile() as output:
        try:
            proc = subprocess.run(argv, input=payload, stdout=output, stderr=subprocess.DEVNULL,
                                  timeout=timeout, env=env)
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise ScopedCliFailed("managed sessions CLI failed or timed out") from exc
        if proc.returncode or output.tell() > 64000:
            raise ScopedCliFailed("managed sessions CLI failed")
        output.seek(0)
        try:
            return json.load(output)
        except (ValueError, UnicodeError) as exc:
            raise ScopedCliFailed("managed sessions CLI protocol unavailable") from exc


def _local(request, executable, timeout):
    env = dict(os.environ, HERMES_HOME=request["profile_home"])
    runtime = _capture([executable, "--print-runtime-command", "--module", "runpy"], timeout, env=env)
    prefix = operations._runtime_script_command(runtime)
    with tempfile.TemporaryDirectory(prefix=".pin-cli-") as stage:
        path = os.path.join(stage, "pin.py")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            output.write(pin_program())
        result = _capture(prefix + [path], timeout, env=env, payload=json.dumps(request).encode("utf-8"))
    if not isinstance(result, dict) or result.get("ok") is not True:
        raise ScopedCliFailed("managed sessions CLI rejected the pin owner or runtime")
    if result.get("target") != (request["lineage_ids"][-1] if "title" in request else request["id"]):
        raise ScopedCliFailed("managed sessions CLI returned another target")
    return result


def pin_local(root, profile, session_id, pinned, executable, timeout):
    _local(prepare_pin(root, profile, session_id, pinned), executable, timeout)


def rename_local(root, profile, session_id, title, executable, timeout):
    request = prepare_pin(root, profile, session_id, False)
    return _local({**request, "title": title}, executable, timeout)["target"]


def _remote(connection, alias, root, profile, session_id, pinned, executable, timeout, *, title=None):
    validate_identifier(connection.get("id"), "connection_id")
    validate_identifier(profile, "profile")
    validate_identifier(session_id, "id")
    if type(pinned) is not bool:
        raise ValueError("pin requires a boolean")
    runtime_argv = transport.build_ssh_cli_argv(connection, alias, timeout,
        [executable, "--print-runtime-command", "--module", "runpy"])
    runtime = operations._runtime_script_command(_capture(runtime_argv, timeout), stdin_program=True)
    argv = transport.build_ssh_cli_argv(connection, alias, timeout, runtime)
    request = {"root": root, "profile": profile, "id": session_id, "pinned": pinned}
    if title is not None:
        request["title"] = title
    program = ("import sys, io\nsys.stdin = io.TextIOWrapper(io.BytesIO("
               + repr(json.dumps(request).encode("utf-8")) + "))\n" + pin_program()).encode("utf-8")
    result = _capture(argv, timeout, payload=program)
    if not isinstance(result, dict) or result.get("ok") is not True:
        raise ScopedCliFailed("remote managed sessions CLI rejected the pin owner or runtime")
    validate_identifier(result.get("target"), "id")
    if title is None and result["target"] != session_id:
        raise ScopedCliFailed("remote managed sessions CLI returned another target")
    return result


def pin_over_ssh(connection, alias, root, profile, session_id, pinned, executable, timeout):
    _remote(connection, alias, root, profile, session_id, pinned, executable, timeout)


def rename_over_ssh(connection, alias, root, profile, session_id, title, executable, timeout):
    return _remote(connection, alias, root, profile, session_id, False, executable, timeout, title=title)["target"]

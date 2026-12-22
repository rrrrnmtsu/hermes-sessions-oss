"""Explicit owner-scoped operations. Stdlib only, no prompts or SQL writes.

Bodies remain in bounded private staging or the explicitly selected output;
responses contain metadata only. CLI stdout/stderr never becomes a diagnostic.
"""
import hashlib
import json
import os
import re
import stat
import subprocess
import tempfile
import time
from pathlib import Path
import urllib.request
from urllib.request import HTTPRedirectHandler, Request

MAX_EXPORT_BYTES = 8 * 1024 * 1024
MAX_ARTIFACT_BYTES = 16 * 1024 * 1024
_CONTROL = re.compile(r"[\x00-\x1f\x7f-\x9f]")


class OperationFailed(Exception):
    """Sanitized operation failure; never contains transcript or CLI output."""


class UnsupportedOperation(OperationFailed):
    """A precise supported mechanism or its policy approval is unavailable."""


def _literal_path(value):
    if (not isinstance(value, str) or not value.startswith("/") or len(value.encode("utf-8")) > 4096
            or _CONTROL.search(value) or any(c in value for c in "$`~")
            or any(p in (".", "..") for p in value.split("/"))):
        raise ValueError("path must be absolute and literal without traversal or expansion")
    return value


def _scope(connection, profile, session_id=None):
    from bridge.sanitize import validate_identifier
    validate_identifier(connection.get("id"), "connection_id")
    validate_identifier(profile, "profile")
    if profile.startswith(("-", ".")) or "/" in profile or "\\" in profile:
        raise ValueError("invalid profile")
    validate_identifier(session_id, "id")


def _directory_fd(path, *, create=False):
    """Walk from / with no-follow directory FDs, including every ancestor."""
    _literal_path(path)
    fd = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.split("/"):
            if part:
                try:
                    next_fd = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                except FileNotFoundError:
                    if not create:
                        raise
                    try:
                        os.mkdir(part, 0o700, dir_fd=fd)
                    except FileExistsError:
                        pass  # raced a creator: the no-follow open decides
                    next_fd = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                os.close(fd)
                fd = next_fd
        return fd
    except BaseException:
        os.close(fd)
        raise


def _local_root(config):
    return os.path.expanduser(config.get("local_hermes_home") or os.environ.get("HERMES_HOME") or "~/.hermes")


def _owner(root, profile, session_id, include_archived=True):
    from bridge.conversations import resolve_conversation
    from bridge.dbquery import read_session_row
    from bridge.homes import discover_profile_homes
    homes = discover_profile_homes(root)
    if profile not in homes:
        raise ValueError("profile does not exist")
    db = os.path.join(homes[profile], "state.db")
    resolved = resolve_conversation(db, session_id, include_archived=include_archived)
    if resolved["root_id"] != session_id:
        raise ValueError("operation requires the selected logical root, not a physical alias")
    rows = [read_session_row(db, sid) for sid in resolved["lineage_ids"]]
    if any(row is None for row in rows):
        raise ValueError("owner is unavailable or hidden")
    present_rows = [row for row in rows if row is not None]
    if any(row.get("hidden") for row in present_rows):
        raise ValueError("owner is unavailable or hidden")
    return db, resolved, present_rows


def _executable(config):
    executable = config.get("hermes_executable")
    return "hermes" if executable in (None, "hermes") else _literal_path(executable)


def _stage_base(config):
    base = _literal_path(config["cache_dir"])
    # The manager's cache is metadata-only. Operation bodies use private
    # disposable subdirectories, never write_cache or a durable body cache.
    fd = _directory_fd(base, create=True)
    try:
        if os.fstat(fd).st_mode & 0o077:
            raise ValueError("staging parent must be private")
    finally:
        os.close(fd)
    return base


def _check_export_stage(stage):
    total, count = 0, 0
    with os.scandir(stage) as entries:
        for entry in entries:
            info = entry.stat(follow_symlinks=False)
            total += info.st_size
            count += 1
            if not stat.S_ISREG(info.st_mode) or total > MAX_EXPORT_BYTES + 64000 or count > 4:
                raise OperationFailed("export staging exceeded its size/type bound")


def _run_export_cli(argv, root, timeout):
    env = dict(os.environ)
    env["HERMES_HOME"] = root
    output = argv[-1]
    stage = output if os.path.isdir(output) else os.path.dirname(output)
    process = None
    try:
        # Never apply RLIMIT_FSIZE to Hermes: that would also constrain
        # core state.db/WAL writes during normal CLI initialization. Bound
        # ONLY this private export directory while the CLI runs instead.
        process = subprocess.Popen(argv, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + timeout
        while True:
            code = process.poll()
            _check_export_stage(stage)
            if code is not None:
                if code:
                    raise OperationFailed("export CLI failed")
                break
            if time.monotonic() >= deadline:
                raise OperationFailed("export CLI timed out")
            time.sleep(0.05)
        process.wait(timeout=1)
    except BaseException as exc:
        if process is not None and process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        if isinstance(exc, (OSError, subprocess.TimeoutExpired)):
            raise OperationFailed("export CLI failed or timed out") from exc
        raise


def _read_bounded_regular(path, limit):
    parent, name = os.path.split(_literal_path(path))
    directory = _directory_fd(parent)
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    finally:
        os.close(directory)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > limit or info.st_mode & 0o111:
            raise OperationFailed("file is executable, nonregular, or exceeds the size limit")
        with os.fdopen(fd, "rb", closefd=False) as stream:
            data = stream.read(limit + 1)
        if len(data) > limit:
            raise OperationFailed("file exceeds the size limit")
        return data
    finally:
        os.close(fd)


def _validate_export_namespace(root, profile):
    from bridge.sanitize import validate_cli_profile
    _literal_path(root)
    if root != root.strip() or Path(root).parent.name == "profiles":
        raise UnsupportedOperation("export requires a literal common Root, not whitespace or a profile-shaped Root")
    try:
        validate_cli_profile(profile)
    except ValueError as exc:
        raise UnsupportedOperation("export requires an exact canonical profile id; normalization is not allowed") from exc


def _export_bytes(root, profile, session_id, fmt, config):
    _validate_export_namespace(root, profile)
    _, before, _ = _owner(root, profile, session_id)
    # Installed markdown filenames embed the raw id. Reject path-like IDs
    # rather than normalizing them into a different owner or escaping stage.
    if "/" in session_id or "\\" in session_id or session_id in (".", ".."):
        raise ValueError("session id is unsafe for the installed exporter")
    with tempfile.TemporaryDirectory(prefix=".export-", dir=_stage_base(config)) as stage:
        output = os.path.join(stage, "export.jsonl")
        argv = [_executable(config), "-p", profile]
        argv += ["sessions", "export", "--format", fmt, "--session-id=" + session_id, "--redact"]
        if fmt == "md":
            argv += ["--lineage", "logical"]
            output = stage
        argv += [output]
        _run_export_cli(argv, root, config.get("ssh_timeout_seconds", 30))
        if fmt == "md":
            files = [os.path.join(stage, p) for p in os.listdir(stage) if p.endswith(".md")]
            if len(files) != 1:
                raise OperationFailed("export did not produce exactly one Markdown file")
            output = files[0]
        data = _read_bounded_regular(output, MAX_EXPORT_BYTES)
        _verify_export(data, fmt, session_id, before["lineage_ids"])
        _, after, _ = _owner(root, profile, session_id)
        if before != after:
            raise OperationFailed("conversation lineage changed during export")
        return data


def _verify_export(data, fmt, session_id, lineage_ids):
    try:
        text = data.decode("utf-8")
        if fmt == "jsonl":
            items = [json.loads(line) for line in text.splitlines() if line.strip()]
            if len(items) != 1 or not isinstance(items[0], dict) or items[0].get("id") != session_id:
                raise ValueError("wrong owner")
        else:
            lines = text.splitlines()
            if not lines or lines[0] != "---":
                raise ValueError("missing frontmatter")
            end = lines.index("---", 1)
            fields = dict(line.split(": ", 1) for line in lines[1:end] if ": " in line)
            # Core's logical MD projection takes its metadata/id from the
            # physical tip while listing the FULL root→tip owner lineage.
            if not lineage_ids or lineage_ids[0] != session_id or json.loads(fields.get("session_id", "null")) != lineage_ids[-1]:
                raise ValueError("wrong owner")
            ids = json.loads(fields.get("lineage_session_ids", json.dumps([session_id])))
            if ids != lineage_ids:
                raise ValueError("wrong lineage")
            marker = re.compile(r"- SHA256 of exported body: `([0-9a-f]{64})`")
            matches = list(marker.finditer(text))
            if len(matches) != 1 or hashlib.sha256(marker.sub("- SHA256 of exported body: `pending`", text).encode("utf-8")).hexdigest() != matches[0].group(1):
                raise ValueError("export digest mismatch")
    except (ValueError, TypeError, KeyError, UnicodeError) as exc:
        raise OperationFailed("export ownership verification failed") from exc


def _output_name(connection, profile, session_id, fmt):
    key = json.dumps([connection["id"], profile, session_id], ensure_ascii=False).encode("utf-8")
    return "session-" + hashlib.sha256(key).hexdigest()[:24] + "." + fmt


def _write_exclusive(directory_fd, name, data):
    fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=directory_fd)
    try:
        with os.fdopen(fd, "wb", closefd=False) as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
    except BaseException:
        os.unlink(name, dir_fd=directory_fd)
        raise
    finally:
        os.close(fd)


def export_session(connection, profile, id, format, destination, config):
    _scope(connection, profile, id)
    if format not in ("md", "jsonl"):
        raise ValueError("export format must be md or jsonl")
    directory = _directory_fd(destination)
    try:
        name = _output_name(connection, profile, id, format)
        try:
            os.stat(name, dir_fd=directory, follow_symlinks=False)
        except FileNotFoundError:
            pass
        else:
            raise FileExistsError("export output already exists")
        if connection.get("kind") == "local":
            data = _export_bytes(_local_root(config), profile, id, format, config)
        else:
            response = _remote_request(connection, {"op": "export", "profile": profile, "id": id, "format": format}, config)
            data = _decode_transfer(response, MAX_EXPORT_BYTES)
            lineage = response.get("lineage_ids")
            if not isinstance(lineage, list) or not lineage or lineage[0] != id:
                raise OperationFailed("remote export owner verification failed")
            _verify_export(data, format, id, lineage)
        _write_exclusive(directory, name, data)
    finally:
        os.close(directory)
    return {"ok": True, "connection_id": connection["id"], "profile": profile, "id": id,
            "format": format, "lineage": "logical" if format == "md" else "single", "redacted": True,
            "path": os.path.join(destination, name), "bytes": len(data)}


_SAFE_FILE_EXTENSIONS = frozenset({".pdf", ".txt", ".md", ".json", ".jsonl", ".csv", ".tsv", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".wav", ".mp3", ".mp4", ".mov", ".docx", ".xlsx", ".pptx"})
_LINK_RE = re.compile(r"\[([^\]\r\n]{0,240})\]\(([^\r\n()]+)\)")
_URL_RE = re.compile(r"(?:https?://|file:///)[^\s<>\[\]()]+")
_PATH_RE = re.compile(r"(?<![\w:/])(?:/|[\w.-]+/)[^\s<>\[\]()`$]*\.[A-Za-z0-9]{1,8}(?![\w.])")


def _artifact_candidate(value, cwd):
    from urllib.parse import unquote, urlsplit
    if not isinstance(value, str) or not value or len(value.encode("utf-8")) > 4096 or _CONTROL.search(value):
        raise ValueError("invalid artifact target")
    parsed = urlsplit(value)
    if parsed.scheme in ("http", "https"):
        if (not parsed.hostname or parsed.username is not None or parsed.password is not None
                or any(c.isspace() for c in value) or "\\" in value):
            raise ValueError("unsafe URL")
        parsed.port  # rejects malformed ports
        return "url", value
    if parsed.scheme == "file":
        if parsed.netloc not in ("", "localhost") or parsed.query or parsed.fragment:
            raise ValueError("unsafe file URL")
        value = unquote(parsed.path)
    elif parsed.scheme or value.startswith("//"):
        raise ValueError("unsupported artifact scheme")
    if any(c in value for c in "$`~*?[]{}|;&") or any(p in (".", "..") for p in value.split("/")):
        raise ValueError("unsafe file path")
    path = value if value.startswith("/") else os.path.join(_literal_path(cwd), value)
    _literal_path(path)
    secret_name = re.compile(r"(?:^|[-_.])(?:credentials?|secrets?|passwords?|private[-_]?key|id_(?:rsa|dsa|ecdsa|ed25519)|auth|tokens?|cookies?)(?:[-_.]|$)", re.IGNORECASE)
    parts = Path(path).parts
    if any(p.lower().startswith(".env") or p.lower() in (".ssh", ".gnupg", ".aws", ".azure", ".kube", ".git") or secret_name.search(p) for p in parts):
        raise ValueError("credential/private-key paths are not artifacts")
    if Path(path).suffix.lower() not in _SAFE_FILE_EXTENSIONS:
        raise ValueError("unsupported file type")
    return "file", path


def extract_artifacts(messages, cwd):
    """Return bounded target metadata from supplied loaded text only, no I/O.

    Extraction is NOT authorization. open_artifact independently reloads
    the exact owner's messages before any network, file or opener action.
    """
    from bridge.sanitize import flatten_content, strip_control_sequences
    if cwd not in (None, ""):
        _literal_path(cwd)
    if not isinstance(messages, list) or len(messages) > 200:
        raise ValueError("loaded message list must contain at most 200 entries")
    results, seen = [], set()
    budget = 128000
    for message in messages:
        if not isinstance(message, dict) or message.get("role") not in ("user", "assistant"):
            continue
        text = flatten_content(message.get("content"))[:budget]
        budget -= len(text)
        candidates = [(m.group(2), m.group(1)) for m in _LINK_RE.finditer(text)]
        # Do not re-extract a valid-looking substring from inside a refused
        # markdown target (credentials/traversal/custom schemes stay refused).
        remaining = _LINK_RE.sub(" ", text)
        candidates += [(m.group(0), "") for m in _URL_RE.finditer(remaining)]
        remaining = _URL_RE.sub(" ", remaining)
        candidates += [(m.group(0), "") for m in _PATH_RE.finditer(remaining)]
        for value, label in candidates:
            try:
                kind, target = _artifact_candidate(value, cwd)
            except (ValueError, UnicodeError):
                continue
            if target in seen:
                continue
            seen.add(target)
            if kind == "url":
                from urllib.parse import urlsplit, urlunsplit
                parsed = urlsplit(target)
                safe_url = urlunsplit((parsed.scheme, parsed.netloc, "/…", "", ""))
                # A markdown label itself may contain a token copied from
                # the URL. Display only the token-free address for URLs.
                label = safe_url
            label = strip_control_sequences(label or Path(target).name)[:240]
            results.append({"target": target, "kind": kind, "label": label,
                            "message_id": message.get("message_id", message.get("id")), "segment_id": message.get("segment_id")})
            if len(results) >= 64:
                return results
        if budget <= 0:
            break
    return results


def _owner_artifacts(root, profile, session_id, include_archived):
    """One bounded owner projection shared by discovery and fresh authorization."""
    from bridge.history import query_reader
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    db, owner, rows = _owner(root, profile, session_id, include_archived=include_archived)
    cwd = next((row.get("cwd") for row in reversed(rows) if row.get("cwd")), None)
    history = query_reader(db, session_id, limit=40, max_chars=16000, include_archived=include_archived)
    artifacts = extract_artifacts(history["messages"], cwd)
    # Check the independently read history against the exact root/lineage,
    # then recheck visibility and cwd before returning any authorization.
    _, after, after_rows = _owner(root, profile, session_id, include_archived=include_archived)
    after_cwd = next((row.get("cwd") for row in reversed(after_rows) if row.get("cwd")), None)
    if (owner != after or cwd != after_cwd or history.get("id") != session_id
            or history.get("lineage_ids") != owner["lineage_ids"]):
        raise OperationFailed("artifact owner changed during validation")
    return {"ok": True, "id": session_id, "profile": profile, "artifacts": artifacts,
            "truncated": bool(history.get("has_more") or history.get("truncated"))}


def list_artifacts(connection, profile, id, config, include_archived: object=False):
    """Discover from verified owner history/cwd, never request or UI body data.

    Remote discovery is a single bundled worker call regardless of how many
    compression segments belong to this root. Bodies are never returned.
    """
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    _scope(connection, profile, id)
    if connection.get("kind") == "local":
        result = _owner_artifacts(_local_root(config), profile, id, include_archived)
    else:
        result = _remote_request(connection, {"op": "artifacts", "profile": profile, "id": id,
                                            "include_archived": include_archived}, config)
        if (result.get("ok") is not True or result.get("id") != id or result.get("profile") != profile
                or type(result.get("truncated")) is not bool or not isinstance(result.get("artifacts"), list)
                or len(result["artifacts"]) > 64):
            raise OperationFailed("remote artifact listing owner verification failed")
    return {"ok": True, "connection_id": connection["id"], "profile": profile, "id": id,
            "artifacts": result["artifacts"], "truncated": result["truncated"]}


def _owner_artifact(root, profile, session_id, target):
    artifacts = _owner_artifacts(root, profile, session_id, include_archived=True)["artifacts"]
    matches = [item for item in artifacts if item["target"] == target]
    if len(matches) != 1:
        raise ValueError("target is not a safe artifact in the selected owner's bounded history")
    return matches[0]


def _private_artifact_copy(target, config):
    data = _read_bounded_regular(target, MAX_ARTIFACT_BYTES)
    stage = tempfile.mkdtemp(prefix=".artifact-", dir=_stage_base(config))
    fd = _directory_fd(stage)
    try:
        name = "artifact" + Path(target).suffix.lower()
        _write_exclusive(fd, name, data)
    finally:
        os.close(fd)
    return os.path.join(stage, name), len(data)


def _open_os(target, config):
    explicit = config.get("opener_executable")
    if explicit is not None:
        argv = [_literal_path(explicit), "--", target]
    else:
        if target.startswith(("http://", "https://")):
            bundle = "com.apple.Safari"
        else:
            suffix = Path(target).suffix.lower()
            if suffix in (".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp"):
                bundle = "com.apple.Preview"
            elif suffix in (".mp3", ".mp4", ".mov", ".wav"):
                bundle = "com.apple.QuickTimePlayerX"
            elif suffix in (".txt", ".md", ".json", ".jsonl", ".csv", ".tsv", ".docx"):
                bundle = "com.apple.TextEdit"
            else:
                bundle = None
        # No default file association can route a supposedly harmless
        # document into an executable/custom handler. Office sheets/decks
        # use the system previewer rather than launching Office macros.
        argv = (["/usr/bin/open", "-b", bundle, "--", target] if bundle
                else ["/usr/bin/qlmanage", "-p", target])
    try:
        proc = subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              timeout=config.get("ssh_timeout_seconds", 30))
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise OperationFailed("OS artifact opener failed or timed out") from exc
    if proc.returncode:
        raise OperationFailed("OS artifact opener failed")


class _SafeRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        kind, _ = _artifact_candidate(newurl, None)
        if kind != "url":
            raise ValueError("download redirects must remain HTTP(S)")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _url_suffix(target):
    from urllib.parse import unquote, urlsplit
    suffix = Path(unquote(urlsplit(target).path)).suffix.lower()
    if suffix not in _SAFE_FILE_EXTENSIONS:
        raise ValueError("download URL needs an explicitly safe filename extension")
    return suffix


def _download_url(target, config):
    _url_suffix(target)
    kind, _ = _artifact_candidate(target, None)
    if kind != "url":
        raise ValueError("download URL must use HTTP(S)")
    try:
        opener = urllib.request.build_opener(_SafeRedirect())
        with opener.open(Request(target, headers={"User-Agent": "Hermes-Sessions/1"}), timeout=config.get("ssh_timeout_seconds", 30)) as response:
            final_kind, _ = _artifact_candidate(response.geturl(), None)
            if final_kind != "url":
                raise ValueError("unsafe final download URL")
            data = response.read(MAX_ARTIFACT_BYTES + 1)
        if len(data) > MAX_ARTIFACT_BYTES:
            raise OperationFailed("download exceeds the size limit")
        return data
    except (OSError, TimeoutError) as exc:
        raise OperationFailed("artifact download failed or timed out") from exc


def open_artifact(connection, profile, id, target, destination, config, action=None):
    """Explicit actions override the legacy destination-selected behavior.

    Without action, None still opens and a directory still downloads. A remote
    file can explicitly open only after staging privately into a chosen LOCAL
    directory; download never invokes an OS viewer.
    """
    if action is not None and action not in ("open", "download"):
        raise ValueError("artifact action must be open or download")
    _scope(connection, profile, id)
    if not isinstance(target, str):
        raise ValueError("artifact target must be text")
    if destination is not None:
        _literal_path(destination)
    if action == "download" and destination is None:
        raise ValueError("download requires an absolute local directory")
    if action == "open" and connection.get("kind") == "local" and destination is not None:
        raise ValueError("local open requires a blank destination")
    if connection.get("kind") != "local":
        kind, validated = _artifact_candidate(target, None)
        if validated != target:
            raise ValueError("artifact target must be the extracted canonical target")
        if action == "open" and kind == "file" and destination is None:
            raise ValueError("remote file open requires an absolute local directory")
        if action == "open" and kind == "url" and destination is not None:
            raise ValueError("URL open requires a blank destination")
        response = _remote_request(connection, {"op": "artifact", "profile": profile, "id": id, "target": target}, config)
        if response.get("id") != id or response.get("target") != target or response.get("kind") != kind:
            raise OperationFailed("remote artifact owner verification failed")
        item = {"kind": kind}
        data = _decode_transfer(response, MAX_ARTIFACT_BYTES) if kind == "file" else None
        if destination is None:
            if kind == "file":
                stage = tempfile.mkdtemp(prefix=".artifact-", dir=_stage_base(config))
                fd = _directory_fd(stage)
                try:
                    name = "artifact" + Path(target).suffix.lower()
                    _write_exclusive(fd, name, data)
                finally:
                    os.close(fd)
                path, size = os.path.join(stage, name), len(data)
            else:
                path, size = target, None
            _open_os(path, config)
            return {"ok": True, "action": "opened", "kind": kind, "path": path if kind == "file" else "(web URL)", "bytes": size,
                    "connection_id": connection["id"], "profile": profile, "id": id}
    else:
        item = _owner_artifact(_local_root(config), profile, id, target)
        data = None
    if destination is not None:
        directory = _directory_fd(destination)
        try:
            suffix = _url_suffix(target) if item["kind"] == "url" else Path(target).suffix.lower()
            name = "artifact-" + hashlib.sha256(json.dumps([connection["id"], profile, id, target]).encode()).hexdigest()[:24] + suffix
            try:
                os.stat(name, dir_fd=directory, follow_symlinks=False)
            except FileNotFoundError:
                pass
            else:
                raise FileExistsError("artifact output already exists")
            if data is None:
                data = _download_url(target, config) if item["kind"] == "url" else _read_bounded_regular(target, MAX_ARTIFACT_BYTES)
            _write_exclusive(directory, name, data)
        finally:
            os.close(directory)
        path = os.path.join(destination, name)
        if action == "open":
            _open_os(path, config)
        return {"ok": True, "action": "opened" if action == "open" else "downloaded", "kind": item["kind"], "path": path, "bytes": len(data),
                "connection_id": connection["id"], "profile": profile, "id": id}
    if item["kind"] == "url":
        path, size = target, None
    else:
        path, size = _private_artifact_copy(target, config)
    _open_os(path, config)
    return {"ok": True, "action": "opened", "kind": item["kind"], "path": path if item["kind"] == "file" else "(web URL)", "bytes": size,
            "connection_id": connection["id"], "profile": profile, "id": id}


def _decode_transfer(response, limit):
    import base64
    encoded = response.get("data")
    if not isinstance(encoded, str) or len(encoded) > ((limit + 2) // 3) * 4:
        raise OperationFailed("remote transfer exceeds the size limit")
    try:
        data = base64.b64decode(encoded, validate=True)
    except ValueError as exc:
        raise OperationFailed("invalid remote transfer") from exc
    if len(data) > limit:
        raise OperationFailed("remote transfer exceeds the size limit")
    return data


def build_operations_worker_source():
    """A fixed stdlib bundle; all per-request values travel ONLY on stdin."""
    modules = ("sanitize", "homes", "projects", "dbquery", "conversations", "history", "operations")
    sources = {name: (Path(__file__).parent / (name + ".py")).read_text(encoding="utf-8") for name in modules}
    return ("import sys, types, json\n"
            "pkg = types.ModuleType('bridge'); pkg.__path__ = []; sys.modules['bridge'] = pkg\n"
            + "sources = " + repr(sources) + "\n"
            + "for name, source in sources.items():\n"
            + " m = types.ModuleType('bridge.' + name); m.__file__ = '<bundled-' + name + '>'; sys.modules[m.__name__] = m; setattr(pkg, name, m); exec(compile(source, m.__file__, 'exec'), m.__dict__)\n"
            + "pkg.operations.operations_worker_main()\n")


def _transfer_size_limit():
    import resource
    bound = MAX_ARTIFACT_BYTES * 2
    resource.setrlimit(resource.RLIMIT_FSIZE, (bound, bound))


def _remote_request(connection, payload, config):
    from bridge import transport
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if connection.get("kind") == "remote" and not alias:
        raise transport.UnsupportedRoute("remote connection has no ssh alias")
    timeout = config.get("ssh_timeout_seconds", 30)
    executable = connection.get("remoteHermesPath")
    if executable not in (None, "hermes"):
        _literal_path(executable)
    request = {**payload, "root": "~/.hermes", "hermes_executable": executable,
               "timeout": timeout}
    if payload.get("op") == "archive":
        # Bootstrap the archive worker with the HOST's launcher result,
        # not a guessed system Python capable of importing Hermes. The
        # trusted bundle + encoded JSON stay on stdin, never shell text.
        runtime_argv = transport.build_ssh_cli_argv(connection, alias, timeout,
            [executable or "hermes", "--print-runtime-command", "--module", "runpy"])
        runtime = _runtime_script_command(_capture_json_command(runtime_argv, config), stdin_program=True)
        argv = transport.build_ssh_cli_argv(connection, alias, timeout, runtime)
        input_data = ("import sys, io\nsys.stdin = io.TextIOWrapper(io.BytesIO(" + repr(json.dumps(request).encode("utf-8")) + "))\n" + build_operations_worker_source()).encode("utf-8")
    else:
        argv = transport.build_ssh_cli_argv(connection, alias, timeout, ["python3", "-c", build_operations_worker_source()])
        input_data = json.dumps(request).encode("utf-8")
    with tempfile.TemporaryFile(dir=_stage_base(config)) as output:
        try:
            proc = subprocess.run(argv, input=input_data, stdout=output,
                                  stderr=subprocess.DEVNULL, timeout=timeout, preexec_fn=_transfer_size_limit)
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise OperationFailed("remote operation failed or timed out") from exc
        if proc.returncode or output.tell() > MAX_ARTIFACT_BYTES * 2:
            raise OperationFailed("remote operation failed or exceeded the size limit")
        output.seek(0)
        try:
            response = json.loads(output.read(MAX_ARTIFACT_BYTES * 2 + 1))
        except (ValueError, UnicodeError) as exc:
            raise OperationFailed("remote operation returned invalid metadata") from exc
    if not isinstance(response, dict) or response.get("ok") is not True:
        raise OperationFailed("remote operation rejected the request")
    return response


def operations_worker_main():
    """Private SSH worker entry; never expose raw exception/CLI/body text."""
    import base64
    import sys
    try:
        raw = sys.stdin.buffer.read(1_000_001)
        if len(raw) > 1_000_000:
            raise ValueError("request too large")
        req = json.loads(raw)
        _scope({"id": "worker"}, req["profile"], req["id"])
        if req["op"] not in ("export", "archive", "artifact", "artifacts"):
            raise ValueError("unsupported operation")
        root = os.path.expanduser(req["root"])
        if req["op"] == "export":
            _validate_export_namespace(root, req["profile"])
        with tempfile.TemporaryDirectory(prefix=".hermes-sessions-op-", dir=os.path.realpath(tempfile.gettempdir())) as stage:
            cfg = {"cache_dir": stage, "ssh_timeout_seconds": req["timeout"]}
            if req.get("hermes_executable") is not None:
                cfg["hermes_executable"] = req["hermes_executable"]
            if req["op"] == "archive":
                if type(req.get("archived")) is not bool:
                    raise ValueError("archive requires a boolean")
                result = _archive_local(root, req["profile"], req["id"], req["archived"], cfg)
            elif req["op"] == "artifacts":
                result = _owner_artifacts(root, req["profile"], req["id"], req.get("include_archived", False))
            elif req["op"] == "artifact":
                item = _owner_artifact(root, req["profile"], req["id"], req["target"])
                result = {"ok": True, "id": req["id"], "target": req["target"], "kind": item["kind"]}
                if item["kind"] == "file":
                    data = _read_bounded_regular(req["target"], MAX_ARTIFACT_BYTES)
                    result["data"] = base64.b64encode(data).decode("ascii")
            else:
                if req.get("format") not in ("md", "jsonl"):
                    raise ValueError("unsupported format")
                _, before, _ = _owner(root, req["profile"], req["id"])
                data = _export_bytes(root, req["profile"], req["id"], req["format"], cfg)
                result = {"ok": True, "data": base64.b64encode(data).decode("ascii"), "lineage_ids": before["lineage_ids"]}
        sys.stdout.write(json.dumps(result))
    except Exception:
        sys.stdout.write(json.dumps({"ok": False, "error": "operation failed"}))


_CORE_ARCHIVE_SCOPE_GUARD = '''
# Verbatim copy of Core's ``hermes_state_sessions._LINEAGE_CTE_SQL`` as rendered
# by Core f0d94882e89 (selector last changed in e9eccdc471c: branch/delegate/
# reset forks and tool children are not compression continuations). The fence
# runs THIS text on the same SQLite connection instead of re-deriving the rule
# in Python, so JSON validity/type quirks cannot make the prediction narrower
# than Core's write. require_archive_transaction_contract pins both texts.
ARCHIVE_LINEAGE_CTE_SHA256 = "e82e82a0656741bfd0f29180ae30819bc5dad2ef89c4ef5c0077d3d40cc2a3ed"
ARCHIVE_LINEAGE_CTE_SQL = "\\n            WITH RECURSIVE\\n              ancestors(id) AS (\\n                SELECT ?\\n                UNION\\n                SELECT parent.id\\n                FROM ancestors a\\n                JOIN sessions child ON child.id = a.id\\n                JOIN sessions parent ON parent.id = child.parent_session_id\\n                WHERE parent.end_reason = 'compression'\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._branched_from'), '') != parent.id\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._delegate_from'), '') != parent.id\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._reset_from'), '') != parent.id\\n  AND COALESCE(child.source, '') != 'tool'\\n\\n              ),\\n              descendants(id) AS (\\n                SELECT ?\\n                UNION\\n                SELECT child.id\\n                FROM descendants d\\n                JOIN sessions parent ON parent.id = d.id\\n                JOIN sessions child ON child.parent_session_id = parent.id\\n                WHERE parent.end_reason = 'compression'\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._branched_from'), '') != parent.id\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._delegate_from'), '') != parent.id\\n  AND COALESCE(json_extract((CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END), '$._reset_from'), '') != parent.id\\n  AND COALESCE(child.source, '') != 'tool'\\n\\n              ),\\n              lineage(id) AS (\\n                SELECT id FROM ancestors\\n                UNION\\n                SELECT id FROM descendants\\n              )"


def predicted_archive_scope(conn, target):
    """Rows Core's pinned lineage UPDATE would touch for *target*."""
    sql = ARCHIVE_LINEAGE_CTE_SQL + "\\n            SELECT id FROM lineage"
    return {row[0] for row in conn.execute(sql, (target, target)).fetchall()}


def assert_archive_connection_scope(conn, target, expected):
    """Read-only exact-owner fence on the SAME connection as Core's write.

    Verify both Core's pinned selector closure and the manager's logical
    edges before its callback runs; any disagreement refuses the write.
    """
    import json
    if (not isinstance(expected, list) or not expected or len(expected) > 1000
            or expected[0] != target or len(set(expected)) != len(expected)):
        raise ValueError("owner unavailable")
    records = conn.execute("SELECT id, parent_session_id, end_reason, hidden, source, model_config FROM sessions").fetchall()
    rows = {row[0]: row[1:] for row in records}
    if any(sid not in rows or rows[sid][2] for sid in expected):
        raise ValueError("owner unavailable")
    for parent, child in zip(expected, expected[1:]):
        row = rows[child]
        try:
            cfg = json.loads(row[4] or "{}")
        except (ValueError, TypeError):
            cfg = {}
        cfg = cfg if isinstance(cfg, dict) else {}
        if (row[0] != parent or rows[parent][1] != "compression" or row[3] == "tool"
                or (row[3] == "subagent" and rows[parent][3] != "subagent")
                or any(cfg.get(key) == parent for key in ("_branched_from", "_delegate_from", "_reset_from"))):
            raise ValueError("logical ownership changed")
    if predicted_archive_scope(conn, target) != set(expected):
        raise ValueError("core archive crosses logical ownership")


def assert_archive_api_scope(db_path, target, expected):
    """Read-only preflight; atomic authorization ALSO runs inside Core's hook."""
    import sqlite3, time
    from pathlib import Path
    conn = sqlite3.connect(Path(db_path).resolve().as_uri() + "?mode=ro", uri=True, timeout=2)
    try:
        conn.execute("PRAGMA query_only = ON")
        deadline = time.monotonic() + 5
        conn.set_progress_handler(lambda: int(time.monotonic() >= deadline), 1000)
        assert_archive_connection_scope(conn, target, expected)
    finally:
        conn.close()


def require_archive_transaction_contract(core):
    """Fail closed on unknown Core implementations BEFORE constructing a writer.

    This is a narrow private-hook compatibility contract, NOT universal Core
    support: public archive calls this exact unmodified runner, whose callback
    executes between BEGIN IMMEDIATE and commit. The selector/helper are pinned
    too, so the read-only fence cannot silently disagree with a new write shape.
    Normal constructor, storage/lease guards, retries, writes and notifications
    remain Core-owned. Source unavailable or changed => unsupported, no API write.
    """
    import hashlib, inspect, textwrap
    fingerprints = {
        "_execute_write": "19ab6952694d875425e51a4e164fd590b21e0d6bdadaa4ac0cb34b3e1250d19a",
        "set_session_archived": "4d1a69d628736d11415d45e465be37baa9e194f9d4114125921d8dc2a1a12f61",
        "_set_lineage_column_in_transaction": "60d3be633d2b6d037979aecff0d790ac7df9e365b7928519854350bb08bdad51",
    }
    for name, expected in fingerprints.items():
        method = getattr(core, name, None)
        if not inspect.isfunction(method):
            raise ValueError("unsupported Core archive transaction contract")
        source = textwrap.dedent(inspect.getsource(method)).encode("utf-8")
        if hashlib.sha256(source).hexdigest() != expected:
            raise ValueError("unsupported Core archive transaction contract")
    selector = core._set_lineage_column_in_transaction.__globals__.get("_LINEAGE_CTE_SQL")
    if (not isinstance(selector, str)
            or hashlib.sha256(selector.encode("utf-8")).hexdigest() != ARCHIVE_LINEAGE_CTE_SHA256
            or hashlib.sha256(ARCHIVE_LINEAGE_CTE_SQL.encode("utf-8")).hexdigest() != ARCHIVE_LINEAGE_CTE_SHA256):
        raise ValueError("unsupported Core archive selector contract")
'''


def _assert_archive_api_scope(db_path, target, expected):
    namespace = {}
    exec(_CORE_ARCHIVE_SCOPE_GUARD, namespace)
    try:
        namespace["assert_archive_api_scope"](db_path, target, expected)
    except Exception as exc:
        raise UnsupportedOperation("installed core archive scope crosses the selected logical owner or schema is unsupported") from exc


_ARCHIVE_CORE_SCRIPT = _CORE_ARCHIVE_SCOPE_GUARD + '''"""Narrow public API call under the owning host's managed Hermes runtime.
Normal SessionDB initialization/storage guards run; no private constructor,
SQL writes, explicit schema/index upkeep, owner claim or gateway is used.
"""
import contextlib, json, os, sys
from pathlib import Path
request = json.load(sys.stdin)
result = {"ok": False}
db = None
try:
    home = Path(request["profile_home"])
    if type(request["archived"]) is not bool or not (home / "state.db").is_file():
        raise ValueError("invalid owner")
    os.environ["HERMES_HOME"] = str(home)
    with open(os.devnull, "w") as quiet, contextlib.redirect_stdout(quiet), contextlib.redirect_stderr(quiet):
        from hermes_state import SessionDB
        require_archive_transaction_contract(SessionDB)
        expected = request["lineage_ids"]
        assert_archive_api_scope(home / "state.db", request["id"], expected)
        class GuardedSessionDB(SessionDB):
            # Constructor/close/accounting writes pass through unchanged. Only
            # the one public archive callback receives this added read fence.
            _archive_guard = None
            def _execute_write(self, fn, *args, **kwargs):
                guard = self._archive_guard
                if guard is None:
                    return super()._execute_write(fn, *args, **kwargs)
                def guarded(conn):
                    if not conn.in_transaction:
                        raise ValueError("Core archive callback is not atomic")
                    assert_archive_connection_scope(conn, guard[0], guard[1])
                    return fn(conn)
                try:
                    return super()._execute_write(guarded, *args, **kwargs)
                finally:
                    # Public API emits its original notification AFTER the
                    # runner commits. Do not wrap notification/accounting work.
                    self._archive_guard = None
        db = GuardedSessionDB(db_path=home / "state.db")
        if not callable(getattr(db, "get_compression_lineage", None)) or db.get_compression_lineage(request["id"]) != expected:
            raise ValueError("core lineage differs from read-only preflight")
        rows = [db.get_session(sid) for sid in expected]
        if not rows or any(not row or row.get("id") != sid or row.get("hidden") for sid, row in zip(expected, rows)):
            raise ValueError("owner unavailable")
        db._archive_guard = (request["id"], expected)
        if not db.set_session_archived(request["id"], request["archived"], notify=True):
            raise ValueError("archive target unavailable")
        row = db.get_session(request["id"])
        result = {"ok": bool(row and row.get("id") == request["id"] and bool(row.get("archived")) == request["archived"])}
except Exception:
    result = {"ok": False}
finally:
    if db is not None:
        try:
            db.close()
        except Exception:
            result = {"ok": False}
print(json.dumps(result))
'''


def _capture_json_command(argv, config, *, payload=None, env=None):
    with tempfile.TemporaryFile(dir=_stage_base(config)) as output:
        try:
            proc = subprocess.run(argv, input=None if payload is None else json.dumps(payload).encode("utf-8"),
                                  stdout=output, stderr=subprocess.DEVNULL, timeout=config.get("ssh_timeout_seconds", 30), env=env)
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise OperationFailed("managed runtime command failed or timed out") from exc
        if proc.returncode or output.tell() > 64000:
            raise OperationFailed("managed runtime command failed")
        output.seek(0)
        try:
            return json.loads(output.read(64001))
        except (ValueError, UnicodeError) as exc:
            raise UnsupportedOperation("managed runtime protocol unavailable") from exc


def _validate_runtime_command(runtime):
    if (not isinstance(runtime, list) or not runtime or len(runtime) > 32
            or not all(isinstance(v, str) and v and len(v) <= 32000 and not _CONTROL.search(v) for v in runtime)):
        raise UnsupportedOperation("managed runtime command protocol unavailable")
    _literal_path(runtime[0])


def _runtime_script_command(runtime, *, stdin_program=False):
    """Adapt only the published runpy MODULE entry to a script entry.

    New launchers return store Python plus an installation-bound bootstrap;
    preserve that prefix byte-for-byte (home, root, dependency selection and
    leases). Older launchers return an actual environment's -I -m runpy.
    Unknown command/AST shapes are unsupported before any writer is started.
    Script bodies and request data still travel via private files or stdin.
    """
    import ast
    _validate_runtime_command(runtime)
    # run_path('/dev/stdin') is not pipe-safe: runpy probes for bytecode then
    # reopens the path, losing buffered input. Compile the bounded trusted
    # bundle directly instead, just as the launcher's code= entry uses exec.
    entry = ("exec(compile(sys.stdin.buffer.read(2000001), '<stdin>', 'exec'))" if stdin_program
             else "runpy.run_path(sys.argv.pop(1), run_name='__main__')")
    if len(runtime) == 4 and runtime[1:] == ["-I", "-m", "runpy"]:
        return [runtime[0], "-I", "-c", "import sys, runpy; " + entry]
    if len(runtime) != 4 or runtime[1:3] != ["-I", "-c"]:
        raise UnsupportedOperation("unsupported managed runtime script entry")
    source = runtime[3]
    try:
        tree = ast.parse(source)
        tail = tree.body[-1]
        expected = ast.parse("runpy.run_module('runpy', run_name='__main__', alter_sys=True)").body[0]
        if (ast.dump(tail) != ast.dump(expected)
                or not any(isinstance(node, ast.Import) and any(alias.name == "hermes_bootstrap" and alias.asname is None for alias in node.names)
                           for node in tree.body[:-1])):
            raise ValueError("unknown bootstrap entry")
        # AST columns are UTF-8 byte offsets, not Python string offsets.
        lines = source.encode("utf-8").splitlines(keepends=True)
        start = sum(map(len, lines[:tail.lineno - 1])) + tail.col_offset
        end = sum(map(len, lines[:tail.end_lineno - 1])) + tail.end_col_offset
        adapted = (source.encode("utf-8")[:start] + entry.encode("utf-8")
                   + source.encode("utf-8")[end:]).decode("utf-8")
    except (SyntaxError, ValueError, IndexError, TypeError, AttributeError) as exc:
        raise UnsupportedOperation("unsupported managed runtime bootstrap entry") from exc
    return [*runtime[:3], adapted]


def _archive_local(root, profile, session_id, archived, config):
    db_path, before, rows = _owner(root, profile, session_id, include_archived=True)
    _assert_archive_api_scope(db_path, session_id, before["lineage_ids"])
    env = dict(os.environ)
    env["HERMES_HOME"] = os.path.dirname(db_path)
    runtime = _capture_json_command([_executable(config), "--print-runtime-command", "--module", "runpy"], config, env=env)
    runtime = _runtime_script_command(runtime)
    # Read-only preflight precedes the NORMAL public writer constructor.
    # That constructor may perform core schema/storage initialization; we
    # neither request maintenance nor bypass its filesystem/WAL guards.
    with tempfile.TemporaryDirectory(prefix=".archive-", dir=_stage_base(config)) as stage:
        script = os.path.join(stage, "archive.py")
        fd = os.open(script, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(_ARCHIVE_CORE_SCRIPT)
        response = _capture_json_command(runtime + [script], config,
            payload={"profile_home": os.path.dirname(db_path), "id": session_id, "archived": archived, "lineage_ids": before["lineage_ids"]}, env=env)
    if not isinstance(response, dict) or response.get("ok") is not True:
        raise OperationFailed("public core archive API unavailable or rejected the operation")
    _, after, rows = _owner(root, profile, session_id, include_archived=True)
    _assert_archive_api_scope(db_path, session_id, before["lineage_ids"])
    if before != after or any(type(row.get("archived")) not in (bool, int) or bool(row["archived"]) != archived for row in rows):
        raise OperationFailed("archive exact-lineage readback mismatch")
    return {"ok": True, "archived": archived, "id": session_id,
            "mechanism": "core.set_session_archived", "lineage_ids": before["lineage_ids"]}


def archive_session(connection, profile, id, archived, config):
    _scope(connection, profile, id)
    if type(archived) is not bool:
        raise ValueError("archive requires an explicit boolean")
    if connection.get("kind") == "local":
        result = _archive_local(_local_root(config), profile, id, archived, config)
    else:
        result = _remote_request(connection, {"op": "archive", "profile": profile, "id": id, "archived": archived}, config)
        if result.get("id") != id or result.get("archived") is not archived or result.get("mechanism") != "core.set_session_archived":
            raise OperationFailed("remote archive readback mismatch")
    return {**result, "connection_id": connection["id"], "profile": profile}


def open_new_session(connection, profile, cwd, config):
    from bridge.launch import open_new_session as launch_draft
    return launch_draft(connection, profile, cwd, config)

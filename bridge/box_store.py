"""Private per-user state for the input box that must survive a restart:
unsent drafts plus input history (user-approved 2026-11-12, round 9, B10)
and last-read markers (B9), plus Reader bookmarks (round 10, item 8).

Two small JSON files inside the private ``cache_dir`` (0700, own user, no
symlink), each 0600, written atomically under a lock. Drafts are text only,
keyed by the exact owner or, for a thread not started yet, the exact draft
scope (connection, profile, cwd); images are not representable. Markers are
message coordinates only; bookmarks are coordinates plus an optional short
user label, never a body. Nothing here is ever sent: loading a draft only
puts text back into the box. Anything unsafe is refused, never repaired.
"""

import fcntl
import json
import os
import stat
import time

from bridge.sanitize import validate_identifier

DRAFTS_FILE = "box-drafts-v1.json"
MARKERS_FILE = "read-markers-v1.json"
BOOKMARKS_FILE = "bookmarks-v1.json"
MAX_BOOKMARKS_PER_OWNER = 50
MAX_BOOKMARKS_TOTAL = 2000
MAX_BOOKMARK_LABEL = 40
MAX_DRAFTS = 16
MAX_DRAFT_CHARS = 32000
MAX_DRAFT_BYTES_TOTAL = 512 * 1024
MAX_HISTORY = 200
MAX_HISTORY_BYTES_TOTAL = 256 * 1024
MAX_MARKERS = 500
MAX_MARKER_QUERY = 2000
MAX_CWD_BYTES = 4096
_MAX_FILE_BYTES = 2 * 1024 * 1024


def _dir(config):
    path = config.get("cache_dir")
    if not isinstance(path, str) or not os.path.isabs(os.path.expanduser(path)):
        raise ValueError("cache_dir must be an absolute path")
    return os.path.expanduser(path)


def drafts_path(config):
    return os.path.join(_dir(config), DRAFTS_FILE)


def markers_path(config):
    return os.path.join(_dir(config), MARKERS_FILE)


def bookmarks_path(config):
    return os.path.join(_dir(config), BOOKMARKS_FILE)


def _private(st, want_dir):
    kind = stat.S_ISDIR(st.st_mode) if want_dir else stat.S_ISREG(st.st_mode)
    return kind and st.st_uid == os.geteuid() and stat.S_IMODE(st.st_mode) & 0o077 == 0


def _check_dir(path, create):
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        if not create:
            return False
        os.makedirs(os.path.dirname(path), exist_ok=True)
        os.mkdir(path, 0o700)
        os.chmod(path, 0o700)
        st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode) or not _private(st, want_dir=True):
        raise ValueError("state directory is not private (needs 0700, own user, no symlink)")
    return True


def _check_file(path):
    """True when *path* exists and is private, False when absent."""
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(st.st_mode) or not _private(st, want_dir=False):
        raise ValueError("state file is not private (needs 0600, own user, no symlink)")
    return True


def _read(path):
    if not _check_dir(os.path.dirname(path), create=False) or not _check_file(path):
        return None
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as f:
        data = f.read(_MAX_FILE_BYTES + 1)
    if len(data) > _MAX_FILE_BYTES:
        raise ValueError("state file is too large")
    try:
        value = json.loads(data)
    except ValueError as exc:
        raise ValueError("state file is unreadable") from exc
    if not isinstance(value, dict) or value.get("v") != 1:
        raise ValueError("state file has an unsupported format")
    return value


def _write(path, value):
    directory = os.path.dirname(path)
    _check_dir(directory, create=True)
    _check_file(path)
    data = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    tmp = f"{path}.{os.getpid()}.{time.monotonic_ns()}.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), 0o600)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        _check_file(path)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


class _locked:
    """Serialise read-modify-write between concurrent bridge processes."""

    def __init__(self, path):
        self.path = path + ".lock"

    def __enter__(self):
        _check_dir(os.path.dirname(self.path), create=True)
        self.fd = os.open(self.path, os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0), 0o600)
        if not _private(os.fstat(self.fd), want_dir=False):
            os.close(self.fd)
            raise ValueError("state lock file is not private")
        fcntl.flock(self.fd, fcntl.LOCK_EX)
        return self

    def __exit__(self, *exc):
        fcntl.flock(self.fd, fcntl.LOCK_UN)
        os.close(self.fd)
        return False


def _owner(value, label="owner"):
    if not isinstance(value, dict) or set(value) != {"connection_id", "profile", "id"}:
        raise ValueError(f"{label} must be exactly connection_id/profile/id")
    return {key: validate_identifier(value[key], key) for key in ("connection_id", "profile", "id")}


def _message_id(value):
    if type(value) is not int or not 1 <= value < 2**63:
        raise ValueError("message_id must be a positive signed 64-bit integer")
    return value


# ---------------------------------------------------------------- read markers

def _markers(config):
    stored = _read(markers_path(config)) or {"markers": []}
    markers = stored.get("markers")
    return markers if isinstance(markers, list) else []


def set_marker(config, owner, segment_id, message_id, now=None):
    owner = _owner(owner)
    entry = {**owner, "segment_id": validate_identifier(segment_id, "segment_id"),
             "message_id": _message_id(message_id), "updated_at": time.time() if now is None else float(now)}
    path = markers_path(config)
    with _locked(path):
        kept = [m for m in _markers(config) if isinstance(m, dict)
                and (m.get("connection_id"), m.get("profile"), m.get("id"))
                != (owner["connection_id"], owner["profile"], owner["id"])]
        kept.append(entry)
        kept.sort(key=lambda m: m.get("updated_at") or 0)
        _write(path, {"v": 1, "markers": kept[-MAX_MARKERS:]})
    return entry


def get_markers(config, owners):
    if not isinstance(owners, list) or len(owners) > MAX_MARKER_QUERY:
        raise ValueError(f"owners must be a list of at most {MAX_MARKER_QUERY}")
    wanted = {tuple(_owner(o).values()) for o in owners}
    return [m for m in _markers(config) if isinstance(m, dict)
            and (m.get("connection_id"), m.get("profile"), m.get("id")) in wanted]


# ---------------------------------------------------------------- bookmarks

# Line breaks, C0/C1 controls, bidi overrides/isolates and zero-width marks
# that could reorder or hide what the user sees in a one-line label.
_LABEL_FORBIDDEN = frozenset(
    [*range(0x00, 0x20), *range(0x7F, 0xA0), 0x200B, 0x200C, 0x200D, 0x200E, 0x200F, 0x2028, 0x2029,
     *range(0x202A, 0x202F), *range(0x2066, 0x206A), 0xFEFF])


def _label(value):
    if not isinstance(value, str) or len(value) > MAX_BOOKMARK_LABEL:
        raise ValueError(f"bookmark label must be text of at most {MAX_BOOKMARK_LABEL} characters")
    if any(ord(c) in _LABEL_FORBIDDEN or 0xD800 <= ord(c) <= 0xDFFF for c in value):
        raise ValueError("bookmark label must be one line without control characters")
    return value


def _coordinate(value, label_allowed):
    want = {"segment_id", "message_id", "label"} if label_allowed else {"segment_id", "message_id"}
    if not isinstance(value, dict) or set(value) != want:
        raise ValueError(f"a bookmark is exactly {'/'.join(sorted(want))}")
    out = {"segment_id": validate_identifier(value["segment_id"], "segment_id"),
           "message_id": _message_id(value["message_id"])}
    if label_allowed:
        out["label"] = _label(value["label"])
    return out


def _bookmark_groups(config):
    stored = _read(bookmarks_path(config)) or {"owners": []}
    groups = stored.get("owners")
    return [g for g in groups if isinstance(g, dict)] if isinstance(groups, list) else []


def _same_owner(group, owner):
    return (group.get("connection_id"), group.get("profile"), group.get("id")) == (
        owner["connection_id"], owner["profile"], owner["id"])


def _clean_marks(marks):
    out = []
    for b in marks if isinstance(marks, list) else []:
        try:
            out.append(_coordinate(b, label_allowed=True))
        except (ValueError, TypeError):
            continue
    return out


def get_bookmarks(config, owner):
    owner = _owner(owner)
    for group in _bookmark_groups(config):
        if _same_owner(group, owner):
            return _clean_marks(group.get("bookmarks"))[:MAX_BOOKMARKS_PER_OWNER]
    return []


def edit_bookmarks(config, owner, add=None, remove=None, now=None):
    """Adds (or relabels) one bookmark or removes one; returns the owner's list.

    Past either bound (per owner or in total) a new coordinate is refused;
    nothing already stored is ever dropped to make room.
    """
    owner = _owner(owner)
    if (add is None) == (remove is None):
        raise ValueError("bookmarks_set needs exactly one of add or remove")
    change = _coordinate(add, label_allowed=True) if add is not None else _coordinate(remove, False)
    key = (change["segment_id"], change["message_id"])
    path = bookmarks_path(config)
    with _locked(path):
        groups = []
        for group in _bookmark_groups(config):
            try:
                ident = _owner({k: group.get(k) for k in ("connection_id", "profile", "id")})
            except (ValueError, TypeError):
                continue
            stamp = group.get("updated_at")
            groups.append({**ident, "bookmarks": _clean_marks(group.get("bookmarks"))[:MAX_BOOKMARKS_PER_OWNER],
                           "updated_at": float(stamp) if isinstance(stamp, (int, float))
                           and not isinstance(stamp, bool) else 0.0})
        current = next((g for g in groups if _same_owner(g, owner)), None)
        marks = current["bookmarks"] if current else []
        exists = any((b["segment_id"], b["message_id"]) == key for b in marks)
        if remove is not None and not exists:
            return marks
        if add is not None and not exists:
            if len(marks) >= MAX_BOOKMARKS_PER_OWNER:
                raise ValueError(f"at most {MAX_BOOKMARKS_PER_OWNER} bookmarks per conversation")
            if sum(len(g["bookmarks"]) for g in groups) >= MAX_BOOKMARKS_TOTAL:
                raise ValueError(f"at most {MAX_BOOKMARKS_TOTAL} bookmarks in total")
        marks = [b for b in marks if (b["segment_id"], b["message_id"]) != key]
        if add is not None:
            marks.append(change)
        marks.sort(key=lambda b: (b["message_id"], b["segment_id"]))
        kept = [g for g in groups if not _same_owner(g, owner) and g["bookmarks"]]
        if marks:
            kept.append({**owner, "bookmarks": marks, "updated_at": time.time() if now is None else float(now)})
        _write(path, {"v": 1, "owners": kept})
    return marks


# ---------------------------------------------------------------- drafts

def persist_enabled(config):
    return config.get("persist_drafts", True) is True


def _key(value):
    if not isinstance(value, dict):
        raise ValueError("draft key must be an object")
    kind = value.get("kind")
    if kind == "owner":
        rest = {k: v for k, v in value.items() if k != "kind"}
        return {"kind": "owner", **_owner(rest, "draft owner")}
    if kind == "scope":
        if set(value) != {"kind", "connection_id", "profile", "cwd"}:
            raise ValueError("draft scope must be exactly connection_id/profile/cwd")
        cwd = value["cwd"]
        if (not isinstance(cwd, str) or not os.path.isabs(cwd) or len(cwd.encode("utf-8", "surrogatepass"))
                > MAX_CWD_BYTES or any(ord(c) < 32 or ord(c) == 127 for c in cwd)):
            raise ValueError("draft scope cwd must be an absolute literal path")
        return {"kind": "scope", "connection_id": validate_identifier(value["connection_id"], "connection_id"),
                "profile": validate_identifier(value["profile"], "profile"), "cwd": cwd}
    raise ValueError("draft key kind must be owner or scope")


def _text(value, label):
    if not isinstance(value, str) or len(value) > MAX_DRAFT_CHARS:
        raise ValueError(f"{label} must be text of at most {MAX_DRAFT_CHARS} characters")
    try:
        value.encode("utf-8")
    except UnicodeEncodeError as exc:
        raise ValueError(f"{label} must be valid UTF-8") from exc
    return value


def _draft(value):
    if not isinstance(value, dict) or set(value) != {"key", "text", "updated_at"}:
        raise ValueError("a draft is exactly key/text/updated_at")
    stamp = value["updated_at"]
    if isinstance(stamp, bool) or not isinstance(stamp, (int, float)) or stamp < 0:
        raise ValueError("draft updated_at must be a non-negative number")
    return {"key": _key(value["key"]), "text": _text(value["text"], "draft text"), "updated_at": float(stamp)}


def _bounded(items, size, max_count, max_bytes):
    """The newest items (end of *items*) that fit both bounds, in order."""
    kept, used = [], 0
    for item in reversed(items[-max_count:]):
        used += size(item)
        if used > max_bytes:
            break
        kept.append(item)
    return list(reversed(kept))


def _clean(drafts, history):
    if not isinstance(drafts, list) or not isinstance(history, list):
        raise ValueError("drafts and history must be lists")
    unique = []
    for draft in sorted((_draft(d) for d in drafts), key=lambda d: d["updated_at"]):
        if not draft["text"]:
            continue
        ident = json.dumps(draft["key"], sort_keys=True)
        unique = [d for d in unique if json.dumps(d["key"], sort_keys=True) != ident]
        unique.append(draft)
    history = [_text(h, "history entry") for h in history if h != ""]
    return (_bounded(unique, lambda d: len(d["text"].encode("utf-8")), MAX_DRAFTS, MAX_DRAFT_BYTES_TOTAL),
            _bounded(history, lambda h: len(h.encode("utf-8")), MAX_HISTORY, MAX_HISTORY_BYTES_TOTAL))


def save_drafts(config, drafts, history):
    drafts, history = _clean(drafts, history)
    path = drafts_path(config)
    with _locked(path):
        _write(path, {"v": 1, "drafts": drafts, "history": history})
    return {"drafts": len(drafts), "history": len(history)}


def load_drafts(config):
    stored = _read(drafts_path(config))
    if stored is None:
        return {"drafts": [], "history": []}
    drafts, history = _clean(stored.get("drafts") or [], stored.get("history") or [])
    return {"drafts": drafts, "history": history}


def clear_drafts(config, dry_run):
    """List (dry run) or remove only the drafts file (and its lock)."""
    path = drafts_path(config)
    found, refused = [], []
    for candidate in (path,):
        try:
            st = os.lstat(candidate)
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid():
            refused.append(candidate)
        else:
            found.append(candidate)
    removed = []
    if not dry_run:
        for candidate in found:
            os.unlink(candidate)
            removed.append(candidate)
    return {"ok": True, "paths": found, "refused": refused, "removed": removed}


# ---------------------------------------------------------------- bridge ops

_FIELDS = {
    "drafts_load": frozenset({"op", "config_path"}),
    "drafts_save": frozenset({"op", "drafts", "history", "config_path"}),
    "drafts_clear": frozenset({"op", "dry_run", "config_path"}),
    "read_markers_get": frozenset({"op", "owners", "config_path"}),
    "read_marker_set": frozenset({"op", "connection_id", "profile", "id", "segment_id", "message_id",
                                  "config_path"}),
    "bookmarks_get": frozenset({"op", "connection_id", "profile", "id", "config_path"}),
    "bookmarks_set": frozenset({"op", "connection_id", "profile", "id", "add", "remove", "config_path"}),
}
OPS = frozenset(_FIELDS)


def handle(req, config):
    op = req.get("op")
    if set(req) - _FIELDS[op]:
        raise ValueError(f"{op} accepts only {sorted(_FIELDS[op])}")
    if op == "drafts_load":
        if not persist_enabled(config):
            return {"ok": True, "enabled": False, "drafts": [], "history": []}
        return {"ok": True, "enabled": True, **load_drafts(config)}
    if op == "drafts_save":
        if not persist_enabled(config):
            _clean(req.get("drafts"), req.get("history"))
            return {"ok": True, "enabled": False, "saved": None}
        return {"ok": True, "enabled": True, "saved": save_drafts(config, req.get("drafts"), req.get("history"))}
    if op == "drafts_clear":
        if type(req.get("dry_run")) is not bool:
            raise ValueError("drafts_clear requires an explicit boolean dry_run")
        return clear_drafts(config, req["dry_run"])
    if op == "read_markers_get":
        return {"ok": True, "markers": get_markers(config, req.get("owners"))}
    owner = {key: req.get(key) for key in ("connection_id", "profile", "id")}
    if op == "bookmarks_get":
        owner = _owner(owner)
        return {"ok": True, "owner": owner, "bookmarks": get_bookmarks(config, owner)}
    if op == "bookmarks_set":
        owner = _owner(owner)
        marks = edit_bookmarks(config, owner, add=req.get("add"), remove=req.get("remove"))
        return {"ok": True, "owner": owner, "bookmarks": marks}
    return {"ok": True, "marker": set_marker(config, owner, req.get("segment_id"), req.get("message_id"))}

"""Private, atomic, metadata-only cache for inventory results.

Never caches transcript previews (see SPEC: preview is always a fresh read).
Each entry is a JSON file named by a hash of its key, written atomically
(tmp file + os.replace) with mode 0600 inside a 0700 directory.
"""

import hashlib
import json
import os


def cache_key(config_signature, connection_id, view, limit, offset, query="", restore_owner=None, include_archived=False):
    """Stable, versioned key including the exact optional restored owner.

    Version 4 also invalidates pricing-unknown estimates previously shown as
    measured zero. Version 5 adds the shared project_key/project_label and
    per-source warnings, so older snapshots without them are not served.
    Version 6 adds project_sub_key/project_sub_label for the same reason.
    Version 7 adds the internal Mattermost reference the mm-sync step needs.
    Logical ownership and explicit archive visibility remain isolated;
    independent launch/lease mapping keys are untouched.
    """
    raw = json.dumps(
        [7, config_signature, connection_id, view, limit, offset, query, restore_owner, include_archived],
        sort_keys=True, separators=(",", ":"),
    )
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()


def _entry_path(cache_dir, key):
    return os.path.join(cache_dir, f"{key}.json")


def _ensure_private_dir(cache_dir):
    os.makedirs(cache_dir, mode=0o700, exist_ok=True)
    os.chmod(cache_dir, 0o700)


def write_cache(cache_dir, key, data):
    """Atomically write *data* (JSON-serializable) for *key*."""
    _ensure_private_dir(cache_dir)
    path = _entry_path(cache_dir, key)
    tmp_path = f"{path}.{os.getpid()}.tmp"
    fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, path)
    except Exception:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise


def read_cache(cache_dir, key):
    """Return the cached value for *key*, or None on miss/corruption."""
    path = _entry_path(cache_dir, key)
    try:
        with open(path, "r", encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return None

"""Profile home discovery: a Hermes home root plus its root/profiles/<name>
children. Stdlib only — shared with the remote probe bootstrap.

Never creates a missing root or profile directory; discovery is read-only
``os.path`` inspection of what is already on disk.
"""

import os

_STATE_DB_MARKER = "state.db"
_PROFILES_DIRNAME = "profiles"
_DEFAULT_PROFILE = "default"


def is_hermes_home(path):
    """True when *path* looks like a real Hermes home (has state.db)."""
    return os.path.isfile(os.path.join(path, _STATE_DB_MARKER))


def discover_profile_homes(root):
    """Map profile name -> home path for *root* and its named profiles.

    ``{}`` when *root* itself is not a real Hermes home (including when it
    does not exist). Named profiles are only included when
    ``root/profiles/<name>/state.db`` exists; dot-prefixed names (e.g. the
    ``.deleted`` tombstone dir) are never profiles. ``default`` is reserved
    for the common root and cannot be shadowed by a named child.
    """
    if not is_hermes_home(root):
        return {}
    homes = {_DEFAULT_PROFILE: root}
    profiles_dir = os.path.join(root, _PROFILES_DIRNAME)
    try:
        entries = os.listdir(profiles_dir)
    except OSError:
        return homes
    for name in sorted(entries):
        if name == _DEFAULT_PROFILE or name.startswith("."):
            continue
        candidate = os.path.join(profiles_dir, name)
        if is_hermes_home(candidate):
            homes[name] = candidate
    return homes

"""Non-secret configuration loading: ~/.config/hermes-sessions/config.json and
the Hermes Desktop connections registry (routing metadata only)."""

import json
import os
import re

DEFAULT_CONFIG_PATH = os.path.expanduser("~/.config/hermes-sessions/config.json")
DEFAULT_REGISTRY_PATH = os.path.expanduser(
    "~/Library/Application Support/Hermes/connections.json"
)

_DEFAULTS = {
    "ssh_aliases": {},
    "workspace_label": "Hermes Sessions",
    "ssh_timeout_seconds": 12,
    # A turn with no progress (no agent message) for turn_timeout_seconds is
    # stopped; time spent waiting on the user's answer does not count. No
    # turn runs longer than turn_absolute_timeout_seconds in total.
    "turn_timeout_seconds": 1800,
    "turn_absolute_timeout_seconds": 7200,
    # The input box's long-lived ``hermes acp`` is stopped after this long
    # without a turn, and given this long to finish its handshake.
    "acp_idle_timeout_seconds": 900,
    "acp_start_timeout_seconds": 120,
    # r11: a prewarmed ``hermes acp`` (initialize only, no session) that no
    # box claims is stopped after this long.
    "acp_warm_idle_seconds": 300,
    "registry_path": DEFAULT_REGISTRY_PATH,
    "local_hermes_home": None,
    "cache_dir": os.path.expanduser("~/.cache/hermes-sessions"),
    # Left unset by default: a hardcoded "python3" would resolve to
    # whatever system interpreter is first on PATH, which may not be the
    # managed runtime the native UI/CLI actually needs (see
    # docs/integration-notes.md on the system Python 3.9/SQLite mismatch).
    # launch.py falls back to HERMES_SESSIONS_PYTHON / sys.executable when
    # this is None.
    "python": None,
    "hermes_executable": "hermes",
    # Where the slash-command probe starts looking for the installed launcher;
    # unset means hermes_executable.
    "commands_probe_executable": None,
    "hsm_path": os.path.join(os.path.expanduser("~"), ".cargo", "bin", "hsm"),
    # The input box's animated status line (glyph motion, shimmer, rotating
    # verb, ~10 fps redraw while focused). Read by the native UI; validated
    # here so a typo is reported rather than silently ignored.
    "animations": True,
    # Which key sends from the input box: "enter" (default) or "ctrl-enter"
    # (Enter then inserts a newline; IME-safe). Read by the native UI;
    # validated here so a typo is reported rather than silently ignored.
    "send_key": "enter",
    # Local private copy of remote transcript bodies (user-approved
    # 2026-11-12); see bridge/transcript_cache.py.
    "transcript_cache": True,
    "transcript_cache_max_mb": 256,
    # Reuse one SSH connection per host (ControlMaster) from a private,
    # short socket directory; None means /tmp/hs-cm-<uid>.
    "ssh_control_master": True,
    "ssh_control_dir": None,
    # Unsent box drafts and input history survive a restart in a private
    # 0600 file (bridge/box_store.py); never sent by themselves.
    "persist_drafts": True,
    # Local mm-sync databases for Mattermost names and thread state; empty
    # leaves the feature off.
    "mm_sync_dbs": [],
    # r12-look: per-host look for the native UI. `read_only: true` also
    # makes the bridge refuse the input box's turn / ACP session for that
    # host (the native box refuses first).
    "hosts": {},
}

# Registry fields that are routing metadata; everything else (tokens, headers,
# auth mode, etc.) is discarded on parse so secrets never reach this process's
# memory beyond the raw JSON read itself.
_ROUTING_FIELDS = (
    "id",
    "kind",
    "label",
    "host",
    "user",
    "port",
    "keyPath",
    "remoteHermesPath",
    "remoteProfile",
    "url",
)


class ConfigError(Exception):
    """Raised for malformed config/registry files. Message must stay safe to log."""


def _validate_config_types(cfg, target):
    aliases = cfg.get("ssh_aliases")
    if not isinstance(aliases, dict):
        raise ConfigError(f"config at {target}: ssh_aliases must be an object")
    for key, value in aliases.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise ConfigError(f"config at {target}: ssh_aliases entries must be string -> string")

    for key in ("ssh_timeout_seconds", "turn_timeout_seconds", "turn_absolute_timeout_seconds",
                "acp_idle_timeout_seconds", "acp_start_timeout_seconds", "acp_warm_idle_seconds"):
        timeout = cfg.get(key)
        if isinstance(timeout, bool) or not isinstance(timeout, (int, float)) or timeout <= 0:
            raise ConfigError(f"config at {target}: {key} must be a positive number")

    for key in ("workspace_label", "cache_dir", "hermes_executable", "registry_path"):
        value = cfg.get(key)
        if not isinstance(value, str) or not value:
            raise ConfigError(f"config at {target}: {key} must be a non-empty string")

    if not isinstance(cfg.get("animations"), bool):
        raise ConfigError(f"config at {target}: animations must be true or false")
    if cfg.get("send_key") not in ("enter", "ctrl-enter"):
        raise ConfigError(f'config at {target}: send_key must be "enter" or "ctrl-enter"')
    for key in ("transcript_cache", "ssh_control_master", "persist_drafts"):
        if type(cfg.get(key)) is not bool:
            raise ConfigError(f"config at {target}: {key} must be a boolean")
    max_mb = cfg.get("transcript_cache_max_mb")
    if type(max_mb) is not int or not 1 <= max_mb <= 65536:
        raise ConfigError(f"config at {target}: transcript_cache_max_mb must be an integer from 1 to 65536")
    control_dir = cfg.get("ssh_control_dir")
    if control_dir is not None and (not isinstance(control_dir, str) or not os.path.isabs(control_dir)):
        raise ConfigError(f"config at {target}: ssh_control_dir must be an absolute path or null")

    for key in ("local_hermes_home", "python", "commands_probe_executable"):
        value = cfg.get(key)
        if value is not None and (not isinstance(value, str) or not value):
            raise ConfigError(f"config at {target}: {key} must be a non-empty string or null")


def _validate_mm_sync_dbs(value, target):
    """Absolute literal paths only: rejected, never expanded or normalized."""
    if not isinstance(value, list):
        raise ConfigError(f"config at {target}: mm_sync_dbs must be a list of absolute paths")
    for path in value:
        if (not isinstance(path, str) or not path or not os.path.isabs(path)
                or os.path.normpath(path) != path or any(ord(ch) < 32 or ord(ch) == 127 for ch in path)):
            raise ConfigError(f"config at {target}: mm_sync_dbs entries must be absolute literal paths")


_HOST_ID = re.compile(r"^[A-Za-z0-9._-]{1,128}$")
_HEX_ACCENT = re.compile(r"^#[0-9A-Fa-f]{6}$")
_NAMED_ACCENTS = frozenset({
    "red", "green", "yellow", "blue", "magenta", "cyan", "gray", "grey", "white",
    "light-red", "light-green", "light-yellow", "light-blue", "light-magenta", "light-cyan",
})
MAX_QUICK_DIALS = 9
MAX_DIAL_CHARS = 32000


def _validate_hosts(value, target):
    """r12-look: ``{connection_id: {accent?, read_only?}}``. A malformed
    entry is an error (a typo must never leave a read-only host writable)."""
    if not isinstance(value, dict):
        raise ConfigError(f"config at {target}: hosts must be an object keyed by connection id")
    for key, entry in value.items():
        if not isinstance(key, str) or not _HOST_ID.match(key):
            raise ConfigError(f"config at {target}: hosts keys must be connection ids")
        if not isinstance(entry, dict) or set(entry) - {"accent", "read_only"}:
            raise ConfigError(f"config at {target}: hosts entries take only accent and read_only")
        accent = entry.get("accent")
        if accent is not None and not (isinstance(accent, str)
                                       and (accent in _NAMED_ACCENTS or _HEX_ACCENT.match(accent))):
            raise ConfigError(f"config at {target}: hosts accent must be a colour name or #rrggbb")
        if "read_only" in entry and type(entry["read_only"]) is not bool:
            raise ConfigError(f"config at {target}: hosts read_only must be true or false")


def _validate_look(cfg, target):
    """r12-look: fields read only by the native UI, checked here so a typo
    is reported rather than silently ignored."""
    for key, allowed in (("theme", ("default", "none")), ("colors", ("auto", "16")),
                         ("glyphs", ("auto", "unicode", "ascii"))):
        if key in cfg and cfg[key] is not None and cfg[key] not in allowed:
            raise ConfigError(f"config at {target}: {key} must be one of {', '.join(allowed)}")
    if "reduced_motion" in cfg and cfg["reduced_motion"] is not None \
            and type(cfg["reduced_motion"]) is not bool:
        raise ConfigError(f"config at {target}: reduced_motion must be true or false")
    hours = cfg.get("welcome_back_hours")
    if hours is not None and (isinstance(hours, bool) or not isinstance(hours, (int, float))
                              or not hours >= 0):
        raise ConfigError(f"config at {target}: welcome_back_hours must be a number >= 0")
    dials = cfg.get("quick_dials")
    if dials is not None:
        if not isinstance(dials, list) or len(dials) > MAX_QUICK_DIALS or any(
                d is not None and not (isinstance(d, str) and d.strip() and len(d) <= MAX_DIAL_CHARS)
                for d in dials):
            raise ConfigError(f"config at {target}: quick_dials must be up to {MAX_QUICK_DIALS} "
                              f"non-empty strings (<= {MAX_DIAL_CHARS} chars) or null")


def host_read_only(cfg, connection_id):
    """Whether the config marks this connection read-only (r12-look)."""
    entry = (cfg.get("hosts") or {}).get(connection_id)
    return isinstance(entry, dict) and entry.get("read_only") is True


def load_config(path=None):
    """Load hermes-sessions config, filling in defaults for absent fields."""
    cfg = dict(_DEFAULTS)
    target = path or DEFAULT_CONFIG_PATH
    if not os.path.isfile(target):
        return cfg
    try:
        with open(target, "r", encoding="utf-8") as f:
            raw = json.load(f)
    except (OSError, ValueError) as exc:
        raise ConfigError(f"failed to read config at {target}: {exc}") from exc
    if not isinstance(raw, dict):
        raise ConfigError(f"config at {target} must be a JSON object")
    cfg.update(raw)
    _validate_config_types(cfg, target)
    _validate_mm_sync_dbs(cfg.get("mm_sync_dbs"), target)
    _validate_hosts(cfg.get("hosts"), target)
    _validate_look(cfg, target)
    return cfg


def parse_registry(path):
    """Parse the Desktop connections registry, keeping only routing fields.

    Returns [] when the registry file does not exist (no Desktop install yet
    is not an error). Raises ConfigError for a present-but-corrupt file.
    """
    if not os.path.isfile(path):
        return []
    try:
        with open(path, "r", encoding="utf-8") as f:
            raw = json.load(f)
    except (OSError, ValueError) as exc:
        raise ConfigError(f"failed to read connections registry at {path}: {exc}") from exc
    if not isinstance(raw, dict):
        raise ConfigError(f"connections registry at {path} must be a JSON object")
    connections = raw.get("connections")
    if not isinstance(connections, list):
        raise ConfigError(f"connections registry at {path} has no connections[] list")
    result = []
    seen_ids = set()
    for entry in connections:
        if not isinstance(entry, dict):
            continue
        connection_id = entry.get("id")
        if not isinstance(connection_id, str) or not connection_id:
            continue  # unknown/malformed entry: skip rather than fail the whole registry
        if connection_id in seen_ids:
            raise ConfigError(
                f"connections registry at {path} has duplicate connection id {connection_id!r}"
            )
        seen_ids.add(connection_id)
        result.append({k: entry[k] for k in _ROUTING_FIELDS if k in entry})
    return result

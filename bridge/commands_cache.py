"""Slash candidates for the input box before (and without) an ACP session.

The ACP session learns its full command list only after initialize and
``session/new``/``resume`` plus the registry probe (seconds), and only once
the first prompt opened it. ``commands_list`` answers the box directly in
two stages: ``quick`` is ACP's static built-ins plus the SKILL.md scan
(never the probe, never a Hermes process), the full stage is the probe
merged exactly like the session merges it. The last full list per exact
(connection_id, profile) persists in one private file under ``cache_dir``
(0700 dir, 0600 file, atomic, symlink/foreign/wider refused; names,
descriptions and src only, plus the refused aliases) so the popup fills
instantly after a restart. A malformed file is ignored and rewritten.
"""

import os
import time

from bridge import acp_session, box_store, commands_probe
from bridge.sanitize import validate_cli_profile, validate_identifier

CACHE_FILE = "slash-commands-v1.json"
MAX_ENTRIES = 64
MAX_REFUSED_ALIASES = 64
# Rust kills a bridge request at 40 s; the whole full stage fits inside.
FULL_BUDGET_SECONDS = 34
_PROBE_RUNTIME_SECONDS = 8
_PROBE_SECONDS = 22
_MIN_SKILLS_SECONDS = 2

# Hermes' ACP adapter advertises exactly these (acp_adapter/
# gateway_session_meta.py COMMANDS), in this order, without starting.
ACP_BUILTINS = [
    {"name": name, "desc": desc, "hint": hint, "src": "builtin"}
    for name, desc, hint in (
        ("help", "List available commands", ""),
        ("model", "Show current model and provider, or switch models", "model name to switch to"),
        ("tools", "List available tools", ""),
        ("context", "Show conversation context usage", ""),
        ("reset", "Clear conversation history", ""),
        ("compress", "Compress conversation context", ""),
        ("steer", "Inject guidance into the currently running agent turn", "guidance for the active turn"),
        ("queue", "Queue a prompt to run after the current turn finishes", "prompt to run next"),
        ("usage", "Show token usage and rate limits", ""),
        ("status", "Show session, model, token, and context info", ""),
        ("version", "Show Hermes version", ""),
        ("title", "Show or set the session title", "new title"),
        ("undo", "Remove the last N user turns and their replies", "number of turns"),
        ("retry", "Resend the last user message", ""),
    )
]


def cache_path(config):
    return os.path.join(box_store._dir(config), CACHE_FILE)


def _clean_items(raw):
    """Valid ``{name, desc, hint:"", src}`` rows, first name wins, excluded
    names dropped, at most MAX_ITEMS. Anything malformed is dropped."""
    items, seen = [], set(commands_probe.EXCLUDED)
    for item in raw if isinstance(raw, list) else []:
        if not isinstance(item, dict):
            continue
        name, src = item.get("name"), item.get("src")
        if not isinstance(name, str) or not commands_probe._NAME_RE.match(name) or name in seen \
                or src not in commands_probe.SOURCES:
            continue
        seen.add(name)
        items.append({"name": name, "desc": commands_probe.clean_text(item.get("desc"), commands_probe.MAX_DESC_CHARS),
                      "hint": "", "src": src})
        if len(items) >= commands_probe.MAX_ITEMS:
            break
    return items


def _clean_aliases(raw):
    out = []
    for alias in raw if isinstance(raw, list) else []:
        if isinstance(alias, str) and commands_probe._NAME_RE.match(alias) and alias not in out:
            out.append(alias)
    return sorted(out)[:MAX_REFUSED_ALIASES]


def _valid_key(connection_id, profile):
    try:
        validate_identifier(connection_id, "connection_id")
        validate_cli_profile(profile)
    except ValueError:
        return False
    return True


def _clean_entry(raw):
    if not isinstance(raw, dict) or not _valid_key(raw.get("connection_id"), raw.get("profile")):
        return None
    saved_at = raw.get("saved_at")
    if isinstance(saved_at, bool) or not isinstance(saved_at, (int, float)):
        return None
    aliases = _clean_aliases(raw.get("refused_aliases"))
    items = [i for i in _clean_items(raw.get("items")) if i["name"] not in aliases]
    return {"connection_id": raw["connection_id"], "profile": raw["profile"], "saved_at": saved_at,
            "items": items, "refused_aliases": aliases}


def _read_raw(config):
    """Stored entries, or [] when absent or malformed. A file or directory
    that is not private (symlink, foreign, wider) raises: refused, not used."""
    path = cache_path(config)
    try:
        value = box_store._read(path)
    except ValueError as exc:
        if "not private" in str(exc):
            raise
        return []
    except OSError as exc:
        raise ValueError(f"slash cache unreadable: {exc.__class__.__name__}") from None
    if value is None or not isinstance(value.get("entries"), list):
        return []
    return [e for e in (_clean_entry(raw) for raw in value["entries"]) if e is not None]


def load_entries(config):
    return _read_raw(config)


def entry_for(config, connection_id, profile):
    for entry in _read_raw(config):
        if entry["connection_id"] == connection_id and entry["profile"] == profile:
            return entry
    return None


def refused_aliases_for(config, connection_id, profile):
    """Refused aliases from the last full list, or empty when the cache is
    missing or unusable (refusal of the fixed names never depends on it)."""
    try:
        entry = entry_for(config, connection_id, profile)
    except ValueError:
        return set()
    return set(entry["refused_aliases"]) if entry else set()


def save_entry(config, connection_id, profile, items, refused_aliases, now=None):
    validate_identifier(connection_id, "connection_id")
    validate_cli_profile(profile)
    path = cache_path(config)
    aliases = _clean_aliases(list(refused_aliases))
    entry = {"connection_id": connection_id, "profile": profile, "saved_at": time.time() if now is None else now,
             "items": [{"name": i["name"], "desc": i["desc"], "src": i["src"]}
                       for i in _clean_items(items) if i["name"] not in aliases],
             "refused_aliases": aliases}
    with box_store._locked(path):
        kept = [e for e in _read_raw(config)
                if (e["connection_id"], e["profile"]) != (connection_id, profile)]
        kept.sort(key=lambda e: e["saved_at"])
        kept = kept[-(MAX_ENTRIES - 1):] + [entry]
        stored = [{**e, "items": [{"name": i["name"], "desc": i["desc"], "src": i["src"]} for i in e["items"]]}
                  for e in kept]
        box_store._write(path, {"v": 1, "entries": stored})
    return entry


def quick_list(connection, profile, config):
    """(items, refused aliases): ACP's static built-ins plus the skill scan,
    minus excluded names and the aliases the last full list refused."""
    refused = refused_aliases_for(config, connection["id"], profile)
    try:
        skills = acp_session.list_profile_skills(connection, profile, config)
    except Exception:  # noqa: BLE001 - the built-ins still answer
        skills = []
    return acp_session.merge_commands(ACP_BUILTINS, skills, refused), refused


def full_list(connection, profile, config):
    """(items, refused aliases, partial) within FULL_BUDGET_SECONDS. A
    complete probe result is persisted; a partial one never is."""
    deadline = time.monotonic() + FULL_BUDGET_SECONDS
    items, refused, partial = acp_session.gather_commands(
        connection, profile, config, deadline=deadline,
        runtime_timeout=_PROBE_RUNTIME_SECONDS, probe_timeout=_PROBE_SECONDS,
        remote_timeout=min(config.get("ssh_timeout_seconds", 12) + _PROBE_RUNTIME_SECONDS + _PROBE_SECONDS,
                           FULL_BUDGET_SECONDS - _MIN_SKILLS_SECONDS))
    if partial:
        refused = refused | refused_aliases_for(config, connection["id"], profile)
    merged = acp_session.merge_commands(ACP_BUILTINS, items, refused)
    if not partial:
        save_entry(config, connection["id"], profile, merged, refused)
    return merged, refused, partial

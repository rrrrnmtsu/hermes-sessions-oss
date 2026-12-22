"""Skill slash commands of one profile, for the input box's popup.

Hermes ACP's ``available_commands_update`` lists only its built-ins, yet a
prompt ``/<skill> ...`` is expanded as that skill. This mirrors Hermes' rule
(agent/skill_commands.py): every ``<profile skills dir>/**/SKILL.md`` whose
frontmatter ``name`` slugifies to a command, minus skills whose
``platforms`` exclude this OS and names under ``skills.disabled``.

Stdlib only and free of package imports: the same file runs on remote hosts
as ``python3 -c <this source>`` with the profile on stdin (REMOTE_SOURCE),
where PyYAML is not guaranteed, so frontmatter is read as simple
``key: value`` lines.
"""

import json
import os
import re
import sys

MAX_SKILLS = 500
MAX_FILES = 5000
MAX_SKILL_BYTES = 64 * 1024
MAX_DESC_CHARS = 80
_PLATFORM_NAMES = {"darwin": "macos", "linux": "linux", "win32": "windows", "cygwin": "windows"}
_PLATFORM_ALIASES = {"darwin": "macos", "mac": "macos", "osx": "macos", "win32": "windows", "win": "windows"}


def slugify(name):
    slug = re.sub(r"[\s_]+", "-", name.strip().lower())
    slug = re.sub(r"[^a-z0-9-]", "", slug)
    return re.sub(r"-{2,}", "-", slug).strip("-")


def _unquote(value):
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def _inline_list(value):
    value = value.strip()
    if value.startswith("[") and value.endswith("]"):
        return [_unquote(v) for v in value[1:-1].split(",") if v.strip()]
    return [_unquote(value)] if value else []


def parse_frontmatter(text):
    """Top-level ``key: value`` pairs of a leading ``---`` block. Block
    scalars (``>``/``|``) join their indented lines; ``- item`` lines under
    an empty value become a list."""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return {}
    out, key, block = {}, None, None
    for line in lines[1:]:
        if line.strip() == "---":
            break
        if line[:1] in (" ", "\t") or line.startswith("- "):
            item = line.strip()
            if key is None or not item:
                continue
            if item.startswith("- ") and block != "scalar":
                if not isinstance(out.get(key), list):
                    out[key] = []
                out[key].append(_unquote(item[2:]))
            elif block == "scalar":
                out[key] = (out[key] + "\n" + item) if out[key] else item
            continue
        match = re.match(r"([A-Za-z0-9_.-]+)\s*:\s*(.*)$", line)
        if not match:
            key = None
            continue
        key, value = match.group(1), match.group(2).strip()
        if value in (">", "|", ">-", "|-", ">+", "|+"):
            out[key], block = "", "scalar"
        elif value == "":
            out[key], block = "", "list"
        else:
            out[key], block = _unquote(value), None
    return out


def disabled_skills(config_text):
    """Names under ``skills: disabled:`` in a profile config.yaml, when the
    layout is the simple one; anything else yields nothing."""
    names, in_skills, in_disabled, indent = set(), False, False, None
    for line in config_text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line[:1].isspace():
            in_skills = line.split("#")[0].strip() == "skills:"
            in_disabled = False
            continue
        if not in_skills:
            continue
        stripped = line.strip()
        lead = len(line) - len(line.lstrip())
        match = re.match(r"disabled\s*:\s*(.*)$", stripped)
        if match:
            indent, in_disabled = lead, True
            names.update(_inline_list(match.group(1)) if match.group(1) else [])
            continue
        if in_disabled and stripped.startswith("- ") and lead >= indent:
            names.add(_unquote(stripped[2:]))
        elif lead <= (indent or 0):
            in_disabled = False
    return names


def _platform_ok(value, host):
    if value in (None, "", []):
        return True
    wanted = value if isinstance(value, list) else _inline_list(value)
    wanted = {_PLATFORM_ALIASES.get(w.strip().lower(), w.strip().lower()) for w in wanted}
    return not wanted or host in wanted or "all" in wanted


def list_skill_commands(skills_dir, config_path=None, platform=None, limit=MAX_SKILLS):
    """[{name, desc, hint:"", src:"skill"}] sorted by name, at most *limit*."""
    host = _PLATFORM_NAMES.get(platform or sys.platform, platform or sys.platform)
    disabled = set()
    if config_path and os.path.isfile(config_path):
        try:
            with open(config_path, encoding="utf-8", errors="replace") as f:
                disabled = disabled_skills(f.read(MAX_SKILL_BYTES * 4))
        except OSError:
            disabled = set()
    found, seen_files = {}, 0
    for dirpath, dirnames, filenames in os.walk(skills_dir):
        dirnames[:] = sorted(d for d in dirnames if not d.startswith("."))
        if "SKILL.md" not in filenames:
            continue
        seen_files += 1
        if seen_files > MAX_FILES:
            break
        try:
            with open(os.path.join(dirpath, "SKILL.md"), encoding="utf-8", errors="replace") as f:
                meta = parse_frontmatter(f.read(MAX_SKILL_BYTES))
        except OSError:
            continue
        raw_name = meta.get("name") if isinstance(meta.get("name"), str) and meta.get("name") else os.path.basename(dirpath)
        if raw_name in disabled or not _platform_ok(meta.get("platforms"), host):
            continue
        slug = slugify(raw_name)
        if not slug or slug in disabled or slug in found:
            continue
        desc = meta.get("description") if isinstance(meta.get("description"), str) else ""
        desc = next((l.strip() for l in desc.splitlines() if l.strip()), "")
        if len(desc) > MAX_DESC_CHARS:
            desc = desc[:MAX_DESC_CHARS - 1] + "…"
        found[slug] = {"name": slug, "desc": desc, "hint": "", "src": "skill"}
    return [found[k] for k in sorted(found)][:limit]


def profile_paths(root, profile):
    """(skills dir, config.yaml) of *profile* under the common root."""
    home = root if profile == "default" else os.path.join(root, "profiles", profile)
    return os.path.join(home, "skills"), os.path.join(home, "config.yaml")


def _remote_main():
    payload = json.load(sys.stdin)
    profile = payload["profile"]
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", str(profile)):
        print(json.dumps({"ok": False, "error": "bad profile"}))
        return
    skills_dir, config = profile_paths(os.path.expanduser("~/.hermes"), profile)
    print(json.dumps({"ok": True, "items": list_skill_commands(skills_dir, config, limit=MAX_SKILLS)}))


def _remote_source():
    with open(os.path.abspath(__file__), encoding="utf-8") as f:
        return f.read() + "\n_remote_main()\n"


# Run remotely via ``python3 -c`` there is no __file__ (and no need for it).
REMOTE_SOURCE = _remote_source() if "__file__" in globals() else None

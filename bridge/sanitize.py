"""Stdlib-only text sanitization shared by local and remote probe code paths.

Keep this module free of third-party imports: its source is shipped verbatim
to remote hosts as the body of a ``python3 -c`` invocation (see transport.py).
"""

import json
import re

# CSI: ESC [ ... final-byte (7-bit form) or a single 0x9B byte (8-bit form);
# OSC: ESC ] ... (BEL or ESC \\) — this also covers OSC52 (clipboard set/
# query), which is just an OSC sequence with "52" as its first parameter.
# Bare C0/C1 controls are stripped too, except \t/\n which are kept for
# readable multi-line previews.
_CSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
_CSI_8BIT_RE = re.compile(r"\x9b[0-9;?]*[ -/]*[@-~]")
_OSC_RE = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?")
_OTHER_ESC_RE = re.compile(r"\x1b")
_C0_RE = re.compile(r"[\x00-\x08\x0b-\x1f\x7f]")
_C1_RE = re.compile(r"[\x80-\x9f]")
MAX_IDENTIFIER_BYTES = 256
_IDENTIFIER_CONTROL_RE = re.compile(r"[\x00-\x1f\x7f-\x9f]")


def validate_identifier(value, field_name):
    """Match UI-state identifiers: nonempty, <=256 UTF-8 bytes, no controls.

    Reject rather than strip/repair; spaces and printable Unicode stay exact.
    """
    if not isinstance(value, str) or not value or _IDENTIFIER_CONTROL_RE.search(value):
        raise ValueError(f"{field_name} must be a nonempty identifier without control characters")
    try:
        size = len(value.encode("utf-8"))
    except UnicodeEncodeError as exc:
        raise ValueError(f"{field_name} must be valid UTF-8") from exc
    if size > MAX_IDENTIFIER_BYTES:
        raise ValueError(f"{field_name} must be at most {MAX_IDENTIFIER_BYTES} UTF-8 bytes")
    return value


def validate_cli_profile(value):
    """Keep Core's canonical profile-id grammar without applying CLI normalization."""
    validate_identifier(value, "profile")
    if re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", value) is None:
        raise ValueError("profile must be an exact canonical Core profile id; normalization is not allowed")
    return value


def strip_control_sequences(text):
    """Remove terminal escape sequences (CSI/OSC, 7-bit and 8-bit) and bare
    C0/C1 control characters."""
    if not isinstance(text, str):
        return ""
    text = _OSC_RE.sub("", text)
    text = _CSI_RE.sub("", text)
    text = _CSI_8BIT_RE.sub("", text)
    text = _OTHER_ESC_RE.sub("", text)
    text = _C0_RE.sub("", text)
    text = _C1_RE.sub("", text)
    return text


def flatten_content(raw):
    """Flatten a message's stored content into plain text.

    Accepts a plain string, a JSON-encoded string of a multimodal parts
    list, or an already-decoded list/dict. Only ``type: text`` parts are
    kept; images/tool payloads are dropped rather than previewed.
    """
    if raw is None:
        return ""
    if isinstance(raw, str):
        candidate = raw.strip()
        if candidate.startswith("[") or candidate.startswith("{"):
            try:
                raw = json.loads(raw)
            except ValueError:
                return raw
        else:
            return raw
    if isinstance(raw, dict):
        raw = [raw]
    if isinstance(raw, list):
        parts = []
        for item in raw:
            if isinstance(item, dict) and item.get("type") == "text":
                text = item.get("text")
                if isinstance(text, str):
                    parts.append(text)
        return "\n".join(parts)
    return ""


def truncate(text, max_chars):
    """Cut *text* to at most *max_chars* characters (unicode code points)."""
    if text is None:
        return ""
    if len(text) <= max_chars:
        return text
    return text[:max_chars]

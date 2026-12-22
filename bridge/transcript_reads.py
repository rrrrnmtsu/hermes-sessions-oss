"""Cached-then-live transcript reads for remote owners.

``cached=True`` answers from the private store only (never SSH): ``hit``,
``miss``, ``bypass`` (cache off, or a local owner whose own state.db is the
fast path) or ``unavailable`` with a short reason. A live read first brings
the cache tip up to date (delta after the cached tip; any doubt means a full
refetch that replaces the owner's rows), then serves the page from the
store. Remote failures propagate unchanged: the caller keeps whatever it
already showed and marks it stale, never empty-success.

Cursors handed out while caching are bridge anchors (``a1.`` + a message
coordinate) so older pages can be served from the store and resumed on the
remote via ``before_anchor``. Opaque remote cursors keep working unchanged.
"""

import base64
import hashlib
import json
import os
import sqlite3
import stat
import subprocess
import time

from bridge import transcript_cache
from bridge.history import READER_DELTA_WINDOW
from bridge.sanitize import validate_identifier

ANCHOR_PREFIX = "a1."
PAGE_LIMIT = 40
PAGE_CHARS = 16000
PREVIEW_MESSAGES = 8
PREVIEW_CHARS = 4000
# Catch-up after the cached tip: chunk size, chunk count and a wall-clock
# budget that keeps a live read well inside the 40 s native bridge bound.
DELTA_LIMIT = 200
DELTA_CHARS = 64000
MAX_CATCHUP_CHUNKS = 4
REFRESH_BUDGET_SECONDS = 20
MAX_REFRESH_ATTEMPTS = 2
_ALIAS_KEYS = ("hostname", "user", "port", "proxyjump", "proxycommand", "hostkeyalias")
_ROLES = ("user", "assistant")


def applies(connection, config):
    # A loaded config always names cache_dir; an ad-hoc dict without it has
    # no business resolving (and writing) the per-user default location.
    return (config.get("transcript_cache", True) is True and bool(config.get("cache_dir"))
            and connection.get("kind") != "local")


# -- cursors -------------------------------------------------------------
def encode_anchor(segment_id, message_id):
    raw = json.dumps([segment_id, message_id], separators=(",", ":"), ensure_ascii=True).encode()
    return ANCHOR_PREFIX + base64.urlsafe_b64encode(raw).decode().rstrip("=")


def decode_anchor(token):
    """(segment_id, message_id) for a bridge anchor, None for a remote cursor."""
    if not isinstance(token, str) or not token.startswith(ANCHOR_PREFIX):
        return None
    body = token[len(ANCHOR_PREFIX):]
    try:
        value = json.loads(base64.b64decode(body + "=" * (-len(body) % 4), altchars=b"-_", validate=True))
        if not isinstance(value, list) or len(value) != 2:
            raise ValueError("shape")
        segment_id, message_id = value
        validate_identifier(segment_id, "segment_id")
        if type(message_id) is not int or not 1 <= message_id < 2**63:
            raise ValueError("message id")
    except (ValueError, TypeError, UnicodeError) as exc:
        raise ValueError("invalid reader cursor") from exc
    return segment_id, message_id


# -- identity ------------------------------------------------------------
def resolve_alias(alias):
    """Local-only ``ssh -G`` view of where *alias* points (no connection)."""
    if not isinstance(alias, str) or not alias or alias.startswith("-"):
        return None
    try:
        proc = subprocess.run(["ssh", "-G", alias], capture_output=True, text=True, timeout=3, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        return None
    if proc.returncode != 0:
        return None
    return sorted(line.strip() for line in proc.stdout.splitlines() if line.split(" ", 1)[0] in _ALIAS_KEYS)


def route_signature(connection, config):
    alias = (config.get("ssh_aliases") or {}).get(connection["id"])
    if alias:
        resolved = resolve_alias(alias)
        if resolved is None:
            return None
    else:
        resolved = [connection.get(key) for key in ("host", "user", "port", "keyPath")]
    raw = json.dumps([connection["id"], connection.get("kind"), alias, resolved], sort_keys=True)
    return hashlib.sha256(raw.encode()).hexdigest()


def _fingerprint(identity):
    if (not isinstance(identity, dict) or not isinstance(identity.get("host"), str)
            or not isinstance(identity.get("root"), str) or not identity["root"]
            or not (identity.get("machine") is None or isinstance(identity.get("machine"), str))
            or not (identity.get("hostkey") is None or isinstance(identity.get("hostkey"), str))):
        raise ValueError("remote did not report a usable identity")
    parts = [identity["host"], identity.get("machine"), identity["root"]]
    if identity.get("hostkey"):
        # Appended only when present, so machine-id hosts keep their old fingerprint.
        parts.append(identity["hostkey"])
    raw = json.dumps(parts)
    return hashlib.sha256(raw.encode()).hexdigest()


# -- validation ----------------------------------------------------------
def _validated_messages(messages):
    if not isinstance(messages, list):
        raise ValueError("malformed reader response")
    for m in messages:
        if (not isinstance(m, dict) or not isinstance(m.get("segment_id"), str) or type(m.get("id")) is not int
                or m.get("role") not in _ROLES or not isinstance(m.get("content"), str)
                or not isinstance(m.get("digest"), str)
                or isinstance(m.get("timestamp"), bool) or not isinstance(m.get("timestamp", 0), (int, float))):
            raise ValueError("malformed reader response")
    return messages


def _meta(resp, fingerprint, route_sig):
    lineage = resp.get("lineage_ids")
    if not isinstance(lineage, list) or not all(isinstance(x, str) for x in lineage):
        raise ValueError("malformed reader response")
    return {"fingerprint": fingerprint, "route_sig": route_sig, "root_id": resp.get("id"),
            "tip_id": resp.get("tip_id"), "lineage_ids": lineage, "has_more": bool(resp.get("has_more")),
            "archived": resp.get("archived") is True}


def _remote_ok(resp):
    if not isinstance(resp, dict) or not resp.get("ok") or resp.get("error"):
        raise ValueError((resp or {}).get("error") or "reader failed")
    return resp


# -- page shaping ------------------------------------------------------------
def _coord(message):
    return message["segment_id"], message["id"]


def _shape(chosen, closeness=None, max_chars=PAGE_CHARS):
    """Apply the reader's character budget: newest first, or nearest the anchor."""
    order = list(range(len(chosen)))
    priority = list(reversed(order)) if closeness is None else sorted(order, key=lambda i: (abs(i - closeness), i))
    kept, remaining, truncated = {}, max_chars, False
    for i in priority:
        if remaining <= 0:
            truncated = True
            break
        m = chosen[i]
        text = m["content"][:remaining]
        truncated = truncated or len(text) < len(m["content"]) or bool(m.get("cut"))
        kept[i] = {"segment_id": m["segment_id"], "id": m["id"], "timestamp": m.get("timestamp") or 0,
                   "role": m["role"], "content": text}
        remaining -= len(text)
    return [kept[i] for i in sorted(kept)], truncated


def _page(messages, session, before=None, around=None, limit=PAGE_LIMIT, max_chars=PAGE_CHARS):
    """A reader page from cached rows, or None when the cache cannot answer."""
    coords = [_coord(m) for m in messages]
    closeness = None
    if before is not None:
        if before not in coords:
            return None
        pool = messages[:coords.index(before)]
        if not pool and session["has_more"]:
            return None
        start = max(0, len(pool) - limit)
        chosen = pool[start:]
    elif around is not None:
        if around not in coords:
            return None
        index = coords.index(around)
        start = max(0, min(index - limit // 2, len(messages) - limit))
        chosen = messages[start:start + limit]
        closeness = index - start
    else:
        start = max(0, len(messages) - limit)
        chosen = messages[start:]
    page, truncated = _shape(chosen, closeness, max_chars)
    first = start + next((i for i, m in enumerate(chosen) if page and _coord(m) == _coord(page[0])), 0)
    has_more = bool(page) and (first > 0 or session["has_more"])
    return {"id": session["root_id"], "tip_id": session["tip_id"], "lineage_ids": session["lineage_ids"],
            "messages": page, "has_more": has_more, "truncated": truncated,
            "next_before": encode_anchor(*_coord(page[0])) if has_more else None}


def _preview(messages):
    chosen = messages[-PREVIEW_MESSAGES:]
    page, truncated = _shape(chosen, None, PREVIEW_CHARS)
    # The coordinate lets the UI place a last-read marker; it carries no body.
    return [{"role": m["role"], "content": m["content"], "timestamp": m["timestamp"],
             **{k: m[k] for k in ("segment_id", "id") if k in m}} for m in page], truncated


def _remote_page(resp):
    """A live remote page re-expressed with bridge anchor cursors."""
    messages = [{k: m[k] for k in ("segment_id", "id", "timestamp", "role", "content")} for m in resp["messages"]]
    has_more = bool(resp.get("has_more")) and bool(messages)
    return {"id": resp.get("id"), "tip_id": resp.get("tip_id"), "lineage_ids": resp.get("lineage_ids"),
            "messages": messages, "has_more": has_more, "truncated": bool(resp.get("truncated")),
            "next_before": encode_anchor(*_coord(messages[0])) if has_more else None}


# -- store access --------------------------------------------------------
def _usable(store, owner, route_sig, include_archived):
    if route_sig is None:
        return None
    session = store.session(owner)
    host = store.host(owner[0])
    if (session is None or host is None or host["route_sig"] != route_sig
            or session["route_sig"] != route_sig or session["fingerprint"] != host["fingerprint"]):
        return None
    if session["archived"] and not include_archived:
        return None
    return session


def _verify(store, connection, route_sig, resp, now):
    fingerprint = _fingerprint(resp.get("identity"))
    store.set_host(connection["id"], route_sig, fingerprint, now)
    return fingerprint


def _window_ok(messages, window, complete):
    if not isinstance(window, list) or not messages:
        return False
    expected = min(READER_DELTA_WINDOW, len(messages))
    if len(window) < expected or (complete and len(window) != expected):
        return False
    return all(isinstance(w, list) and len(w) == 3 and [m["segment_id"], m["id"], m["digest"]] == w
               for m, w in zip(messages[-expected:], window[-expected:]))


def _range_ok(messages, span):
    """The remote's count+hash over the whole cached span (first cached
    message to the cached tip) must match what the store holds."""
    if not isinstance(span, dict):
        return False
    digests = [m["digest"] for m in messages]
    expected = hashlib.sha256("\n".join(digests).encode()).hexdigest()[:32]
    return span.get("count") == len(digests) and span.get("hash") == expected


def _arg(message):
    return {"segment_id": message["segment_id"], "message_id": message["id"]}


def _catch_up(store, owner, connection, route_sig, include_archived, base, fetch, now, deadline):
    """Bring the cached tip up to date chunk by chunk; None asks for a full
    replace (unknown tip, changed lineage, or any edit in the cached span).
    Each chunk is appended against the revision it was computed from."""
    for chunk in range(MAX_CATCHUP_CHUNKS):
        if chunk and time.monotonic() >= deadline:
            break
        session = _usable(store, owner, route_sig, include_archived)
        messages = store.messages(owner) if session else []
        if not messages:
            return None
        resp = _remote_ok(fetch({**base, "limit": DELTA_LIMIT, "max_chars": DELTA_CHARS,
                                 "after": _arg(messages[-1]), "range_from": _arg(messages[0])}))
        fingerprint = _verify(store, connection, route_sig, resp, now)
        if not (store.session(owner) is not None and resp.get("delta") == "ok"
                and resp.get("tip_id") == session["tip_id"] and resp.get("lineage_ids") == session["lineage_ids"]
                and _window_ok(messages, resp.get("window"), complete=not session["has_more"])
                and _range_ok(messages, resp.get("range"))):
            return None
        more = resp.get("more") is True
        store.append(owner, {**_meta(resp, fingerprint, route_sig), "has_more": session["has_more"]},
                     _validated_messages(resp.get("messages")), now, expected=session["revision"],
                     verified=not more)
        if not more:
            return store.session(owner)
    raise ValueError("catch-up incomplete (many new messages); refresh again")


def _refresh(store, owner, connection, route_sig, include_archived, fetch, now):
    base = {"digests": True, "identity": True, "include_archived": include_archived,
            "limit": PAGE_LIMIT, "max_chars": PAGE_CHARS}
    deadline = time.monotonic() + REFRESH_BUDGET_SECONDS
    for _attempt in range(MAX_REFRESH_ATTEMPTS):
        try:
            caught = _catch_up(store, owner, connection, route_sig, include_archived, base, fetch, now, deadline)
            if caught is not None:
                return caught
            seen = store.revision(owner)
            resp = _remote_ok(fetch(base))
            fingerprint = _fingerprint(resp.get("identity"))
            if store.set_host(connection["id"], route_sig, fingerprint, now):
                seen = None  # our own identity check just dropped the rows
            store.replace(owner, _meta(resp, fingerprint, route_sig), _validated_messages(resp.get("messages")),
                          now, expected=seen)
            return store.session(owner)
        except transcript_cache.StaleWrite:
            # Another refresh committed first; recompute from what it wrote.
            continue
    session = _usable(store, owner, route_sig, include_archived)
    if session is None:
        raise ValueError("transcript cache changed during the refresh; retry")
    return session


def _key(owner):
    return owner["connection_id"], owner["profile"], owner["id"]


def _state(state, **extra):
    return {"cache": {"state": state, **extra}}


# -- public entry points ---------------------------------------------------
def _empty(kind):
    empty = {"messages": [], "truncated": False}
    if kind == "reader":
        empty.update(has_more=False, next_before=None)
    return empty


def cached_read(kind, connection, config, owner, include_archived, before=None, around=None, now=None):
    """Store-only answer for ``kind`` ('reader' or 'preview'); never SSH."""
    try:
        return _cached_read(kind, connection, config, owner, include_archived, before, around, now)
    except sqlite3.Error:
        return {**_empty(kind), **_state("unavailable", reason="cache busy or unreadable")}


def live_read(kind, connection, config, owner, include_archived, fetch, before=None, around=None, now=None):
    """Refresh-then-serve, or None when the caller should use the uncached path.

    A store that is busy or unreadable mid-read also means None: the caller
    then reads live without the cache rather than failing the request.
    """
    try:
        return _live_read(kind, connection, config, owner, include_archived, fetch, before, around, now)
    except sqlite3.Error:
        return None


def _cached_read(kind, connection, config, owner, include_archived, before, around, now):
    empty = _empty(kind)
    if not applies(connection, config):
        return {**empty, **_state("bypass")}
    anchor = decode_anchor(before) if before is not None else None
    if before is not None and anchor is None:
        return {**empty, **_state("miss")}
    around = (around["segment_id"], around["message_id"]) if around else None
    try:
        store = transcript_cache.open_store(config, create=False)
    except transcript_cache.CacheMissing:
        return {**empty, **_state("miss")}
    except transcript_cache.CacheUnavailable as exc:
        return {**empty, **_state("unavailable", reason=str(exc))}
    try:
        key = _key(owner)
        session = _usable(store, key, route_signature(connection, config), include_archived)
        if session is None:
            return {**empty, **_state("miss")}
        messages = store.messages(key)
        if kind == "preview":
            preview, truncated = _preview(messages)
            result = {"messages": preview, "truncated": truncated}
        else:
            result = _page(messages, session, before=anchor, around=around)
            if result is None:
                return {**empty, **_state("miss")}
        store.touch(key, time.time() if now is None else now)
        # The age is the tip's last live verification; older-page writes never reset it.
        return {**result, **_state("hit", fetched_at=session["verified_at"])}
    finally:
        store.close()


def _live_read(kind, connection, config, owner, include_archived, fetch, before, around, now):
    if not applies(connection, config):
        return None
    anchor = decode_anchor(before) if before is not None else None
    if before is not None and anchor is None:
        return None
    now = time.time() if now is None else now
    route_sig = route_signature(connection, config)
    if route_sig is None:
        return None
    try:
        store = transcript_cache.open_store(config, now=now)
    except transcript_cache.CacheUnavailable:
        if anchor is None:
            return None
        store = None
    key = _key(owner)
    base = {"digests": True, "identity": True, "include_archived": include_archived,
            "limit": PAGE_LIMIT, "max_chars": PAGE_CHARS}
    try:
        if anchor is not None:
            session = _usable(store, key, route_sig, include_archived) if store else None
            messages = store.messages(key) if session else []
            page = _page(messages, session, before=anchor) if session else None
            if page is not None:
                store.touch(key, now)
                return {**page, **_state("older", from_cache=True, fetched_at=session["verified_at"])}
            resp = _remote_ok(fetch({**base, "before_anchor": {"segment_id": anchor[0], "message_id": anchor[1]}}))
            _validated_messages(resp.get("messages"))
            if store is not None:
                _verify(store, connection, route_sig, resp, now)
                session = _usable(store, key, route_sig, include_archived)
                if session:
                    store.prepend(key, resp["messages"], bool(resp.get("has_more")), now, anchor=anchor)
            return {**_remote_page(resp), **_state("older")}
        session = _refresh(store, key, connection, route_sig, include_archived, fetch, now)
        messages = store.messages(key)
        fresh = _state("fresh", fetched_at=now)
        if kind == "preview":
            preview, truncated = _preview(messages)
            return {"messages": preview, "truncated": truncated, **fresh}
        if around is not None:
            page = _page(messages, session, around=(around["segment_id"], around["message_id"]))
            if page is None:
                resp = _remote_ok(fetch({**base, "around": around}))
                _validated_messages(resp.get("messages"))
                page = _remote_page(resp)
            return {**page, **fresh}
        return {**_page(messages, session), **fresh}
    finally:
        if store is not None:
            store.close()


def inventory_extra(connection, config):
    """Probe fields that let a live inventory confirm identity and deletions."""
    if not applies(connection, config):
        return {}
    try:
        store = transcript_cache.open_store(config, create=False)
    except (transcript_cache.CacheUnavailable, sqlite3.Error):
        return {}
    try:
        known = store.known_ids(connection["id"])
    except sqlite3.Error:
        return {}
    finally:
        store.close()
    return {"identity": True, **({"known_ids": known} if known else {})}


def reconcile_inventory(connection, config, resp, now=None):
    """After a SUCCESSFUL live inventory: adopt its identity, drop deleted owners.

    Always strips the probe's ``missing_ids`` so they never reach metadata
    cache or the UI. Errors here never fail the inventory.
    """
    profiles = resp.get("profiles") if isinstance(resp, dict) else None
    missing = {}
    for name, pdata in (profiles or {}).items():
        if isinstance(pdata, dict) and "missing_ids" in pdata:
            ids = pdata.pop("missing_ids")
            if "error" not in pdata and isinstance(ids, list):
                missing[name] = [sid for sid in ids if isinstance(sid, str)]
    if not applies(connection, config) or "identity" not in resp:
        return
    try:
        route_sig = route_signature(connection, config)
        if route_sig is None:
            return
        store = transcript_cache.open_store(config, create=False)
    except (transcript_cache.CacheUnavailable, ValueError, sqlite3.Error):
        return
    try:
        _verify(store, connection, route_sig, resp, time.time() if now is None else now)
        for name, ids in missing.items():
            for sid in ids:
                store.drop((connection["id"], name, sid))
    except (ValueError, sqlite3.Error):
        return
    finally:
        store.close()


def clear(config, dry_run):
    """List (dry run) or remove only this tool's own store files."""
    path = transcript_cache.store_path(config)
    found, refused = [], []
    for candidate in transcript_cache.companion_paths(path):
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

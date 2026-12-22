"""Fleet inventory orchestration: resolves routes for every configured
connection, fetches concurrently (local in-process, remote over SSH),
merges/sorts/dedupes sessions across sources, and falls back to a stale
cached snapshot per-source on failure instead of a fake success."""

import json
import os
import time
from concurrent.futures import ThreadPoolExecutor

from bridge import cache, mm_sync, probe, transcript_reads, transport
from bridge.sanitize import validate_identifier

# One thread per configured host, bounded: a malformed/huge registry must
# not spawn unbounded SSH subprocesses concurrently.
MAX_SOURCE_CONCURRENCY = 16


def validate_restore_owner(owner):
    """An optional exact triple; never repair identifiers or accept extra fields."""
    if owner is None:
        return None
    fields = ("connection_id", "profile", "id")
    if not isinstance(owner, dict) or set(owner) != set(fields):
        raise ValueError("restore_owner must contain exactly connection_id, profile, id")
    return {field: validate_identifier(owner[field], f"restore_owner.{field}") for field in fields}


def _default_local_root():
    return os.environ.get("HERMES_HOME") or os.path.expanduser("~/.hermes")


def _local_root_for(config):
    return os.path.expanduser(config.get("local_hermes_home") or _default_local_root())


# Round 12: after an ssh authentication failure a host is not contacted
# again by automatic refreshes for 2, then 5, then 15 minutes (persisted, so
# restarts do not retry either); the user's explicit refresh (`retry_auth`)
# still does and starts the ladder over, as does a success.
AUTH_BACKOFF_STEPS = (120, 300, 900)
AUTH_BACKOFF_SECONDS = AUTH_BACKOFF_STEPS[0]
AUTH_PAUSED_ERROR = "ssh authentication failed; automatic retries paused (press r to retry now)"


def _backoff_key(connection_id):
    import hashlib
    return hashlib.sha256(json.dumps(["auth-backoff", 1, connection_id]).encode()).hexdigest()


def auth_paused_until(config, connection_id, now=None):
    """Epoch until which *connection_id* is paused after an auth failure, else None."""
    cache_dir = config.get("cache_dir")
    if not cache_dir:
        return None
    record = cache.read_cache(cache_dir, _backoff_key(connection_id))
    until = record.get("until") if isinstance(record, dict) else None
    if isinstance(until, (int, float)) and not isinstance(until, bool) and until > (now or time.time()):
        return float(until)
    return None


def _has_auth_pause(config, connection_id):
    cache_dir = config.get("cache_dir")
    record = cache.read_cache(cache_dir, _backoff_key(connection_id)) if cache_dir else None
    return isinstance(record, dict) and bool(record.get("until"))


def _set_auth_pause(config, connection_id, until, streak=0):
    cache_dir = config.get("cache_dir")
    if not cache_dir:
        return
    try:
        cache.write_cache(cache_dir, _backoff_key(connection_id), {"until": until, "streak": streak})
    except OSError:
        pass


def _auth_streak(config, connection_id):
    cache_dir = config.get("cache_dir")
    record = cache.read_cache(cache_dir, _backoff_key(connection_id)) if cache_dir else None
    streak = record.get("streak") if isinstance(record, dict) else None
    return streak if isinstance(streak, int) and not isinstance(streak, bool) and streak > 0 else 0


def _config_signature(config):
    return json.dumps(
        {
            "ssh_aliases": config.get("ssh_aliases", {}),
            "registry_path": config.get("registry_path"),
            "local_hermes_home": config.get("local_hermes_home"),
        },
        sort_keys=True,
    )


def _fetch_connection(connection, config, view, limit, offset, query="", restore_owner=None, include_archived=False):
    """Live fetch for one connection. Returns (profiles_dict, error_or_None)."""
    restore_fields = {}
    if restore_owner is not None and restore_owner["connection_id"] == connection["id"]:
        restore_fields = {"restore_profile": restore_owner["profile"], "restore_id": restore_owner["id"]}
    if include_archived:
        restore_fields["include_archived"] = True
    if connection.get("kind") == "local":
        root = config.get("local_hermes_home") or _default_local_root()
        root = os.path.expanduser(root)
        resp = probe.collect_inventory(root, view=view, limit=limit, offset=offset, query=query, **restore_fields)
        if "error" in resp and not resp.get("profiles"):
            return {}, resp["error"], "other", None
        return resp.get("profiles", {}), None, None, resp.get("hermes_version")

    try:
        route = transport.resolve_route(connection, config)
    except transport.UnsupportedRoute as exc:
        return {}, str(exc), "other", None

    # remoteHermesPath names the remote hermes EXECUTABLE, not a home
    # override; the owning host's default home is always this literal,
    # expanded on the remote side (never resolved locally).
    root = "~/.hermes"
    payload = {"op": "inventory_probe", "root": root, "view": view, "limit": limit, "offset": offset, "query": query}
    payload.update(restore_fields)
    payload.update(transcript_reads.inventory_extra(connection, config))
    try:
        resp = transport.run_probe_over_ssh(
            route.argv, payload, timeout=config.get("ssh_timeout_seconds", 12)
        )
    except transport.HostUnreachable as exc:
        return {}, str(exc), exc.kind, None

    if not resp.get("ok", False):
        return {}, resp.get("error", "probe failed"), "other", None

    transcript_reads.reconcile_inventory(connection, config, resp)
    profiles = resp.get("profiles", {})
    host_error = resp.get("error")
    if not profiles and host_error:
        # A successfully-reached host can still report a host-level
        # failure (e.g. root isn't a Hermes home at all). Propagate it
        # instead of a fake empty-but-ok fleet entry.
        return {}, host_error, "other", None
    remote_profile = connection.get("remoteProfile")
    if remote_profile and not query:
        profiles = {remote_profile: profiles[remote_profile]} if remote_profile in profiles else {}
    version = resp.get("hermes_version")
    return profiles, None, None, version if isinstance(version, str) and _version_ok(version) else None


def _version_ok(value):
    import re
    return re.match(r"^[0-9A-Za-z][0-9A-Za-z.+-]{0,39}$", value) is not None


def _profile_error(profiles):
    for data in profiles.values():
        if "error" in data and not data.get("rows"):
            return data["error"]
    return None


def _merge_profiles_with_prior(fresh_profiles, prior_profiles):
    """A profile that errored on this fetch keeps its last good rows
    (visibly marked stale) instead of being blanked to empty; a profile
    that fetched fine stays exactly as fetched, never dragged down by a
    sibling profile's failure."""
    merged = {}
    for name, pdata in fresh_profiles.items():
        if "error" in pdata:
            prior = (prior_profiles or {}).get(name)
            if prior and prior.get("rows"):
                merged[name] = {**prior, "stale": True, "error": pdata["error"]}
                continue
        merged[name] = {**pdata, "stale": False}
    return merged


def run_inventory(connections, config, view, limit, offset, cached=False, query="", restore_owner=None, include_archived=False,
                  retry_auth=False):
    if not isinstance(cached, bool):
        raise ValueError("cached must be a boolean")
    if type(retry_auth) is not bool:
        raise ValueError("retry_auth must be a boolean")
    if type(include_archived) is not bool:
        raise ValueError("include_archived must be a boolean")
    restore_owner = validate_restore_owner(restore_owner)
    cache_dir = config.get("cache_dir")
    sig = _config_signature(config)
    generated_at = time.time()

    def build_source_entry(connection):
        source_restore = restore_owner if restore_owner is not None and restore_owner["connection_id"] == connection["id"] else None
        key = cache.cache_key(sig, connection["id"], view, limit, offset, query, source_restore, include_archived)

        if cached:
            data = cache.read_cache(cache_dir, key)
            if data is None:
                return _empty_loading_entry(connection)
            # Serving from cache is never indistinguishable from a fresh
            # live fetch, even when the original fetch succeeded: `stale`
            # always flips on (connection- AND profile-level), but the last
            # known `reachable`/`fetched_at` are preserved rather than
            # forced to look like a fresh failure.
            return {**data, "stale": True, "profiles": _force_profiles_stale(data.get("profiles", {}))}

        prior = cache.read_cache(cache_dir, key)
        paused = None if retry_auth or connection.get("kind") == "local" else auth_paused_until(config, connection["id"])
        if paused is not None:
            entry = (_entry_from_cached(connection, prior, stale=True, error=AUTH_PAUSED_ERROR) if prior is not None
                     else _empty_loading_entry(connection, error=AUTH_PAUSED_ERROR))
            return {**entry, "error_kind": "auth", "backoff_until": paused}
        extra = {"include_archived": True} if include_archived else {}
        profiles, error, kind, version = _fetch_connection(
            connection, config, view, limit, offset, query, source_restore, **extra)
        backoff_until = None
        if kind == "auth":
            streak = 1 if retry_auth else _auth_streak(config, connection["id"]) + 1
            backoff_until = generated_at + AUTH_BACKOFF_STEPS[min(streak, len(AUTH_BACKOFF_STEPS)) - 1]
            _set_auth_pause(config, connection["id"], backoff_until, streak)
        elif error is None and connection.get("kind") != "local" and _has_auth_pause(config, connection["id"]):
            _set_auth_pause(config, connection["id"], 0)
        if error is None:
            merged_profiles = _merge_profiles_with_prior(profiles, prior.get("profiles") if prior else None)
            any_profile_stale = any(p.get("stale") for p in merged_profiles.values())
            sub_error = _profile_error(merged_profiles)
            entry = _entry_from_profiles(
                connection, merged_profiles, reachable=True, stale=any_profile_stale, error=sub_error
            )
            entry["fetched_at"] = generated_at
            entry["hermes_version"] = version
            cache.write_cache(cache_dir, key, entry)
            return entry

        failed = (_entry_from_cached(connection, prior, stale=True, error=error) if prior is not None
                  else _empty_loading_entry(connection, error=error))
        return {**failed, "error_kind": kind or "other",
                "backoff_until": backoff_until}

    worker_count = max(1, min(len(connections), MAX_SOURCE_CONCURRENCY))
    with ThreadPoolExecutor(max_workers=worker_count) as pool:
        entries = list(pool.map(build_source_entry, connections))

    sources = []
    sessions_by_owner = {}
    for connection, entry in zip(connections, entries):
        sources.append(
            {
                "id": connection["id"],
                "label": connection.get("label", connection["id"]),
                "kind": connection.get("kind", "local"),
                "reachable": entry["reachable"],
                "stale": entry["stale"],
                "fetched_at": entry.get("fetched_at"),
                "profiles": sorted(entry["profiles"].keys()),
                "session_count": sum(p.get("total_matching", 0) for p in entry["profiles"].values()),
                "has_more": any(p.get("has_more", False) for p in entry["profiles"].values()),
                "error": entry["error"],
                "warnings": _projects_warnings(entry["profiles"]),
                # r12-cost: why the host failed, its auth pause and its Hermes version.
                "error_kind": entry.get("error_kind"),
                "backoff_until": entry.get("backoff_until"),
                "hermes_version": entry.get("hermes_version"),
            }
        )
        for profile_name, pdata in entry["profiles"].items():
            profile_stale = pdata.get("stale", False)
            for row in pdata.get("rows", []):
                owner = (connection["id"], profile_name, row["id"])
                session = dict(row)
                session["connection_id"] = connection["id"]
                session["connection_label"] = connection.get("label", connection["id"])
                session["profile"] = profile_name
                session["stale"] = profile_stale
                sessions_by_owner[owner] = session

    sessions = list(sessions_by_owner.values())
    # After caching: the cache holds rows with only their internal refs, so
    # Mattermost content (root_title) never reaches disk. A cached response
    # is enriched without root_title and its Mattermost data marked stale.
    mm_status = mm_sync.enrich_sessions(sessions, config.get("mm_sync_dbs") or [],
                                        include_root_title=not cached, force_stale=cached)
    sessions.sort(key=lambda s: (not s["pinned"], -(s["last_active"] or 0)))

    total_matching = sum(s["session_count"] for s in sources)
    has_more = any(s["has_more"] for s in sources)

    return {
        "ok": True,
        "generated_at": generated_at,
        "view": view,
        "query": query,
        "cached": cached,
        "sources": sources,
        "sessions": sessions,
        "total_matching": total_matching,
        "has_more": has_more,
        "mm_sync": mm_status,
    }


def _projects_warnings(profiles):
    """Per-profile projects.db problems, surfaced without failing the source."""
    return [
        "profile {}: {}".format(name, pdata["projects_warning"])
        for name, pdata in sorted(profiles.items())
        if isinstance(pdata.get("projects_warning"), str)
    ]


def _force_profiles_stale(profiles):
    return {name: {**p, "stale": True} for name, p in profiles.items()}


def _entry_from_profiles(connection, profiles, reachable, stale, error):
    return {"profiles": profiles, "reachable": reachable, "stale": stale, "error": error}


def _entry_from_cached(connection, data, stale, error=None):
    profiles = data.get("profiles", {})
    if stale:
        # A fresh fetch attempt just failed for the WHOLE connection: every
        # profile under it is now stale, regardless of what it was marked
        # when it was written (a sibling's partial failure back then may
        # have left some profiles' flags at False).
        profiles = _force_profiles_stale(profiles)
    return {
        "profiles": profiles,
        "reachable": data.get("reachable", False) and not stale,
        "stale": stale,
        "fetched_at": data.get("fetched_at"),
        "error": error if error is not None else data.get("error"),
        "hermes_version": data.get("hermes_version"),
    }


def _empty_loading_entry(connection, error=None):
    return {"profiles": {}, "reachable": False, "stale": False, "fetched_at": None, "error": error}

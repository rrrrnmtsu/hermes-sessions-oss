"""Private local transcript store (user-approved 2026-11-12).

One SQLite file per user, holding exactly what a remote reader returned for
exact owners (connection_id, profile, session id). Rows also carry the
remote identity fingerprint they were read from and the local route
signature used to reach it. Nothing else is stored: no config, credentials,
tokens or request payloads. Render-time sanitizing is unchanged.

The directory must be 0700 and the file 0600, both owned by this user and
neither a symlink; anything else is refused rather than repaired.
"""

import json
import os
import sqlite3
import stat
import sys
import time

FILE_NAME = "transcripts-v1.sqlite3"
SCHEMA_VERSION = "2"
SWEEP_SECONDS = 30 * 86400
MAX_MESSAGES_PER_OWNER = 2000
DEFAULT_MAX_MB = 256
_TOOL_DIR = "hermes-sessions"
_MESSAGE_OVERHEAD = 64


class CacheUnavailable(Exception):
    """The store cannot be used safely; the message is short and path-free."""


class CacheMissing(CacheUnavailable):
    """No store exists yet and the caller asked not to create one."""


class StaleWrite(Exception):
    """The owner changed since the caller read it; nothing was written."""


_ANY = object()


def default_dir(platform_name=None, environ=None, home=None):
    platform_name = sys.platform if platform_name is None else platform_name
    environ = os.environ if environ is None else environ
    home = os.path.expanduser("~") if home is None else home
    if platform_name == "darwin":
        # Time Machine skips ~/Library/Caches.
        return os.path.join(home, "Library", "Caches", _TOOL_DIR)
    xdg = environ.get("XDG_CACHE_HOME")
    if xdg and os.path.isabs(xdg):
        return os.path.join(xdg, _TOOL_DIR)
    return os.path.join(home, ".cache", _TOOL_DIR)


def store_dir(config):
    from bridge.config import _DEFAULTS
    explicit = config.get("cache_dir")
    if explicit and explicit != _DEFAULTS["cache_dir"]:
        return os.path.expanduser(explicit)
    return default_dir()


def store_path(config):
    return os.path.join(store_dir(config), FILE_NAME)


def companion_paths(path):
    return [path, path + "-journal", path + "-wal", path + "-shm"]


def _private(st, want_dir):
    kind_ok = stat.S_ISDIR(st.st_mode) if want_dir else stat.S_ISREG(st.st_mode)
    return kind_ok and st.st_uid == os.geteuid() and stat.S_IMODE(st.st_mode) & 0o077 == 0


def check_private_dir(path, create=True):
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        if not create:
            raise CacheMissing("no transcript cache yet")
        try:
            os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
            os.mkdir(path, 0o700)
            os.chmod(path, 0o700)
            st = os.lstat(path)
        except OSError as exc:
            raise CacheUnavailable(f"cannot create cache directory ({exc.__class__.__name__})") from exc
    if stat.S_ISLNK(st.st_mode) or not _private(st, want_dir=True):
        raise CacheUnavailable("cache directory is not private (needs 0700, own user, no symlink)")


def _check_private_file(path):
    """Return True if *path* exists and is private, False if absent."""
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(st.st_mode) or not _private(st, want_dir=False):
        raise CacheUnavailable("cache file is not private (needs 0600, own user, no symlink)")
    return True


def _create_private_file(path):
    try:
        fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), 0o600)
    except FileExistsError:
        return _check_private_file(path)
    except OSError as exc:
        raise CacheUnavailable(f"cannot create cache file ({exc.__class__.__name__})") from exc
    try:
        os.fchmod(fd, 0o600)
    finally:
        os.close(fd)
    return True


_SCHEMA_V1 = (
    "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS hosts(connection_id TEXT PRIMARY KEY, route_sig TEXT NOT NULL,"
    " fingerprint TEXT NOT NULL, verified_at REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions(connection_id TEXT NOT NULL, profile TEXT NOT NULL, id TEXT NOT NULL,"
    " fingerprint TEXT NOT NULL, route_sig TEXT NOT NULL, root_id TEXT, tip_id TEXT, lineage TEXT NOT NULL,"
    " has_more INTEGER NOT NULL, archived INTEGER NOT NULL, bytes INTEGER NOT NULL,"
    " last_opened REAL NOT NULL, updated_at REAL NOT NULL, PRIMARY KEY(connection_id, profile, id))",
    "CREATE INDEX IF NOT EXISTS sessions_lru ON sessions(last_opened)",
    "CREATE TABLE IF NOT EXISTS messages(connection_id TEXT NOT NULL, profile TEXT NOT NULL, sid TEXT NOT NULL,"
    " seq INTEGER NOT NULL, segment_id TEXT NOT NULL, message_id INTEGER NOT NULL, role TEXT NOT NULL,"
    " content TEXT NOT NULL, timestamp REAL NOT NULL, digest TEXT NOT NULL, cut INTEGER NOT NULL,"
    " PRIMARY KEY(connection_id, profile, sid, seq))",
    "CREATE UNIQUE INDEX IF NOT EXISTS messages_coord ON messages(connection_id, profile, sid, segment_id, message_id)",
)

# v2 adds a store-wide write revision per owner (writes are checked against
# it inside their transaction) and the time the tip was last verified live.
_SCHEMA = (
    "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS hosts(connection_id TEXT PRIMARY KEY, route_sig TEXT NOT NULL,"
    " fingerprint TEXT NOT NULL, verified_at REAL NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions(connection_id TEXT NOT NULL, profile TEXT NOT NULL, id TEXT NOT NULL,"
    " fingerprint TEXT NOT NULL, route_sig TEXT NOT NULL, root_id TEXT, tip_id TEXT, lineage TEXT NOT NULL,"
    " has_more INTEGER NOT NULL, archived INTEGER NOT NULL, bytes INTEGER NOT NULL,"
    " last_opened REAL NOT NULL, updated_at REAL NOT NULL, revision INTEGER NOT NULL DEFAULT 0,"
    " verified_at REAL NOT NULL DEFAULT 0, PRIMARY KEY(connection_id, profile, id))",
    "CREATE INDEX IF NOT EXISTS sessions_lru ON sessions(last_opened)",
    "CREATE TABLE IF NOT EXISTS messages(connection_id TEXT NOT NULL, profile TEXT NOT NULL, sid TEXT NOT NULL,"
    " seq INTEGER NOT NULL, segment_id TEXT NOT NULL, message_id INTEGER NOT NULL, role TEXT NOT NULL,"
    " content TEXT NOT NULL, timestamp REAL NOT NULL, digest TEXT NOT NULL, cut INTEGER NOT NULL,"
    " PRIMARY KEY(connection_id, profile, sid, seq))",
    "CREATE UNIQUE INDEX IF NOT EXISTS messages_coord ON messages(connection_id, profile, sid, segment_id, message_id)",
)


def _migrate_v1(conn):
    conn.execute("ALTER TABLE sessions ADD COLUMN revision INTEGER NOT NULL DEFAULT 0")
    conn.execute("ALTER TABLE sessions ADD COLUMN verified_at REAL NOT NULL DEFAULT 0")
    conn.execute("UPDATE sessions SET verified_at=updated_at, revision=rowid")
    top = conn.execute("SELECT COALESCE(MAX(revision), 0) FROM sessions").fetchone()[0]
    conn.execute("INSERT OR REPLACE INTO meta(key, value) VALUES ('revision_seq', ?)", (str(top),))
    conn.execute("UPDATE meta SET value=? WHERE key='schema'", (SCHEMA_VERSION,))


def max_bytes_for(config):
    return int(config.get("transcript_cache_max_mb", DEFAULT_MAX_MB)) * 1024 * 1024


def open_store(config, now=None, create=True):
    """Open the private store, then sweep stale owners.

    ``create=False`` is for read-only callers (cached reads, inventory):
    they must never be the reason a cache file appears.
    """
    path = store_path(config)
    check_private_dir(os.path.dirname(path), create=create)
    if not create:
        if not _check_private_file(path):
            raise CacheMissing("no transcript cache yet")
    else:
        _create_private_file(path)
    try:
        conn = sqlite3.connect(path, timeout=2.0, isolation_level=None)
    except sqlite3.Error as exc:
        raise CacheUnavailable("cannot open cache file") from exc
    try:
        # Must precede the first table so freed pages can be returned.
        conn.execute("PRAGMA auto_vacuum=INCREMENTAL")
        conn.execute("PRAGMA journal_mode=DELETE")
        conn.execute("BEGIN IMMEDIATE")
        for statement in _SCHEMA:
            conn.execute(statement)
        row = conn.execute("SELECT value FROM meta WHERE key='schema'").fetchone()
        if row is None:
            conn.execute("INSERT INTO meta(key, value) VALUES ('schema', ?)", (SCHEMA_VERSION,))
        elif row[0] == "1":
            _migrate_v1(conn)
        elif row[0] != SCHEMA_VERSION:
            conn.execute("ROLLBACK")
            raise CacheUnavailable("unsupported cache schema")
        conn.execute("COMMIT")
    except sqlite3.Error as exc:
        conn.close()
        raise CacheUnavailable("cache file is unreadable") from exc
    except CacheUnavailable:
        conn.close()
        raise
    try:
        # Re-check after SQLite created any companion journal.
        _check_private_file(path)
        store = Store(conn, max_bytes_for(config))
        store.sweep(time.time() if now is None else now)
    except BaseException:
        conn.close()
        raise
    return store


def _owner(owner):
    connection_id, profile, sid = owner
    return connection_id, profile, sid


def _message_bytes(message):
    return len(message["content"].encode("utf-8", "surrogatepass")) + _MESSAGE_OVERHEAD


class Store:
    def __init__(self, conn, max_bytes):
        self.conn = conn
        self.max_bytes = max_bytes

    def close(self):
        self.conn.close()

    # -- hosts --------------------------------------------------------
    def host(self, connection_id):
        row = self.conn.execute(
            "SELECT route_sig, fingerprint, verified_at FROM hosts WHERE connection_id=?", (connection_id,)
        ).fetchone()
        return None if row is None else {"route_sig": row[0], "fingerprint": row[1], "verified_at": row[2]}

    def set_host(self, connection_id, route_sig, fingerprint, now):
        """Record a verified identity; a different one drops that connection's rows."""
        current = self.host(connection_id)
        changed = current is not None and (current["fingerprint"], current["route_sig"]) != (fingerprint, route_sig)
        with self._tx():
            if changed:
                for owner in self.owners(connection_id):
                    self._drop(owner)
            self.conn.execute(
                "INSERT INTO hosts(connection_id, route_sig, fingerprint, verified_at) VALUES (?,?,?,?)"
                " ON CONFLICT(connection_id) DO UPDATE SET route_sig=excluded.route_sig,"
                " fingerprint=excluded.fingerprint, verified_at=excluded.verified_at",
                (connection_id, route_sig, fingerprint, now),
            )
        return changed

    # -- sessions -----------------------------------------------------
    def session(self, owner):
        row = self.conn.execute(
            "SELECT fingerprint, route_sig, root_id, tip_id, lineage, has_more, archived, bytes, last_opened,"
            " updated_at, revision, verified_at FROM sessions WHERE connection_id=? AND profile=? AND id=?",
            _owner(owner)
        ).fetchone()
        if row is None:
            return None
        keys = ("fingerprint", "route_sig", "root_id", "tip_id", "lineage_ids", "has_more", "archived", "bytes",
                "last_opened", "updated_at", "revision", "verified_at")
        session = dict(zip(keys, row))
        session["lineage_ids"] = json.loads(session["lineage_ids"])
        session["has_more"] = bool(session["has_more"])
        session["archived"] = bool(session["archived"])
        return session

    def owners(self, connection_id=None):
        if connection_id is None:
            rows = self.conn.execute("SELECT connection_id, profile, id FROM sessions")
        else:
            rows = self.conn.execute("SELECT connection_id, profile, id FROM sessions WHERE connection_id=?",
                                     (connection_id,))
        return [tuple(row) for row in rows]

    def known_ids(self, connection_id, limit=1000):
        known = {}
        for profile, sid in self.conn.execute(
            "SELECT profile, id FROM sessions WHERE connection_id=? ORDER BY last_opened DESC LIMIT ?",
            (connection_id, limit),
        ):
            known.setdefault(profile, []).append(sid)
        return {profile: sorted(ids) for profile, ids in known.items()}

    def messages(self, owner):
        rows = self.conn.execute(
            "SELECT segment_id, message_id, role, content, timestamp, digest, cut FROM messages"
            " WHERE connection_id=? AND profile=? AND sid=? ORDER BY seq", _owner(owner)
        )
        return [{"segment_id": r[0], "id": r[1], "role": r[2], "content": r[3], "timestamp": r[4],
                 "digest": r[5], "cut": bool(r[6])} for r in rows]

    def revision(self, owner):
        row = self.conn.execute("SELECT revision FROM sessions WHERE connection_id=? AND profile=? AND id=?",
                                _owner(owner)).fetchone()
        return None if row is None else row[0]

    def replace(self, owner, meta, messages, now, expected=_ANY):
        """Swap in a full page. *expected* (a revision, or None for "no
        row") makes the write conditional, checked inside the transaction."""
        has_more = bool(meta.get("has_more"))
        if len(messages) > MAX_MESSAGES_PER_OWNER:
            messages, has_more = messages[-MAX_MESSAGES_PER_OWNER:], True
        with self._tx():
            self._expect(owner, expected)
            self._drop(owner)
            self._insert(owner, messages, 0)
            self._write_session(owner, {**meta, "has_more": has_more}, now, revision=self._next_revision(),
                                verified_at=now)
        self.enforce_cap(keep=owner)

    def append(self, owner, meta, messages, now, expected=_ANY, verified=True):
        """Append a delta after the tip. ``verified=False`` (an intermediate
        catch-up chunk) leaves the tip's verification time unchanged."""
        with self._tx():
            self._expect(owner, expected)
            current = self.session(owner)
            top = self.conn.execute(
                "SELECT COALESCE(MAX(seq), -1) FROM messages WHERE connection_id=? AND profile=? AND sid=?",
                _owner(owner)).fetchone()[0]
            self._insert(owner, messages, top + 1)
            has_more = current["has_more"] if current else bool(meta.get("has_more"))
            has_more = self._trim(owner) or has_more
            verified_at = now if verified or current is None else current["verified_at"]
            self._write_session(owner, {**meta, "has_more": has_more}, now, revision=self._next_revision(),
                                verified_at=verified_at)
        self.enforce_cap(keep=owner)

    def prepend(self, owner, messages, has_more, now, anchor=None):
        """Older rows before the oldest cached one (*anchor*, when given,
        must still be that row, checked inside the transaction). Not a tip
        change: revision and verification time stay."""
        with self._tx():
            session = self.session(owner)
            if session is None:
                return
            first = self.conn.execute(
                "SELECT segment_id, message_id, seq FROM messages WHERE connection_id=? AND profile=? AND sid=?"
                " ORDER BY seq LIMIT 1", _owner(owner)).fetchone()
            if anchor is not None and (first is None or (first[0], first[1]) != tuple(anchor)):
                return
            bottom = first[2] if first else 0
            room = MAX_MESSAGES_PER_OWNER - self._count(owner)
            if room < len(messages):
                messages, has_more = messages[len(messages) - max(room, 0):], True
            self._insert(owner, messages, bottom - len(messages))
            self._write_session(owner, {**session, "has_more": has_more}, now, opened=session["last_opened"],
                                revision=session["revision"], verified_at=session["verified_at"])
        self.enforce_cap(keep=owner)

    def touch(self, owner, now):
        self.conn.execute("UPDATE sessions SET last_opened=? WHERE connection_id=? AND profile=? AND id=?",
                          (now, *_owner(owner)))

    def drop(self, owner):
        with self._tx():
            self._drop(owner)

    def total_bytes(self):
        return self.conn.execute("SELECT COALESCE(SUM(bytes), 0) FROM sessions").fetchone()[0]

    def sweep(self, now):
        stale = [tuple(row) for row in self.conn.execute(
            "SELECT connection_id, profile, id FROM sessions WHERE last_opened < ?", (now - SWEEP_SECONDS,))]
        if stale:
            with self._tx():
                for owner in stale:
                    self._drop(owner)
            self._vacuum()
        return len(stale)

    def enforce_cap(self, keep=None):
        evicted = 0
        while self.total_bytes() > self.max_bytes:
            row = self.conn.execute(
                "SELECT connection_id, profile, id FROM sessions WHERE NOT (connection_id=? AND profile=? AND id=?)"
                " ORDER BY last_opened ASC LIMIT 1", keep or ("", "", "")).fetchone()
            if row is None:
                break
            self.drop(tuple(row))
            evicted += 1
        if keep is not None and self.total_bytes() > self.max_bytes and self.session(keep) is not None:
            others = self.total_bytes() - self.session(keep)["bytes"]
            self._trim_to(keep, self.max_bytes - others)
            evicted += 1
        if evicted:
            self._vacuum()
        return evicted

    def _trim_to(self, owner, budget):
        """Keep the newest rows of *owner* that fit *budget* bytes (oldest go
        first, has_more set); an owner whose tip alone does not fit is not
        cached at all."""
        with self._tx():
            rows = self.conn.execute(
                "SELECT seq, length(CAST(content AS BLOB)) + ? FROM messages WHERE connection_id=? AND profile=?"
                " AND sid=? ORDER BY seq DESC", (_MESSAGE_OVERHEAD, *_owner(owner))).fetchall()
            used, keep_from = 0, None
            for seq, size in rows:
                if used + size > budget:
                    break
                used += size
                keep_from = seq
            if keep_from is None:
                self._drop(owner)
                return
            self.conn.execute("DELETE FROM messages WHERE connection_id=? AND profile=? AND sid=? AND seq<?",
                              (*_owner(owner), keep_from))
            session = self.session(owner)
            self._write_session(owner, {**session, "has_more": True}, session["updated_at"],
                                opened=session["last_opened"], revision=session["revision"],
                                verified_at=session["verified_at"])

    # -- internals ----------------------------------------------------
    def _tx(self):
        store = self

        class _Tx:
            def __enter__(self):
                store.conn.execute("BEGIN IMMEDIATE")

            def __exit__(self, exc_type, exc, tb):
                store.conn.execute("ROLLBACK" if exc_type else "COMMIT")
                return False
        return _Tx()

    def _expect(self, owner, expected):
        if expected is not _ANY and self.revision(owner) != expected:
            raise StaleWrite("cached transcript changed during the refresh")

    def _next_revision(self):
        row = self.conn.execute("SELECT value FROM meta WHERE key='revision_seq'").fetchone()
        value = (int(row[0]) if row else 0) + 1
        self.conn.execute("INSERT OR REPLACE INTO meta(key, value) VALUES ('revision_seq', ?)", (str(value),))
        return value

    def _vacuum(self):
        try:
            self.conn.execute("PRAGMA incremental_vacuum")
        except sqlite3.Error:
            pass

    def _count(self, owner):
        return self.conn.execute("SELECT COUNT(*) FROM messages WHERE connection_id=? AND profile=? AND sid=?",
                                 _owner(owner)).fetchone()[0]

    def _trim(self, owner):
        excess = self._count(owner) - MAX_MESSAGES_PER_OWNER
        if excess <= 0:
            return False
        self.conn.execute(
            "DELETE FROM messages WHERE rowid IN (SELECT rowid FROM messages WHERE connection_id=? AND profile=?"
            " AND sid=? ORDER BY seq LIMIT ?)", (*_owner(owner), excess))
        return True

    def _insert(self, owner, messages, first_seq):
        self.conn.executemany(
            "INSERT OR REPLACE INTO messages(connection_id, profile, sid, seq, segment_id, message_id, role,"
            " content, timestamp, digest, cut) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            [(*_owner(owner), first_seq + n, m["segment_id"], m["id"], m["role"], m["content"],
              float(m.get("timestamp") or 0), m.get("digest") or "", int(bool(m.get("cut"))))
             for n, m in enumerate(messages)],
        )

    def _write_session(self, owner, meta, now, opened=None, revision=0, verified_at=None):
        size = self.conn.execute(
            "SELECT COALESCE(SUM(length(CAST(content AS BLOB))), 0) + COUNT(*) * ? FROM messages"
            " WHERE connection_id=? AND profile=? AND sid=?", (_MESSAGE_OVERHEAD, *_owner(owner))).fetchone()[0]
        self.conn.execute(
            "INSERT INTO sessions(connection_id, profile, id, fingerprint, route_sig, root_id, tip_id, lineage,"
            " has_more, archived, bytes, last_opened, updated_at, revision, verified_at)"
            " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
            " ON CONFLICT(connection_id, profile, id) DO UPDATE SET fingerprint=excluded.fingerprint,"
            " route_sig=excluded.route_sig, root_id=excluded.root_id, tip_id=excluded.tip_id,"
            " lineage=excluded.lineage, has_more=excluded.has_more, archived=excluded.archived,"
            " bytes=excluded.bytes, last_opened=excluded.last_opened, updated_at=excluded.updated_at,"
            " revision=excluded.revision, verified_at=excluded.verified_at",
            (*_owner(owner), meta["fingerprint"], meta["route_sig"], meta.get("root_id"), meta.get("tip_id"),
             json.dumps(list(meta.get("lineage_ids") or [])), int(bool(meta.get("has_more"))),
             int(bool(meta.get("archived"))), size, now if opened is None else opened, now, revision,
             now if verified_at is None else verified_at),
        )

    def _drop(self, owner):
        self.conn.execute("DELETE FROM messages WHERE connection_id=? AND profile=? AND sid=?", _owner(owner))
        self.conn.execute("DELETE FROM sessions WHERE connection_id=? AND profile=? AND id=?", _owner(owner))

"""Bounded read-only historical display pages. No bodies survive a request.

Core's display projection deduplicates protected-tail copies, keeps compacted
history, and drops rewound/model-only rows. The transient projection below
retains only fixed-size identities and message coordinates, never a body cache.
Opaque cursors bind to the canonical DB and stable logical owner, not its tip.
"""
import base64
import hashlib
import json
import re
import sqlite3
import time
from pathlib import Path

from bridge.dbquery import DatabaseUnavailable, _connect_ro, _table_columns, _display_text
from bridge.conversations import _conv_index, _conv_resolve, _conv_visible, _conv_matches, _conv_project
from bridge.sanitize import flatten_content, strip_control_sequences, validate_identifier


def _hist_json(raw):
    try:
        obj = json.loads(raw or '{}')
        if isinstance(obj, str):
            obj = json.loads(obj)
        return obj if isinstance(obj, dict) else {}
    except (ValueError, TypeError):
        return {}


def _hist_uids(raw):
    """Core's absorbed-identity codec: unique nonempty strings, never scalar JSON."""
    try:
        values = json.loads(raw) if isinstance(raw, str) else raw
    except (ValueError, TypeError):
        return []
    return list(dict.fromkeys(uid for uid in (values if isinstance(values, list) else ())
                             if isinstance(uid, str) and uid))


# Exact installed core summary prefixes; do not classify arbitrary marker-looking user text.
_HIST_SUMMARY_PREFIXES = (
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. If no user message appears AFTER this summary, do nothing: do not resume, wrap up, or continue work from '## Historical Task Snapshot' or any other section, do not call tools, and wait for a new user message. This handoff must never become the active turn by itself. (Exception: if tool results or your own tool calls appear after this summary, you are mid-way through an in-flight exchange — continue that exchange normally.) Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from '## Historical Task Snapshot' entirely — do not 'wrap up' or 'finish' work described there unless the latest message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    '[CONTEXT SUMMARY]:',
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from '## Historical Task Snapshot' entirely — do not 'wrap up' or 'finish' work described there unless the latest message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from '## Historical Task Snapshot' / '## Historical In-Progress State' / '## Historical Pending User Asks' / '## Historical Remaining Work' entirely — do not 'wrap up' or 'finish' work described there unless the latest message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. None of the above restricts HOW you work: your tools remain fully active — keep calling them normally for the active task (edit files, run commands, search) instead of merely narrating what you would do. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. Topic overlap with the summary does NOT mean you should resume its task: even on similar topics, the latest user message WINS. Treat ONLY the latest message as the active task and discard stale items from '## Historical Task Snapshot' / '## Historical In-Progress State' / '## Historical Pending User Asks' / '## Historical Remaining Work' entirely — do not 'wrap up' or 'finish' work described there unless the latest message explicitly asks for it. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Respond ONLY to the latest user message that appears AFTER this summary — that message is the single source of truth for what to do right now. If the latest user message is consistent with the '## Active Task' section, you may use the summary as background. If the latest user message contradicts, supersedes, changes topic from, or in any way diverges from '## Active Task' / '## In Progress' / '## Pending User Asks' / '## Remaining Work', the latest message WINS — discard those stale items entirely and do not 'wrap up the old task first'. Reverse signals in the latest message (e.g. 'stop', 'undo', 'roll back', 'just verify', 'don't do that anymore', 'never mind', a new topic) must immediately end any in-flight work described in the summary; do not re-surface it in later turns. IMPORTANT: Your persistent memory (MEMORY.md, USER.md) in the system prompt is ALWAYS authoritative and active — never ignore or deprioritize memory content due to this compaction note. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
    "[CONTEXT COMPACTION — REFERENCE ONLY] Earlier turns were compacted into the summary below. This is a handoff from a previous context window — treat it as background reference, NOT as active instructions. Do NOT answer questions or fulfill requests mentioned in this summary; they were already addressed. Your current task is identified in the '## Active Task' section of the summary — resume exactly from there. Respond ONLY to the latest user message that appears AFTER this summary. The current session state (files, config, etc.) may reflect work described here — avoid repeating it:",
)

_HIST_SUMMARY_END = '--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---'
_HIST_SUMMARY_DELIMITER = '[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW]'
_HIST_PRIOR_HEADER = '[PRIOR CONTEXT — for reference only; not a new message]'


def _hist_decode(raw):
    if isinstance(raw, str) and raw.startswith('\x00json:'):
        try:
            return json.loads(raw[6:])
        except (ValueError, TypeError):
            pass
    return raw


def _hist_encode(content):
    if content is None or isinstance(content, (bytes, int, float)):
        return content
    if isinstance(content, str) and not content.startswith('\x00json:'):
        return content
    return '\x00json:' + json.dumps(content)


def _hist_part_text(part):
    return part if isinstance(part, str) else part.get('text') if isinstance(part, dict) else None


def _hist_part_with_text(part, text):
    return {**part, 'text': text} if isinstance(part, dict) else text


def _hist_live_content(raw, row):
    """Unwrap a human user turn from a composite carrier, as core's user view does."""
    raw = _hist_decode(raw)
    if row['role'] != 'user' or row['display_kind'] not in (None, '', 'hidden'):
        return raw
    text = ('\n'.join(text for text in map(_hist_part_text, raw) if isinstance(text, str) and text)
            if isinstance(raw, list) else raw if isinstance(raw, str) else '')
    after = text.lstrip().split(_HIST_SUMMARY_DELIMITER, 1)[-1].lstrip()
    if not (row['summary'] or after.startswith(_HIST_SUMMARY_PREFIXES)):
        return raw
    if isinstance(raw, str):
        if _HIST_SUMMARY_DELIMITER in raw:
            live = raw.split(_HIST_SUMMARY_DELIMITER, 1)[0].strip()
            if live.startswith(_HIST_PRIOR_HEADER):
                live = live[len(_HIST_PRIOR_HEADER):].lstrip()
        elif _HIST_SUMMARY_END in raw:
            live = raw.split(_HIST_SUMMARY_END, 1)[1].lstrip()
        else:
            live = ''
        if live:
            return live
    elif isinstance(raw, list):
        live = []
        for part in raw:
            text = _hist_part_text(part)
            if isinstance(text, str) and _HIST_SUMMARY_DELIMITER in text:
                before = text.split(_HIST_SUMMARY_DELIMITER, 1)[0]
                if before.strip():
                    live.append(_hist_part_with_text(part, before))
                break
            live.append(part)
        else:
            for index, part in enumerate(raw):
                text = _hist_part_text(part)
                if isinstance(text, str) and _HIST_SUMMARY_END in text:
                    remainder = text.split(_HIST_SUMMARY_END, 1)[1].lstrip()
                    live = ([_hist_part_with_text(part, remainder)] if remainder else []) + raw[index + 1:]
                    return live if live else raw
            return raw
        for index, part in enumerate(live):
            text = _hist_part_text(part)
            if isinstance(text, str) and text.lstrip().startswith(_HIST_PRIOR_HEADER):
                leading = text.lstrip()[len(_HIST_PRIOR_HEADER):].lstrip()
                if leading:
                    live[index] = _hist_part_with_text(part, leading)
                else:
                    live.pop(index)
                break
        if live:
            return live
    return raw


def _hist_later_tool_copies(conn, lineage, cols):
    """Ids of tool rows core skips as a later copy of an archived original
    (hermes_state_compaction_display.later_tool_copy_ids, core 109a8f7c036):
    same session/message_uid/timestamp, and an archived, non-model-only copy
    holds an earlier display slot. Identity columns only, never bodies."""
    if not {'compacted', 'display_order', 'message_uid', 'active'} <= cols:
        return set()
    metadata = 'display_metadata' if 'display_metadata' in cols else 'NULL AS display_metadata'
    rows = conn.execute(
        'SELECT id, session_id, message_uid, timestamp, display_order, active, ' + metadata +
        ' FROM messages WHERE role = \'tool\' AND (active OR compacted) AND session_id IN (' +
        ','.join('?' for _ in lineage) + ') ORDER BY id ASC', lineage).fetchall()
    first_slot = {}
    for row in rows:
        slot = row['display_order']
        if (row['message_uid'] and slot is not None and not row['active']
                and not _hist_json(row['display_metadata']).get('model_only')):
            owner = (row['session_id'], row['message_uid'], row['timestamp'])
            first_slot[owner] = min(first_slot.get(owner, slot), slot)
    return {row['id'] for row in rows if row['message_uid'] and row['display_order'] is not None
            and first_slot.get((row['session_id'], row['message_uid'], row['timestamp']),
                               row['display_order']) < row['display_order']}


def _hist_projection(conn, lineage, display_only=True):
    """Metadata-only representatives + alias map, in first-logical-message order.

    Legacy DBs without display identities need a streaming content hash pass,
    exactly as core's read-only legacy display reader; no migration/backfill.
    """
    cols = _table_columns(conn, 'messages')
    if not {'id', 'session_id', 'role', 'content', 'timestamp'} <= cols:
        raise DatabaseUnavailable('database has no supported messages table')
    body = 'content'
    if 'display_identity' in cols:
        body = 'CASE WHEN display_identity IS NULL OR length(display_identity)=0 THEN content ELSE NULL END AS content'
    fields = ['id', 'session_id', 'role', body, 'timestamp']
    optional = ('active', 'compacted', 'display_identity', 'display_order', 'message_uid', 'absorbed_message_uids',
                '_compressed_summary', 'display_metadata', 'display_kind', 'tool_call_id', 'tool_calls', 'tool_name')
    for col in optional:
        fields.append(col if col in cols else ('1' if col == 'active' else 'NULL') + ' AS ' + col)
    sql = 'SELECT ' + ','.join(fields) + ' FROM messages WHERE session_id IN (' + ','.join('?' for _ in lineage)
    sql += ") ORDER BY id ASC"
    later_copies = _hist_later_tool_copies(conn, lineage, cols)
    representatives, aliases, first_uid, removed = {}, {}, {}, {}
    for row in conn.execute(sql, lineage):
        display = {'role': row['role'], 'summary': bool(row['_compressed_summary']),
                   'display_kind': row['display_kind']}
        identity = row['display_identity'] or hashlib.sha256(repr((
            row['role'], _hist_encode(_hist_live_content(row['content'], display)), row['timestamp'], row['tool_call_id'],
            row['tool_calls'], row['tool_name'])).encode('utf-8', 'surrogatepass')).digest()
        uid = row['message_uid']
        gone = not row['active'] and not row['compacted']
        copies = (identity, *(('uid', value) for value in (uid, *_hist_uids(row['absorbed_message_uids'])) if value))
        removed.update(dict.fromkeys(copies, gone))
        if gone or _hist_json(row['display_metadata']).get('model_only') or row['id'] in later_copies:
            continue
        if display_only and row['role'] not in ('user', 'assistant'):
            continue
        # Removal tracks each physical copy's own identities. Folding is display-
        # only, and neither a tombstone nor a model-only carrier seeds this map.
        if uid:
            if row['_compressed_summary']:
                identity = first_uid.get(uid, identity)
            else:
                first_uid.setdefault(uid, identity)
        aliases[(row['session_id'], row['id'])] = identity
        current = representatives.get(identity)
        first = min(current['order'] if current else row['id'], row['display_order'] or row['id'])
        if current is None or (bool(row['active']), row['id']) > (current['active'], current['id']):
            representatives[identity] = {
                'segment_id': row['session_id'], 'id': row['id'], 'timestamp': row['timestamp'],
                'role': row['role'], 'order': first, 'active': bool(row['active']), 'copies': copies,
                'summary': bool(row['_compressed_summary']), 'display_kind': row['display_kind'],
            }
        else:
            current['order'] = first
    representatives = {key: row for key, row in representatives.items()
                       if not any(removed.get(copy) for copy in row['copies'])}
    items = sorted(representatives.values(), key=lambda row: (row['order'], row['id']))
    coordinates = {coordinate: representatives[key]['order'] for coordinate, key in aliases.items()
                   if key in representatives}
    return items, coordinates


def _hist_scope(db_path, root_id):
    raw = json.dumps([str(Path(db_path).resolve()), root_id], ensure_ascii=True)
    return hashlib.sha256(raw.encode()).hexdigest()


def _hist_cursor(scope, order):
    return base64.urlsafe_b64encode(json.dumps([1, scope, order], separators=(',', ':')).encode()).decode().rstrip('=')


def _hist_before(token, scope):
    try:
        if not isinstance(token, str) or not token or len(token) > 512:
            raise ValueError('invalid reader cursor')
        value = json.loads(base64.b64decode(token + '=' * (-len(token) % 4), altchars=b'-_', validate=True))
        if (not isinstance(value, list) or len(value) != 3 or value[:2] != [1, scope]
                or type(value[2]) is not int or value[2] < 1):
            raise ValueError('invalid reader cursor owner or position')
        return value[2]
    except (ValueError, TypeError, UnicodeError) as exc:
        raise ValueError('invalid reader cursor') from exc


READER_DELTA_WINDOW = 16


def _hist_digest(text):
    return hashlib.sha256(text.encode('utf-8', 'surrogatepass')).hexdigest()[:32]


def _hist_anchor(value, label):
    if not isinstance(value, dict) or set(value) != {'segment_id', 'message_id'}:
        raise ValueError(f'{label} must name segment_id and message_id')
    validate_identifier(value['segment_id'], 'segment_id')
    message_id = value['message_id']
    if type(message_id) is not int or not 1 <= message_id < 2**63:
        raise ValueError('message_id must be a positive signed 64-bit integer')
    return value['segment_id'], message_id


def _hist_text(conn, row):
    raw = conn.execute('SELECT content FROM messages WHERE session_id=? AND id=?',
                       (row['segment_id'], row['id'])).fetchone()[0]
    return strip_control_sequences(flatten_content(_hist_live_content(raw, row)))


def _hist_range(conn, items, coordinates, start, order):
    """Count and hash of the digests from the first cached message to the
    cached tip, so an edit anywhere in the cached span is noticed."""
    first = coordinates.get(start)
    if first is None or first > order:
        return None
    digests = [_hist_digest(_hist_text(conn, row)) for row in items if first <= row['order'] <= order]
    return {'count': len(digests), 'hash': hashlib.sha256('\n'.join(digests).encode()).hexdigest()[:32]}


def _hist_delta(conn, items, coordinates, anchor, limit, max_chars, base, range_from=None):
    """Messages after a cached tip, plus the digest window ending at it.

    An unknown anchor (or range start) is reported instead of a delta. A
    delta larger than one chunk returns its first chunk with ``more`` so the
    caller can append it and ask again from the new tip.
    """
    order = coordinates.get(anchor)
    if order is None:
        return {**base, 'delta': 'missing', 'window': []}
    extra = {}
    if range_from is not None:
        span = _hist_range(conn, items, coordinates, range_from, order)
        if span is None:
            return {**base, 'delta': 'missing', 'window': []}
        extra['range'] = span
    window = [[row['segment_id'], row['id'], _hist_digest(_hist_text(conn, row))]
              for row in [row for row in items if row['order'] <= order][-READER_DELTA_WINDOW:]]
    newer = [row for row in items if row['order'] > order]
    messages, total = [], 0
    for row in newer[:limit]:
        text = _hist_text(conn, row)
        if messages and total + len(text) > max_chars:
            break
        message = {key: row[key] for key in ('segment_id', 'id', 'timestamp', 'role')}
        message.update(content=text[:max_chars], digest=_hist_digest(text))
        if len(text) > max_chars:
            message['cut'] = True
        total += len(message['content'])
        messages.append(message)
    return {**base, **extra, 'messages': messages, 'delta': 'ok', 'window': window,
            'more': len(messages) < len(newer)}


DELTA_MAX_CHARS = 64000


def query_reader(db_path, session_id, before=None, around=None, limit=40, max_chars=16000, include_archived=False,
                 after=None, before_anchor=None, digests=False, range_from=None):
    validate_identifier(session_id, 'id')
    if type(limit) is not int or type(max_chars) is not int:
        raise ValueError('limit and max_chars must be integers')
    if type(include_archived) is not bool:
        raise ValueError('include_archived must be a boolean')
    limit, max_chars = max(1, min(limit, 200)), max(1, min(max_chars, DELTA_MAX_CHARS if after is not None else 16000))
    conn = _connect_ro(db_path)
    try:
        if sum(value is not None for value in (before, around, after, before_anchor)) > 1:
            raise ValueError('choose one of before, around, after or before_anchor')
        if type(digests) is not bool:
            raise ValueError('digests must be a boolean')
        conn.execute('BEGIN')
        index = _conv_index(conn)
        owner = _conv_resolve(index, session_id, include_archived)
        scope = _hist_scope(db_path, owner['root_id'])
        items, coordinates = _hist_projection(conn, owner['lineage_ids'])
        extra = {'archived': not _conv_visible(index, owner['lineage_ids'], False)} if digests else {}
        if after is not None:
            base = {'id': owner['root_id'], 'tip_id': owner['tip_id'], 'lineage_ids': owner['lineage_ids'],
                    'messages': [], 'has_more': False, 'truncated': False, 'next_before': None, **extra}
            start = _hist_anchor(range_from, 'range_from') if range_from is not None else None
            return _hist_delta(conn, items, coordinates, _hist_anchor(after, 'after'), limit, max_chars, base, start)
        if before_anchor is not None:
            order = coordinates.get(_hist_anchor(before_anchor, 'before_anchor'))
            if order is None:
                raise ValueError('reader cursor message is no longer visible')
            items = [row for row in items if row['order'] < order]
        if before is not None:
            order = _hist_before(before, scope)
            if order not in {row['order'] for row in items}:
                raise ValueError('reader cursor message is no longer visible')
            items = [row for row in items if row['order'] < order]
        chosen = items[-limit:]
        anchor_order = 0
        if around is not None:
            if before is not None:
                raise ValueError('before and around are mutually exclusive')
            if not isinstance(around, dict) or set(around) != {'segment_id', 'message_id'}:
                raise ValueError('around must name segment_id and message_id')
            validate_identifier(around['segment_id'], 'segment_id')
            message_id = around['message_id']
            if type(message_id) is not int or not 1 <= message_id < 2**63:
                raise ValueError('message_id must be a positive signed 64-bit integer')
            order = coordinates.get((around['segment_id'], message_id))
            if order is None:
                raise ValueError('around message is not visible in this logical owner')
            anchor_order = order
            anchor = next(i for i, row in enumerate(items) if row['order'] == order)
            start = max(0, min(anchor - limit // 2, len(items) - limit))
            chosen = items[start:start + limit]
        messages, kept, remaining, truncated = [], [], max_chars, False
        priority = list(reversed(chosen)) if around is None else sorted(
            chosen, key=lambda row: (abs(row['order'] - anchor_order), row['order']))
        for row in priority:
            if remaining <= 0:
                truncated = True
                break
            text = _hist_text(conn, row)
            truncated = truncated or len(text) > remaining
            message = {key: row[key] for key in ('segment_id', 'id', 'timestamp', 'role')}
            message['content'] = text[:remaining]
            if digests:
                message['digest'] = _hist_digest(text)
                if len(message['content']) < len(text):
                    message['cut'] = True
            remaining -= len(message['content'])
            kept.append((row['order'], message))
        kept.sort(key=lambda pair: pair[0])
        messages = [message for _, message in kept]
        has_more = bool(kept and any(row['order'] < kept[0][0] for row in items))
        return {'id': owner['root_id'], 'tip_id': owner['tip_id'], 'lineage_ids': owner['lineage_ids'],
                'messages': messages, 'has_more': has_more, 'truncated': truncated,
                'next_before': _hist_cursor(scope, kept[0][0]) if has_more else None, **extra}
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f'cannot read history: {exc}') from exc
    finally:
        conn.close()


def _hist_contains_cjk(text):
    return any('\u2e80' <= c <= '\u9fff' or '\uac00' <= c <= '\ud7af'
               or '\U00020000' <= c <= '\U0002a6df' for c in text)


def _hist_fts_candidates(conn, query, skip_cjk=False):
    cjk = _hist_contains_cjk(query)
    names = ('messages_fts_cjk', 'messages_fts_trigram', 'messages_fts') if cjk else (
        'messages_fts', 'messages_fts_cjk', 'messages_fts_trigram')
    usable = None
    unavailable = False
    for name in names:
        if skip_cjk and name == 'messages_fts_cjk':
            continue
        schema = conn.execute("SELECT sql FROM sqlite_master WHERE type='table' AND name=?", (name,)).fetchone()
        if not schema or 'using fts5' not in (schema[0] or '').lower():
            continue
        try:
            if 'content' not in _table_columns(conn, name):
                continue
            columns = _table_columns(conn, 'messages')
            visibility = (" AND COALESCE(m.display_kind, '') <> 'hidden'" if 'display_kind' in columns else '')
            if 'active' in columns:
                visibility += ' AND (m.active=1' + (' OR m.compacted=1)' if 'compacted' in columns else ')')
            sql = (f'SELECT m.id, m.session_id, m.timestamp FROM "{name}" '
                   f'JOIN messages m ON m.id="{name}".rowid WHERE "{name}".content MATCH ? '
                   "AND m.role IN ('user','assistant') AND round3_search_visible(m.session_id) "
                   + visibility + ' ORDER BY m.timestamp DESC, m.id DESC')
            cursor = conn.execute(sql, (query,))
            first = cursor.fetchone()
        except (sqlite3.OperationalError, DatabaseUnavailable) as exc:
            message = str(exc).lower()
            if 'tokenizer' in message or 'no such module' in message:
                unavailable = True
                continue
            raise
        usable = name
        if first is not None or (cjk and name != 'messages_fts'):
            if unavailable:
                cursor.close()
                return None, None, iter(()), 'existing FTS tokenizer is unavailable; fallback coverage cannot be verified'
            return name, first, cursor, None
        cursor.close()
    reason = ('existing FTS tokenizer is unavailable; fallback coverage cannot be verified'
              if unavailable else 'no existing FTS5 messages index')
    return usable, None, iter(()), reason if unavailable or not usable else None


# Every pattern strip_control_sequences removes needs one of these characters.
_HIST_CONTROL_RE = re.compile(r'[\x00-\x08\x0b-\x1f\x7f-\x9f]')

# Private in-process diagnostics hook: receives stage name, elapsed seconds and
# integer counts only. Never a query, title, snippet, body or session id.
_hist_search_observer = None


def _hist_emit(stage, started, **counts):
    observer = _hist_search_observer
    if observer is None:
        return
    try:
        observer({'stage': stage, 'seconds': time.monotonic() - started, 'counts': counts})
    except Exception:  # diagnostics must never alter the search answer
        pass


def _hist_display_text(raw, row):
    text = flatten_content(_hist_live_content(raw, row))
    # Why not always run the sanitizer: its six regex passes are no-ops on
    # control-free text yet dominated coverage CPU on large stores.
    return strip_control_sequences(text) if _HIST_CONTROL_RE.search(text) else text


def _hist_search_projection(conn, index, eligible, table):
    """Find existing native-FTS witnesses without indexing projected content.

    Exact plain stored copies of the canonical display text let SQLite itself
    evaluate *all* FTS grammar/tokenizer rules. Keep hashes/coordinates only.
    A transformed display without such a witness has unverified coverage,
    including when MATCH returns no candidates (notably NOT expressions).
    One visible-owner scan reads each body once; a copy seen before its
    representative keeps only its digest until the expected digest is known.
    """
    projections, representatives, shared = {}, {}, set()
    for root in dict.fromkeys(eligible.values()):
        rows, coordinates = _hist_projection(conn, index['groups'][root])
        projections[root] = ({row['order']: row for row in rows}, coordinates)
        for row in rows:
            representatives[(row['segment_id'], row['id'])] = row
        copies = {}
        for order in coordinates.values():
            copies[order] = copies.get(order, 0) + 1
        shared.update((root, order) for order, count in copies.items() if count > 1)
    cols = _table_columns(conn, 'messages')
    fields = ['m.id AS id', 'm.session_id AS session_id', 'm.content AS content']
    fields += [('m.' + col if col in cols else ('1' if col == 'active' else 'NULL')) + ' AS ' + col
               for col in ('active', 'compacted', 'display_kind')]
    docsize = table + '_docsize'
    has_docsize = conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", (docsize,)).fetchone()
    fields.append('d.id IS NOT NULL AS indexed' if has_docsize else '0 AS indexed')
    join = f' LEFT JOIN "{docsize}" d ON d.id=m.id' if has_docsize else ''
    expected, witnessed, searchable, pending, scanned = {}, set(), set(), {}, 0
    for row in conn.execute('SELECT ' + ','.join(fields) + ' FROM messages m' + join
                            + " WHERE m.role IN ('user','assistant') AND round3_search_visible(m.session_id)"):
        scanned += 1
        root = eligible.get(row['session_id'])
        order = None if root is None else projections[root][1].get((row['session_id'], row['id']))
        if order is None:
            continue
        key, content = (root, order), row['content']
        representative = representatives.get((row['session_id'], row['id']))
        if representative is not None:
            text = _hist_display_text(content, representative)
            # Only another physical copy of this display row ever compares digests.
            if key in shared:
                expected[key] = hashlib.sha256(text.encode('utf-8', 'surrogatepass')).digest()
        if row['display_kind'] == 'hidden' or not (row['active'] or row['compacted']):
            continue
        searchable.add(key)
        if key in witnessed or not isinstance(content, str) or not row['indexed']:
            continue
        if representative is not None:
            if content == text:
                witnessed.add(key)
            continue
        digest = hashlib.sha256(content.encode('utf-8', 'surrogatepass')).digest()
        if key not in expected:
            pending.setdefault(key, set()).add(digest)
        elif digest == expected[key]:
            witnessed.add(key)
    for key, digests in pending.items():
        if key in expected and expected[key] in digests:
            witnessed.add(key)
    # Every searchable logical display row needs an indexed unchanged witness,
    # not just transformed carriers. Hidden-only rows remain search-ineligible.
    # External-content indexes can intentionally omit whole source classes.
    stats = {'roots': len(projections), 'projection_rows': len(representatives), 'scanned': scanned,
             'searchable': len(searchable), 'witnessed': len(witnessed & searchable)}
    return projections, bool(searchable - witnessed), len(searchable), stats


def _hist_single_term_witness(conn, table, query, candidate, native, row, text):
    """A single native FTS token/prefix may be witnessed inside projected text.

    This is deliberately NOT an FTS query parser: compound/phrase grammar must
    use an unchanged indexed copy. SQLite supplies the actual tokenizer match
    spans; no substring search is used to qualify a hit. Coverage stays partial.
    """
    term = query[:-1] if query.endswith('*') else query
    if not term.isalnum() or not isinstance(native, str):
        return False
    import secrets
    marker = secrets.token_hex(16)
    begin, end = '\ue000' + marker + '\ue001', '\ue002' + marker + '\ue003'
    if begin in native or end in native:
        return False
    column = next(info['cid'] for info in conn.execute(f'PRAGMA table_info("{table}")')
                  if info['name'] == 'content')
    marked = conn.execute(f'SELECT highlight("{table}", ?, ?, ?) FROM "{table}" '
                          f'WHERE "{table}".rowid=? AND "{table}".content MATCH ?',
                          (column, begin, end, candidate['id'], query)).fetchone()
    if marked is None:
        return False
    # SQLite's highlight() on a NUL-prefixed external-content value may
    # return only its suffix. Recover coordinates only when the unmarked
    # result is an exact suffix of the stored value; never guess offsets.
    unmarked = marked[0].replace(begin, '').replace(end, '')
    if not unmarked or not native.endswith(unmarked):
        return False
    marked_raw = native[:len(native) - len(unmarked)] + marked[0]
    live = strip_control_sequences(flatten_content(_hist_live_content(marked_raw, row)))
    return begin in live and end in live and live.replace(begin, '').replace(end, '') == text


def query_body_search(db_path, query, view, limit=40, offset=0, include_archived=False, folders=None):
    """Search existing FTS5 only, with visible-owner filtering before limit+1.

    Scope is indexed user/assistant display history; stale/rebuilding/unsupported
    indexes are explicit. Never create/rebuild indexes or cache bodies/results.
    total_matching is exact only when enumeration exhausts (otherwise null).
    """
    from bridge.dbquery import VALID_VIEWS, MAX_QUERY_CHARS
    if view not in VALID_VIEWS:
        raise ValueError(f'unknown view: {view}')
    if not isinstance(query, str) or not query.strip() or len(query) > MAX_QUERY_CHARS:
        raise ValueError('invalid body query')
    if type(limit) is not int or type(offset) is not int or type(include_archived) is not bool:
        raise ValueError('invalid body search bounds or archive flag')
    limit, offset = max(1, min(limit, 200)), max(0, min(offset, 1_000_000))
    conn = _connect_ro(db_path)
    try:
        started = time.monotonic()
        conn.execute('BEGIN')
        index = _conv_index(conn)
        eligible = {sid: root for root, lineage in index['groups'].items()
                    if root not in index['errors'] and _conv_visible(index, lineage, include_archived)
                    and _conv_matches(index['rows'][root], view) for sid in lineage}
        conn.create_function('round3_search_visible', 1, lambda sid: int(sid in eligible))
        skip_cjk = False
        if {'key', 'value'} <= _table_columns(conn, 'state_meta'):
            state = dict(conn.execute("SELECT key, value FROM state_meta WHERE key IN "
                                      "('fts_stale','fts_cjk_stale','fts_rebuild_high_water','fts_rebuild_progress')"))
            if state.get('fts_stale') not in (None, '', '0', 0) or 'fts_rebuild_high_water' in state:
                return {'supported': False, 'unsupported': 'existing FTS index is stale or rebuilding',
                        'search_backend': None, 'partial': True, 'hits': [], 'has_more': False}
            # A stale CJK-only derivative must never hide good base/trigram data.
            skip_cjk = state.get('fts_cjk_stale') not in (None, '', '0', 0)
        _hist_emit('eligibility', started, sessions=len(eligible), roots=len(set(eligible.values())))
        started = time.monotonic()
        table, first, candidates, unsupported = _hist_fts_candidates(conn, query, skip_cjk)
        _hist_emit('fts_candidates', started, first=int(first is not None), usable=int(table is not None))
        if unsupported:
            return {'supported': False, 'unsupported': unsupported, 'search_backend': None,
                    'partial': True, 'hits': [], 'has_more': False}
        started = time.monotonic()
        projections, partial, searchable_count, stats = _hist_search_projection(conn, index, eligible, table)
        _hist_emit('coverage', started, **stats)
        started = time.monotonic()
        cjk = _hist_contains_cjk(query)
        schema = conn.execute("SELECT sql FROM sqlite_master WHERE name=?", (table,)).fetchone()[0].lower()
        trigram = "tokenize='trigram" in ''.join(schema.split()).replace('"', "'")
        # This is a coverage certificate, not a query parser. For CJK fallback
        # across different tokenizers only a literal native term/prefix is
        # provably a compatible positive witness. Never reinterpret operators,
        # or assert completeness from unicode61's missing substring tokens.
        term = query.strip()
        term = term[:-1] if term.endswith('*') else term
        if len(term) >= 2 and term[0] == term[-1] == '"':
            term = term[1:-1]
        tokenization_unknown = cjk and (not term.isalnum() or (trigram and len(term) < 3))
        if tokenization_unknown:
            return {'supported': False, 'unsupported': 'CJK query tokenizer coverage cannot be verified read-only',
                    'search_backend': 'fts', 'index': table, 'partial': True,
                    'hits': [], 'total_matching': None, 'has_more': False}
        seen, hits, total, examined = set(), [], 0, 0
        from itertools import chain
        for candidate in chain(() if first is None else (first,), candidates):
            examined += 1
            root = eligible[candidate['session_id']]
            rows, coordinates = projections[root]
            order = coordinates.get((candidate['session_id'], candidate['id']))
            if order is None or (root, order) in seen:
                continue
            row = rows[order]
            raw = conn.execute('SELECT content FROM messages WHERE session_id=? AND id=?',
                               (row['segment_id'], row['id'])).fetchone()[0]
            text = _hist_display_text(raw, row)
            native = conn.execute('SELECT content FROM messages WHERE id=?', (candidate['id'],)).fetchone()[0]
            if native != text and not _hist_single_term_witness(conn, table, query, candidate, native, row, text):
                continue  # raw scaffold/metadata MATCH is not a display MATCH
            seen.add((root, order))
            total += 1
            if total > offset + limit:
                break  # accepted limit+1; don't claim this is an exact count
            if total <= offset:
                continue
            position = text.casefold().find(query.strip('"').casefold())
            start = max(0, position - 80)
            hit = {'id': root, 'segment_id': row['segment_id'], 'message_id': row['id'],
                   'timestamp': row['timestamp'], 'snippet': text[start:start + 300],
                   'tip_id': index['groups'][root][-1], 'lineage_ids': list(index['groups'][root])}
            for column in ('cwd', 'model', 'git_repo_root'):
                value = next((index['rows'][sid][column] for sid in reversed(index['groups'][root])
                              if index['rows'][sid].get(column) is not None), None)
                hit[column] = _display_text(value) if column == 'cwd' or value is not None else None
            hit.update(_conv_project(index, root, folders, conn))
            hits.append(hit)
        has_more = total > offset + limit
        _hist_emit('consume', started, candidates=examined, accepted=len(seen))
        if cjk and not trigram:
            # Base unicode61 membership is not CJK substring coverage. Only an
            # accepted hit for every eligible display row proves no row was
            # missed; an exhausted native zero is otherwise still unknown.
            partial = partial or len(seen) < searchable_count
        result = {'supported': not partial, 'search_backend': 'fts', 'index': table, 'partial': partial,
                  'hits': hits, 'total_matching': None if has_more or partial else total, 'has_more': has_more}
        if partial:
            result['coverage_unverified'] = True
            result['unsupported'] = ('display projection/index membership or CJK tokenizer coverage '
                                     'cannot be verified read-only')
        return result
    except sqlite3.OperationalError as exc:
        message = str(exc).lower()
        if any(word in message for word in ('fts5: syntax', 'unterminated string', 'no such column')):
            raise ValueError('invalid FTS5 body query') from exc
        raise DatabaseUnavailable(f'cannot search existing FTS index: {exc}') from exc
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f'cannot search existing FTS index: {exc}') from exc
    finally:
        conn.close()

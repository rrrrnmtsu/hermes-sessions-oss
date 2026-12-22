"""Read-only logical ownership, independent of Hermes' migrating SessionDB.

The installed hermes_state_compression.get_compression_lineage classifier gates
an edge on the parent's end_reason='compression'; explicit fork markers bind
to parent_session_id (hermes_state_messages._is_explicit_fork_child_row).
Unlike core's first/preferred-child display walk, ambiguous continuations and
cycles fail closed here: a read must never silently choose an action owner.
Only public metadata is selected, never system_prompt/model credentials.
"""
import json
import math
import sqlite3

from bridge.dbquery import DatabaseUnavailable, _connect_ro, _table_columns, _display_text
from bridge.projects import classify_project_sub, project_message_text
from bridge.sanitize import validate_identifier

_CONV_COLUMNS = (
    'id', 'source', 'title', 'started_at', 'message_count', 'parent_session_id',
    'pinned', 'archived', 'hidden', 'cwd', 'last_activity_at', 'profile_name',
    'end_reason', 'ended_at', 'model_config', 'model', 'git_repo_root', 'git_branch',
    'input_tokens', 'output_tokens', 'actual_cost_usd', 'estimated_cost_usd', 'cost_status',
    'chat_id', 'chat_type', 'thread_id', 'display_name', 'origin_json',
)
# Raw (unsanitized) inputs of the shared project rule; never emitted as row fields.
_CONV_PROJECT_INPUTS = ('source', 'cwd', 'git_repo_root', 'title', 'chat_id', 'chat_type',
                        'thread_id', 'display_name', 'origin_json')
_CONV_MESSAGING = frozenset({'discord', 'telegram', 'slack', 'matrix', 'mattermost',
                           'whatsapp', 'signal', 'imessage', 'line'})
_CONV_NONINTERACTIVE = frozenset({'cron', 'subagent', 'tool', 'batch', 'kanban',
                                'evaluation', 'eval', 'system', 'oneshot'})


def _conv_number(value):
    try:
        value = float(value)
        return value if math.isfinite(value) and value >= 0 else None
    except (TypeError, ValueError, OverflowError):
        return None


def _conv_config(row):
    try:
        cfg = json.loads(row.get('model_config') or '{}')
    except (ValueError, TypeError):
        return {}
    return cfg if isinstance(cfg, dict) else {}


def _conv_fork(row):
    parent = row.get('parent_session_id')
    cfg = _conv_config(row)
    return any(cfg.get(k) == parent if parent else cfg.get(k) is not None
               for k in ('_branched_from', '_delegate_from', '_reset_from'))


def _conv_index(conn):
    present = _table_columns(conn, 'sessions')
    if not present:
        raise DatabaseUnavailable('database has no sessions table')
    columns = ', '.join('"' + col + '"' if col in present else 'NULL AS "' + col + '"'
                        for col in _CONV_COLUMNS)
    rows = {r['id']: dict(r) for r in conn.execute('SELECT ' + columns + ' FROM sessions')}
    children = {}
    parent_of = {}
    for sid, row in rows.items():
        parent = rows.get(row.get('parent_session_id'))
        if (parent and {'end_reason', 'model_config'} <= present
                and parent.get('end_reason') == 'compression' and not _conv_fork(row)
                and row.get('source') != 'tool'
                and (row.get('source') != 'subagent' or parent.get('source') == 'subagent')):
            parent_of[sid] = parent['id']
            children.setdefault(parent['id'], []).append(sid)
    groups, aliases, errors = {}, {}, {}
    for sid in rows:
        if sid in aliases:
            continue
        current, seen = sid, set()
        error = None
        while current in parent_of:
            if current in seen or len(seen) >= 1000:
                error = 'cyclic or overlong compression lineage'
                break
            seen.add(current)
            current = parent_of[current]
        root = current
        chain, seen = [], set()
        while not error:
            if current in seen or len(seen) >= 1000:
                error = 'cyclic or overlong compression lineage'
                break
            seen.add(current)
            chain.append(current)
            candidates = children.get(current, [])
            if len(candidates) > 1:
                error = 'ambiguous compression lineage'
                break
            if not candidates:
                break
            current = candidates[0]
        if error:
            # Keep malformed rows individually discoverable but non-actionable.
            groups[sid] = [sid]
            aliases[sid] = sid
            errors[sid] = error
        else:
            groups[root] = chain
            for segment in chain:
                aliases[segment] = root
    return {'rows': rows, 'groups': groups, 'aliases': aliases, 'errors': errors}


def _conv_visible(index, lineage, include_archived=False):
    return all(not index['rows'][sid].get('hidden') and
               (include_archived or not index['rows'][sid].get('archived')) for sid in lineage)


def _conv_resolve(index, session_id, include_archived=False):
    if session_id not in index['aliases']:
        raise ValueError(f'no such session: {session_id}')
    root = index['aliases'][session_id]
    if root in index['errors']:
        raise ValueError(index['errors'][root])
    lineage = index['groups'][root]
    if not _conv_visible(index, lineage, include_archived):
        raise ValueError('conversation is hidden or archived')
    return {'root_id': root, 'tip_id': lineage[-1], 'lineage_ids': list(lineage)}


def resolve_conversation(db_path, id, include_archived=False):
    """Resolve an exact physical alias to {root_id, tip_id, lineage_ids}.

    Missing, invisible, cyclic and ambiguous ownership raises ValueError.
    include_archived never permits hidden rows. No SessionDB is constructed.
    """
    validate_identifier(id, 'id')
    if type(include_archived) is not bool:
        raise ValueError('include_archived must be a boolean')
    conn = _connect_ro(db_path)
    try:
        conn.execute('BEGIN')
        return _conv_resolve(_conv_index(conn), id, include_archived)
    except sqlite3.Error as exc:
        raise DatabaseUnavailable(f'cannot resolve conversation: {exc}') from exc
    finally:
        conn.close()


def _conv_matches(row, view):
    source = row.get('source') or 'unknown'
    cfg = _conv_config(row)
    parent = row.get('parent_session_id')
    fork = any(cfg.get(k) == parent if parent else cfg.get(k) is not None
               for k in ('_branched_from', '_reset_from'))
    subagent = source in ('subagent', 'tool') or bool(parent and not fork)
    if view == 'all':
        return True
    if view == 'messaging':
        return source in _CONV_MESSAGING
    if view == 'cron':
        return source == 'cron'
    if view == 'subagents':
        return subagent
    return source not in _CONV_MESSAGING | _CONV_NONINTERACTIVE and not subagent


def _conv_message_count(conn, lineage, fallback):
    cols = _table_columns(conn, 'messages')
    if not {'session_id', 'role', 'content', 'timestamp'} <= cols:
        return fallback
    from bridge.history import _hist_projection
    rows, _ = _hist_projection(conn, lineage, display_only=False)
    return len(rows)


def _conv_first_user_message(conn, session_id):
    """First qualifying user message of exactly one physical session, or None.

    Synthetic user rows (notifications, steer, summary carriers, rewound
    turns) are skipped; compacted originals are kept. A column an older
    schema lacks takes its default value.
    """
    cols = _table_columns(conn, 'messages')
    if not {'session_id', 'role', 'content', 'timestamp', 'id'} <= cols:
        return None
    def col(name, default):
        return 'COALESCE(' + name + ', ' + default + ')' if name in cols else default
    where = ("session_id = ? AND role = 'user'"
             + " AND " + col('display_kind', "''") + " = ''"
             + " AND " + col('_compressed_summary', '0') + " = 0"
             + " AND NOT (" + col('active', '1') + " = 0 AND " + col('compacted', '0') + " = 0)")
    row = conn.execute('SELECT content FROM messages WHERE ' + where + ' ORDER BY timestamp, id LIMIT 1',
                       (session_id,)).fetchone()
    return None if row is None else project_message_text(row[0])


def _conv_project(index, root, folders, conn=None):
    """A merged conversation is classified by its tip: each rule input is
    the newest non-null value walking from the tip back towards the root,
    the same values the row displays. Only a nameless Discord thread costs a
    message read, and only of the tip's own rows."""
    rows = [index['rows'][sid] for sid in reversed(index['groups'][root])]
    session = {col: next((r[col] for r in rows if r.get(col) is not None), None)
               for col in _CONV_PROJECT_INPUTS}
    key, label, sub_key, sub_label = classify_project_sub(session, folders or [])
    if key == 'chan:discord:' and conn is not None:
        session['first_user_message'] = _conv_first_user_message(conn, index['groups'][root][-1])
        key, label, sub_key, sub_label = classify_project_sub(session, folders or [])
    return {'project_key': key, 'project_label': label,
            'project_sub_key': sub_key, 'project_sub_label': sub_label}


def _conv_metadata(conn, index, root, folders=None):
    lineage = index['groups'][root]
    rows = [index['rows'][sid] for sid in lineage]
    first = rows[0]
    def latest(col):
        return next((r[col] for r in reversed(rows) if r.get(col) is not None), None)
    times = [_conv_number(r.get('last_activity_at')) or _conv_number(r.get('started_at')) or 0. for r in rows]
    msg_cols = _table_columns(conn, 'messages')
    if {'session_id', 'timestamp'} <= msg_cols:
        msg_time = conn.execute('SELECT MAX(timestamp) FROM messages WHERE session_id IN (' +
                                ','.join('?' for _ in lineage) + ')', lineage).fetchone()[0]
        times.append(_conv_number(msg_time) or 0.)
    counts = sum(int(_conv_number(r.get('message_count')) or 0) for r in rows)
    row = {
        'id': root, 'tip_id': lineage[-1], 'lineage_ids': list(lineage),
        'source': _display_text(first.get('source')) or 'unknown',
        'title': _display_text(latest('title')), 'cwd': _display_text(latest('cwd')),
        'started_at': _conv_number(first.get('started_at')) or 0., 'last_active': max(times),
        'message_count': _conv_message_count(conn, lineage, counts) if len(lineage) > 1 else counts,
        'parent_session_id': first.get('parent_session_id'), 'pinned': bool(first.get('pinned')),
        'archived': any(r.get('archived') for r in rows), 'hidden': any(r.get('hidden') for r in rows),
    }
    for key in ('model', 'git_repo_root', 'git_branch'):
        value = latest(key)
        row[key] = _display_text(value) if value is not None else None
    for key in ('input_tokens', 'output_tokens'):
        values = [_conv_number(r.get(key)) for r in rows]
        row[key] = int(sum(v for v in values if v is not None)) if all(v is not None for v in values) else None
    costs, kinds = [], []
    for segment in rows:
        actual = _conv_number(segment.get('actual_cost_usd'))
        estimate = (_conv_number(segment.get('estimated_cost_usd'))
                    if segment.get('cost_status') != 'unknown' else None)
        costs.append(actual if actual is not None else estimate)
        kinds.append('actual' if actual is not None else 'estimated')
    row['cost_usd'] = sum(c for c in costs if c is not None) if all(c is not None for c in costs) else None
    row['cost_kind'] = (kinds[0] if len(set(kinds)) == 1 else 'mixed') if row['cost_usd'] is not None else None
    row.update(_conv_project(index, root, folders, conn))
    if row['source'] == 'mattermost':
        # Internal: consumed (and removed) by the local inventory's mm-sync
        # step; the raw ids are never emitted as row fields.
        row['_mm_ref'] = {'chat_id': latest('chat_id'), 'thread_id': latest('thread_id')}
    if root in index['errors']:
        row['lineage_error'] = index['errors'][root]
    return row


def _conv_inventory(conn, view, limit, offset, query, restore_id, include_archived=False, folders=None):
    index = _conv_index(conn)
    eligible = []
    for root, lineage in index['groups'].items():
        if not _conv_visible(index, lineage, include_archived) or not _conv_matches(index['rows'][root], view):
            continue
        title = next((index['rows'][sid]['title'] for sid in reversed(lineage)
                      if index['rows'][sid].get('title') is not None), '')
        if query and query.casefold() not in title.casefold():
            continue
        eligible.append(_conv_metadata(conn, index, root, folders))
    eligible.sort(key=lambda r: (not r['pinned'], -r['last_active'], r['id']))
    result = {r['id']: r for r in eligible[offset:offset + limit]}
    if not query:
        result.update((r['id'], r) for r in eligible if r['pinned'])
    if restore_id is not None:
        restored = index['aliases'].get(restore_id)
        result.update((r['id'], r) for r in eligible if r['id'] == restored)
    return list(result.values()), len(eligible), offset + limit < len(eligible)

"""Bounded round3 route adapters. Bodies and activity never enter inventory cache."""
import time
from concurrent.futures import ThreadPoolExecutor

from bridge import inventory, launch, probe, transport
from bridge.sanitize import validate_identifier

_LIBRARY_OPS = frozenset({'reader','search','activity','new','archive','export','artifacts','open_artifact'})
_LIBRARY_VIEWS = frozenset({'conversations','messaging','cron','subagents','all'})
_LIBRARY_STATUSES = frozenset({'working','needs-input','background','unread','idle','unknown'})

def _library_bool(req,key,default: object=False):
    value=req.get(key,default)
    if type(value) is not bool:raise ValueError(f'{key} must be a boolean')
    return value

def _library_int(req,key,default,low,high):
    value=req.get(key,default)
    if type(value) is not int or not low<=value<=high:raise ValueError(f'{key} is outside supported bounds')
    return value

def _library_text(value,label,maximum=2048,nonempty=True):
    if not isinstance(value,str) or (nonempty and not value) or len(value.encode('utf-8'))>maximum or any(ord(c)<32 or 127<=ord(c)<=159 for c in value):
        raise ValueError(f'invalid {label}')
    return value

def _library_owner(req,with_id=True):
    keys=('connection_id','profile','id') if with_id else ('connection_id','profile')
    return {key:validate_identifier(req.get(key),key) for key in keys}

def validate_request(req):
    op=req.get('op')
    if op not in _LIBRARY_OPS:raise ValueError('unsupported library operation')
    if op not in ('search','activity'):_library_owner(req,op!='new')
    if op in ('reader','search','artifacts'):_library_bool(req,'include_archived')
    if op=='reader':
        _library_bool(req,'cached')
        _library_int(req,'limit',40,1,40);_library_int(req,'max_chars',16000,1,16000)
        if req.get('before') is not None:_library_text(req['before'],'before',4096)
        if req.get('around') is not None:
            around=req['around']
            if not isinstance(around,dict) or set(around)!={'segment_id','message_id'}:raise ValueError('invalid around anchor')
            validate_identifier(around['segment_id'],'segment_id')
            if type(around['message_id']) is not int or not 0<=around['message_id']<2**63:raise ValueError('invalid message_id')
        if req.get('before') is not None and req.get('around') is not None:raise ValueError('choose before or around')
    elif op=='search':
        query=_library_text(req.get('query'),'query',800)
        if len(query)>200:raise ValueError('query exceeds 200 characters')
        if req.get('view','conversations') not in _LIBRARY_VIEWS:raise ValueError('invalid search view')
        _library_int(req,'limit',40,1,40);_library_int(req,'offset',0,0,1000000)
    elif op=='activity':
        owners=req.get('owners',[])
        if not isinstance(owners,list) or len(owners)>2000:raise ValueError('invalid activity owners')
        for owner in owners:
            if not isinstance(owner,dict) or set(owner)!={'connection_id','profile','id'}:raise ValueError('invalid activity owner')
            _library_owner(owner)
    elif op=='new':_library_text(req.get('cwd'),'cwd')
    elif op=='archive':_library_bool(req,'archived',None)
    elif op=='export':
        allowed={'op','connection_id','profile','id','config_path','format','destination'}
        if set(req)-allowed:raise ValueError('export accepts only explicit safe fields')
        if req.get('format') not in ('md','jsonl'):raise ValueError('invalid export format')
        _library_text(req.get('destination'),'destination')
    elif op=='open_artifact':
        _library_text(req.get('target'),'target',8192)
        if 'action' in req and req['action'] not in ('open','download'):raise ValueError('artifact action must be open or download')
        if req.get('destination') is not None:_library_text(req['destination'],'destination')

def _library_connection(connections,cid):
    found=next((c for c in connections if c['id']==cid),None)
    if found is None:raise ValueError('unknown connection_id')
    return found

def _library_root(config):
    import os
    return os.path.expanduser(config.get('local_hermes_home') or inventory._default_local_root())

def _library_probe(connection,config,op,fields):
    if connection.get('kind')=='local':
        if op=='reader_probe':result={'ok':True,**probe.collect_reader(_library_root(config),**fields)}
        elif op=='search_probe':result={'ok':True,**probe.collect_search(_library_root(config),**fields)}
        elif op=='activity_probe':
            from bridge.activity import collect_activity
            result={'ok':True,**collect_activity(_library_root(config),**fields)}
        else:raise ValueError('unknown local probe')
    else:
        route=transport.resolve_route(connection,config)
        result=transport.run_probe_over_ssh(route.argv,{'op':op,'root':'~/.hermes',**fields},timeout=config.get('ssh_timeout_seconds',12))
    if not result.get('ok') or result.get('error'):
        raise ValueError(result.get('error') or 'source probe failed')
    if op=='activity_probe' and not result.get('profiles') and result.get('available') is False:
        raise ValueError(result.get('reason') or 'activity unavailable')
    return result

def reader(req,config,connections):
    owner=_library_owner(req);connection=_library_connection(connections,owner['connection_id'])
    fields={'profile':owner['profile'],'id':owner['id'],'before':req.get('before'),'around':req.get('around'),
        'limit':req.get('limit',40),'max_chars':req.get('max_chars',16000),'include_archived':req.get('include_archived',False)}
    include_archived=fields['include_archived']
    if req.get('cached',False):
        from bridge import transcript_reads
        return {'ok':True,**transcript_reads.cached_read('reader',connection,config,owner,include_archived,
            before=fields['before'],around=fields['around']),'owner':owner}
    if connection.get('kind')!='local':
        from bridge import transcript_reads
        live=transcript_reads.live_read('reader',connection,config,owner,include_archived,
            lambda extra:_library_probe(connection,config,'reader_probe',{'profile':owner['profile'],'id':owner['id'],**extra}),
            before=fields['before'],around=fields['around'])
        if live is not None:return {'ok':True,**live,'owner':owner}
    # A bridge anchor handed out while caching stays valid if caching stops.
    from bridge import transcript_reads
    anchor=transcript_reads.decode_anchor(fields['before']) if fields['before'] is not None else None
    if anchor is not None:
        fields={**fields,'before':None,'before_anchor':{'segment_id':anchor[0],'message_id':anchor[1]}}
    # Pass identity unchanged; only the read-only resolver may follow aliases.
    if connection.get('kind')=='local':
        result={'ok':True,**probe.collect_reader(_library_root(config),owner['profile'],owner['id'],
            before=fields['before'],around=fields['around'],limit=fields['limit'],max_chars=fields['max_chars'],include_archived=fields['include_archived'],
            before_anchor=fields.get('before_anchor'))}
    else:result=_library_probe(connection,config,'reader_probe',fields)
    if not result.get('ok'):raise ValueError(result.get('error','reader failed'))
    return {**result,'owner':owner}

def search(req,config,connections):
    fields={'query':req['query'],'view':req.get('view','conversations'),'limit':req.get('limit',40),'offset':req.get('offset',0),'include_archived':req.get('include_archived',False)}
    def fetch(connection):
        try:
            result=_library_probe(connection,config,'search_probe',fields)
            if not result.get('ok'):raise ValueError(result.get('error','search failed'))
            return connection,result,None
        except Exception as exc:return connection,None,str(exc)
    hits=[];errors=[];has_more=False
    with ThreadPoolExecutor(max_workers=max(1,min(len(connections),inventory.MAX_SOURCE_CONCURRENCY))) as pool:
        for connection,result,error in pool.map(fetch,connections):
            if error is not None or result is None:errors.append({'connection_id':connection['id'],'error':error or 'search unavailable'});continue
            for profile,pdata in result.get('profiles',{}).items():
                if pdata.get('error') or pdata.get('unsupported') or pdata.get('partial') or pdata.get('supported') is False:
                    detail={'connection_id':connection['id'],'profile':profile,'error':pdata.get('error') or pdata.get('unsupported') or pdata.get('reason') or 'body search coverage incomplete'}
                    if (pdata.get('coverage_unverified') is True and not pdata.get('error')
                            and pdata.get('partial') is True and pdata.get('supported') is False
                            and pdata.get('search_backend') == 'fts'
                            and type(pdata.get('has_more')) is bool and isinstance(pdata.get('hits'),list)):
                        detail.update(kind='display-projection-coverage',retryable=False)
                    errors.append(detail)
                has_more=has_more or bool(pdata.get('has_more'))
                for hit in pdata.get('hits',[]):hits.append({**hit,'connection_id':connection['id'],'profile':profile})
    hits.sort(key=lambda hit:(-float(hit.get('timestamp') or 0),hit['connection_id'],hit['profile'],str(hit.get('id','')),str(hit.get('message_id',''))))
    return {'ok':True,'hits':hits,'has_more':has_more,'errors':errors,'partial':bool(errors)}

def activity(req,config,connections):
    owners=list({tuple(o[k] for k in ('connection_id','profile','id')):o for o in req.get('owners',[])}.values())
    by_source={c['id']:[] for c in connections}
    for owner in owners:
        _library_connection(connections,owner['connection_id']);by_source[owner['connection_id']].append({'profile':owner['profile'],'id':owner['id']})
    def fetch(connection):
        try:
            result=_library_probe(connection,config,'activity_probe',{'owners':by_source[connection['id']] or None})
            if not result.get('ok'):raise ValueError(result.get('error','activity unavailable'))
            return connection,result,None
        except Exception as exc:return connection,None,str(exc)
    states=[];errors=[];coverage={}
    with ThreadPoolExecutor(max_workers=max(1,min(len(connections),inventory.MAX_SOURCE_CONCURRENCY))) as pool:
        for connection,result,error in pool.map(fetch,connections):
            if error is not None or result is None:errors.append({'connection_id':connection['id'],'error':error or 'activity unavailable'});continue
            wanted={(o['profile'],o['id']) for o in by_source[connection['id']]}
            coverage[connection['id']]={}
            for profile,pdata in result.get('profiles',{}).items():
                coverage[connection['id']][profile]=pdata.get('signals',{})
                for sid,entry in pdata.get('sessions',{}).items():
                    if (profile,sid) not in wanted:continue
                    status=entry.get('status','unknown')
                    if status not in _LIBRARY_STATUSES or entry.get('available') is not True:status='unknown'
                    states.append({'connection_id':connection['id'],'profile':profile,'id':sid,'status':status,
                        'available':entry.get('available') is True,'reason':entry.get('reason')})
    try:snapshot=launch._snapshot(3) if owners else None
    except Exception:snapshot=None
    for owner in owners:
        pane=None
        if snapshot is not None:
            from bridge import cache
            key=launch._mapping_key(owner['connection_id'],owner['profile'],owner['id'])
            mapping=cache.read_cache(config['cache_dir'],key)
            if mapping and launch._mapping_is_live(config['cache_dir'],key,snapshot,mapping,owner['id']):pane=mapping.get('pane_id')
        match=next((s for s in states if all(s[k]==owner[k] for k in ('connection_id','profile','id'))),None)
        if match is None:
            match={**owner,'status':'unknown','available':False,'reason':'no authoritative runtime state'};states.append(match)
        match['open_pane_id']=pane
    return {'ok':True,'states':states,'errors':errors,'coverage':coverage,'generated_at':time.time()}

def operate(req,config,connections):
    from bridge import operations
    owner=_library_owner(req,req['op']!='new');connection=_library_connection(connections,owner['connection_id'])
    op=req['op']
    if op=='new':return operations.open_new_session(connection,owner['profile'],req['cwd'],config)
    if op=='archive':return operations.archive_session(connection,owner['profile'],owner['id'],req['archived'],config)
    if op=='export':return operations.export_session(connection,owner['profile'],owner['id'],req['format'],req['destination'],config)
    if op=='open_artifact':return operations.open_artifact(connection,owner['profile'],owner['id'],req['target'],req.get('destination'),config,**({'action':req['action']} if 'action' in req else {}))
    if op=='artifacts':return operations.list_artifacts(connection,owner['profile'],owner['id'],config,include_archived=req.get('include_archived',False))
    raise ValueError('unknown operation')

def dispatch(req,config,connections):
    op=req['op']
    if op=='reader':return reader(req,config,connections)
    if op=='search':return search(req,config,connections)
    if op=='activity':return activity(req,config,connections)
    result=operate(req,config,connections)
    return {'ok':True,**result}

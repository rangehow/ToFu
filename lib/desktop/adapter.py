"""lib/desktop/adapter.py — 订阅适配器（CLIProxyAPI sidecar）服务器层（E4）。"""
from __future__ import annotations

import base64
import threading
import time
import uuid

from lib.config_dir import config_path
from lib.error_envelope import BadRequest
from lib.identity import require_user_id
from lib.json_store import read_json, update_json_atomic
from lib.log import get_logger
from lib.ttl_cache import TTLCache
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'DEFAULT_PORT', 'policy_for', 'adapter_policy_public', 'is_adapter_provider',
    'relay_http', 'relay_stream', 'adapter_status', 'adapter_accounts',
    'start_adapter_oauth', 'adapter_oauth_status', 'submit_adapter_oauth_callback',
    'delete_adapter_account', 'sync_provider', 'ensure_adapter', 'stop_adapter',
    'ensure_task_state', 'provision_provider', 'deprovision_provider',
    'fetch_models', 'note_adapter_quota_observed',
]

DEFAULT_PORT = 8317
_POLICY_NAME = 'subscription_adapter.json'
_STATUS_CACHE_TTL_S = 10
_ENSURE_TTL_S = 600
_QUOTA_SYNC_TTL_S = 3600
_CACHE_MAX_ENTRIES = 64
_ENSURE_TASK_TTL_S = 3600
_ENSURE_TASK_MAX_ENTRIES = 128

_active_ensure_tasks: dict[tuple[str, str], dict] = {}
_ensure_tasks = TTLCache(
    ttl=_ENSURE_TASK_TTL_S, max_size=_ENSURE_TASK_MAX_ENTRIES,
    name='desktop_adapter_ensure_tasks',
)
_ensure_lock = threading.Lock()
_status_cache = TTLCache(
    ttl=_STATUS_CACHE_TTL_S, max_size=_CACHE_MAX_ENTRIES, name='desktop_adapter_status',
)
_accounts_cache = TTLCache(
    ttl=_STATUS_CACHE_TTL_S, max_size=_CACHE_MAX_ENTRIES, name='desktop_adapter_accounts',
)
_quota_sync_marks = TTLCache(
    ttl=_QUOTA_SYNC_TTL_S, max_size=_CACHE_MAX_ENTRIES, name='desktop_adapter_quota_sync',
)


def _owner_scope(user_id: object) -> str:
    return str(require_user_id(user_id, context='subscription adapter owner'))


def _owner_agent_key(agent_id: str, user_id: object) -> tuple[str, str]:
    return _owner_scope(user_id), str(agent_id)


def _policy_path() -> str:
    return config_path(_POLICY_NAME)


def policy_for(agent_id: str, create: bool = False) -> dict:
    doc = read_json(_policy_path(), default={}) or {}
    entry = (doc.get('agents') or {}).get(agent_id) or {}
    if entry or not create:
        return dict(entry)

    def _mutate(d):
        d = dict(d or {})
        agents = dict(d.get('agents') or {})
        if not agents.get(agent_id):
            agents[agent_id] = {
                'api_key': 'ta_' + uuid.uuid4().hex,
                'mgmt_secret': uuid.uuid4().hex + uuid.uuid4().hex,
                'port': DEFAULT_PORT,
                'desired_version': 'latest',
                'auto_update': True,
                'created_at': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
            }
        d['agents'] = agents
        return d

    update_json_atomic(_policy_path(), _mutate, default={})
    doc = read_json(_policy_path(), default={}) or {}
    return dict((doc.get('agents') or {}).get(agent_id) or {})


def adapter_policy_public(agent_id: str) -> dict:
    return _rust_call('desktop_adapter_policy_public', {'policy': policy_for(agent_id)}, sanitize=True)


def relay_http(agent_id: str, port: int, path: str, *, method: str = 'GET',
               headers: dict = None, body: bytes = b'', timeout: float = 30,
               user_id: object):
    from lib.desktop import egress as _eg
    return _eg.egress_http(
        f'http://127.0.0.1:{int(port)}{path}', method=method, headers=headers,
        body=body, timeout=timeout, user_id=user_id, agent_id=agent_id,
        target='loopback', loopback_port=int(port),
    )


def relay_stream(agent_id: str, port: int, path: str, *, method: str = 'POST',
                 headers: dict = None, body: bytes = b'',
                 log_prefix: str = '', user_id: object):
    from lib.desktop import egress as _eg
    return _eg.open_stream(
        f'http://127.0.0.1:{int(port)}{path}', method=method, headers=headers,
        body=body, agent_id=agent_id, user_id=user_id, log_prefix=log_prefix,
        target='loopback', loopback_port=int(port),
    )


def _response_bytes(response) -> bytes:
    raw = getattr(response, 'content', None)
    if isinstance(raw, (bytes, bytearray)):
        return bytes(raw)
    return str(getattr(response, 'text', '')).encode('utf-8')


def _management_request(agent_id: str, path: str, *, method: str = 'GET',
                        payload: dict = None, user_id: object) -> dict:
    policy = policy_for(agent_id) if path.startswith('/v0/management/') else {}
    prep = _rust_call('desktop_adapter_management_prepare', {
        'path': path, 'policy': policy, 'payload': payload,
    }, sanitize=True)
    body = base64.b64decode(prep['body_b64']) if prep['body_b64'] else b''
    response = relay_http(
        agent_id, prep['port'], path, method=method, headers=prep['headers'],
        body=body, timeout=30, user_id=user_id,
    )
    return _rust_call('desktop_adapter_management_parse', {
        'status_code': int(response.status_code),
        'body_b64': base64.b64encode(_response_bytes(response)).decode('ascii'),
    })


def _account_provider(item: dict) -> str:
    return _rust_call('desktop_adapter_account_provider', {'item': item}, sanitize=True)


def _invalidate_adapter_caches(agent_id: str, user_id: object) -> None:
    cache_key = _owner_agent_key(agent_id, user_id)
    _status_cache.invalidate(cache_key)
    _accounts_cache.invalidate(cache_key)


def adapter_accounts(agent_id: str, *, user_id: object, force: bool = False) -> list:
    cache_key = _owner_agent_key(agent_id, user_id)
    cached = None if force else _accounts_cache.get(cache_key)
    if cached is not None:
        return [dict(a) for a in cached]
    data = _management_request(agent_id, '/v0/management/auth-files', user_id=user_id)
    out = _rust_call('desktop_adapter_normalize_accounts', {'data': data}, sanitize=True)
    _accounts_cache.set(cache_key, out)
    return [dict(a) for a in out]


_ADAPTER_OAUTH_PATHS = {
    'claude': '/v0/management/anthropic-auth-url?is_webui=true',
    'codex': '/v0/management/codex-auth-url?is_webui=true',
}


def start_adapter_oauth(agent_id: str, provider: str, *, user_id: object) -> dict:
    path = _rust_call('desktop_adapter_oauth_start_path', {'provider': provider})
    data = _management_request(agent_id, path, user_id=user_id)
    return _rust_call('desktop_adapter_oauth_start_parse', {
        'provider': provider, 'data': data,
    }, sanitize=True)


def sync_provider(agent_id: str, agent_name: str = '', *, user_id: object) -> dict:
    policy = policy_for(agent_id)
    if not policy:
        raise RuntimeError('subscription adapter is not configured for this agent')
    port = int(policy.get('port') or DEFAULT_PORT)
    try:
        models = fetch_models(agent_id, port, policy['api_key'], user_id=user_id)
    except RuntimeError as e:
        if 'empty list' in str(e):
            deprovision_provider(agent_id, user_id=user_id)
            return {'provider_id': _provider_id(agent_id), 'models': 0}
        raise
    provision_provider(agent_id, agent_name, port, policy['api_key'], models, user_id=user_id)
    return {'provider_id': _provider_id(agent_id), 'models': len(models)}


def note_adapter_quota_observed(agent_id: str, *, user_id: object) -> None:
    agent_id = str(agent_id or '')
    if not agent_id:
        return
    cache_key = _owner_agent_key(agent_id, user_id)
    if _quota_sync_marks.get(cache_key) is not None:
        return
    policy = policy_for(agent_id)
    if not policy:
        return
    _quota_sync_marks.set(cache_key, time.time())
    threading.Thread(
        target=_quota_sync_worker, args=(agent_id, policy),
        kwargs={'user_id': user_id}, daemon=True,
        name=f'adapter-quota-sync-{agent_id[:8]}',
    ).start()


def _quota_sync_worker(agent_id: str, policy: dict, *, user_id: object) -> None:
    try:
        port = int(policy.get('port') or DEFAULT_PORT)
        models = fetch_models(agent_id, port, policy['api_key'], user_id=user_id)
        from lib.model_routing import ModelRoutingRepository
        document = ModelRoutingRepository().get(_adapter_owner_boundary(user_id)).document
        diff = _rust_call('desktop_adapter_quota_sync_diff', {
            'agent_id': agent_id, 'document': document, 'models': models,
        }, sanitize=True)
        if not diff['should_provision']:
            return
        provision_provider(agent_id, diff['agent_name'], port,
                           policy['api_key'], models, user_id=user_id)
    except Exception as e:
        logger.debug('[Adapter] quota-opportunity sync failed for %s: %s', agent_id[:8], e)


def _adapter_provider_status(agent_id: str, *, user_id: object, repository=None) -> dict:
    from lib.model_routing import ModelRoutingRepository
    repo = repository or ModelRoutingRepository()
    document = repo.get(_adapter_owner_boundary(user_id)).document
    return _rust_call('desktop_adapter_provider_status', {
        'agent_id': agent_id, 'document': document,
    }, sanitize=True)


def adapter_oauth_status(agent_id: str, state: str, agent_name: str = '', *,
                         user_id: object) -> dict:
    path = _rust_call('desktop_adapter_oauth_status_url', {'state': state})
    data = _management_request(agent_id, path, user_id=user_id)
    out = _rust_call('desktop_adapter_oauth_status_parse', {'data': data}, sanitize=True)
    if out['status'] == 'ok':
        _invalidate_adapter_caches(agent_id, user_id)
        try:
            synced = sync_provider(agent_id, agent_name, user_id=user_id)
            out.update(synced)
            out['provider_ready'] = bool(synced.get('models'))
        except Exception as e:
            logger.debug('[Adapter] OAuth provider sync unavailable for %s: %s', agent_id[:8], e)
            out['provider_ready'] = False
            out['catalog_error'] = str(e)[:300]
        try:
            out['accounts'] = adapter_accounts(agent_id, user_id=user_id, force=True)
        except Exception as e:
            logger.debug('[Adapter] OAuth account refresh unavailable for %s: %s', agent_id[:8], e)
            out['accounts'] = []
            out['accounts_error'] = str(e)[:300]
    return out


def submit_adapter_oauth_callback(agent_id: str, provider: str, state: str,
                                  *, code: str = '', redirect_url: str = '',
                                  error: str = '', user_id: object) -> dict:
    payload = _rust_call('desktop_adapter_oauth_callback_payload', {
        'provider': provider, 'state': state,
        'code': code, 'redirect_url': redirect_url, 'error': error,
    })
    return _management_request(
        agent_id, '/v0/management/oauth-callback', method='POST',
        payload=payload, user_id=user_id,
    )


def delete_adapter_account(agent_id: str, name: str, auth_index=None,
                           agent_name: str = '', *, user_id: object) -> dict:
    accounts = adapter_accounts(agent_id, user_id=user_id, force=True)
    plan = _rust_call('desktop_adapter_delete_account_plan', {
        'accounts': accounts, 'name': name, 'auth_index': auth_index,
    }, sanitize=True)
    if not plan['found']:
        raise BadRequest('unknown adapter account', field='name')
    _management_request(agent_id, plan['path'], method='DELETE', user_id=user_id)
    _invalidate_adapter_caches(agent_id, user_id)
    remaining = adapter_accounts(agent_id, user_id=user_id, force=True)
    if not remaining:
        deprovision_provider(agent_id, user_id=user_id)
        return {'deleted': True, 'provider_id': _provider_id(agent_id), 'models': 0}
    return {'deleted': True, **sync_provider(agent_id, agent_name, user_id=user_id)}


def adapter_status(agent_id: str, agent_name: str = '', *, user_id: object) -> dict:
    cache_key = _owner_agent_key(agent_id, user_id)
    cached = _status_cache.get(cache_key)
    if cached is not None:
        return dict(cached)
    from lib.desktop import send_desktop_command
    result, error = send_desktop_command(
        'adapter_status', {}, timeout=12, target_agent_id=agent_id,
        user_id=user_id, ttl=30,
    )
    if error or result is None:
        out = {'ok': False, 'error': error or 'no result'}
    elif isinstance(result, dict) and result.get('error'):
        out = {'ok': False, 'error': result['error']}
    else:
        out = {'ok': True, **(result or {})}
        if out.get('running'):
            try:
                out['accounts'] = adapter_accounts(agent_id, user_id=user_id)
                summary = _rust_call('desktop_adapter_status_summary', {
                    'accounts': out['accounts'],
                }, sanitize=True)
                out['provider_counts'] = summary['provider_counts']
                try:
                    provider_state = _adapter_provider_status(agent_id, user_id=user_id)
                    if summary['has_usable_accounts'] and not provider_state['provider_ready']:
                        sync_provider(agent_id, agent_name, user_id=user_id)
                        provider_state = _adapter_provider_status(agent_id, user_id=user_id)
                    out.update(provider_state)
                except Exception as e:
                    logger.debug('[Adapter] provider status unavailable for %s: %s', agent_id[:8], e)
                    out.update({'provider_id': _provider_id(agent_id),
                                'provider_ready': False, 'model_count': 0,
                                'catalog_error': str(e)[:300]})
            except Exception as e:
                logger.debug('[Adapter] account inventory unavailable for %s: %s', agent_id[:8], e)
                out.update({'accounts': [], 'provider_counts': {'claude': 0, 'codex': 0, 'other': 0},
                            'accounts_error': str(e)[:300]})
    _status_cache.set(cache_key, out)
    return dict(out)


def ensure_task_state(agent_id: str, *, user_id: object) -> dict:
    cache_key = _owner_agent_key(agent_id, user_id)
    with _ensure_lock:
        return dict(_active_ensure_tasks.get(cache_key) or _ensure_tasks.get(cache_key) or {})


def ensure_adapter(agent_id: str, agent_name: str = '', *, user_id: object) -> dict:
    owner_scope = _owner_scope(user_id)
    task_key = (owner_scope, str(agent_id))
    with _ensure_lock:
        cur = _active_ensure_tasks.get(task_key) or {}
        if cur.get('state') == 'ensuring':
            return dict(cur)
        task_state = {'state': 'ensuring', 'detail': '', 'started_at': time.time()}
        _active_ensure_tasks[task_key] = task_state

    def _run():
        outcome = {'state': 'error', 'detail': ''}
        try:
            policy = policy_for(agent_id, create=True)
            params = _rust_call('desktop_adapter_ensure_params', {'policy': policy}, sanitize=True)
            from lib.desktop import send_desktop_command
            result, error = send_desktop_command(
                'adapter_ensure', params, timeout=_ENSURE_TTL_S,
                target_agent_id=agent_id, user_id=owner_scope, ttl=_ENSURE_TTL_S,
            )
            if error or result is None:
                outcome['detail'] = error or 'no result'
            elif result.get('error'):
                outcome['detail'] = result['error']
            else:
                port = int(result.get('port') or policy['port'])
                try:
                    models = fetch_models(agent_id, port, policy['api_key'], user_id=owner_scope)
                except RuntimeError as e:
                    if 'empty list' not in str(e):
                        raise
                    models = []
                    deprovision_provider(agent_id, user_id=owner_scope)
                if models:
                    provision_provider(agent_id, agent_name, port,
                                       policy['api_key'], models, user_id=owner_scope)
                outcome = {'state': 'ready', 'detail': '',
                           'version': result.get('version', ''),
                           'port': port, 'models': len(models),
                           'accounts_needed': not bool(models),
                           'provider_id': _provider_id(agent_id)}
        except Exception as e:
            logger.error('[Adapter] ensure failed for %s: %s', agent_id[:8], e, exc_info=True)
            outcome['detail'] = str(e)[:300]
        with _ensure_lock:
            previous = _active_ensure_tasks.pop(task_key, {})
            _ensure_tasks.set(task_key, {
                **outcome, 'started_at': previous.get('started_at', time.time()),
                'finished_at': time.time(),
            })
        _invalidate_adapter_caches(agent_id, owner_scope)
        logger.info('[Adapter] ensure %s → %s %s', agent_id[:8],
                    outcome['state'], outcome.get('detail') or '')

    def _run_owned():
        try:
            _run()
        finally:
            with _ensure_lock:
                unfinished = _active_ensure_tasks.get(task_key)
                if unfinished is task_state:
                    _active_ensure_tasks.pop(task_key)
                    _ensure_tasks.set(task_key, {
                        **unfinished, 'state': 'error',
                        'detail': 'Adapter worker exited before settlement',
                        'finished_at': time.time(),
                    })

    worker = threading.Thread(target=_run_owned, daemon=True, name=f'adapter-ensure-{agent_id[:8]}')
    try:
        worker.start()
    except BaseException:
        with _ensure_lock:
            _active_ensure_tasks.pop(task_key, None)
        _ensure_tasks.invalidate(task_key)
        raise
    return ensure_task_state(agent_id, user_id=owner_scope)


def stop_adapter(agent_id: str, *, user_id: object) -> dict:
    owner_scope = _owner_scope(user_id)
    from lib.desktop import send_desktop_command
    result, error = send_desktop_command(
        'adapter_stop', {}, timeout=15, target_agent_id=agent_id,
        user_id=owner_scope, ttl=30,
    )
    _invalidate_adapter_caches(agent_id, owner_scope)
    if error or result is None:
        return {'ok': False, 'error': error or 'no result'}
    deprovision_provider(agent_id, user_id=owner_scope)
    return {'ok': True, **(result or {})}


def is_adapter_provider(provider: dict) -> dict:
    return _rust_call('desktop_adapter_is_provider', {'provider': provider}, sanitize=True)


def fetch_models(agent_id: str, port: int, api_key: str, *, user_id: object) -> list:
    resp = relay_http(agent_id, port, '/v1/models',
                      headers={'Authorization': f'Bearer {api_key}'},
                      timeout=30, user_id=user_id)
    ids = _rust_call('desktop_adapter_parse_models', {
        'status_code': int(resp.status_code),
        'body_b64': base64.b64encode(_response_bytes(resp)).decode('ascii'),
    })
    logger.info('[Adapter] %s exposes %d models', agent_id[:8], len(ids))
    return ids


def _provider_id(agent_id: str) -> str:
    return _rust_call('desktop_adapter_provider_id', {'agent_id': str(agent_id)})


def _adapter_owner_boundary(user_id: object):
    from lib.model_routing import OwnerBoundary
    return OwnerBoundary.create(require_user_id(
        user_id, context='subscription adapter model-routing owner'))


def _stable_resource_id(kind: str, provider_id: str, value: str = '') -> str:
    return _rust_call('desktop_adapter_stable_resource_id', {
        'kind': kind, 'provider_id': provider_id, 'value': value,
    })


def _adapter_provider_bundle(agent_id: str, agent_name: str, port: int,
                             model_ids: list) -> tuple[dict, str]:
    from lib.model_routing.offering_metadata import UNKNOWN_CONTEXT_ADMISSION_BUDGET
    res = _rust_call('desktop_adapter_provider_bundle', {
        'agent_id': str(agent_id), 'agent_name': str(agent_name or ''),
        'port': int(port), 'model_ids': list(model_ids),
        'unknown_context_budget': UNKNOWN_CONTEXT_ADMISSION_BUDGET,
    }, sanitize=True)
    return res['bundle'], res['credential_id']


def provision_provider(agent_id: str, agent_name: str, port: int,
                       api_key: str, model_ids: list, *, user_id: object,
                       repository=None) -> bool:
    from lib.llm_dispatch import reset_dispatcher
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.managed_provider import replace_managed_provider

    boundary = _adapter_owner_boundary(user_id)
    repo = repository or ModelRoutingRepository()
    bundle, credential_id = _adapter_provider_bundle(agent_id, agent_name, int(port), model_ids)
    mutation = replace_managed_provider(
        repo, boundary, provider_id=_provider_id(agent_id), bundle=bundle,
        credential_plaintexts={credential_id: str(api_key)},
    )
    if mutation.changed:
        reset_dispatcher()
        logger.info('[Adapter] provisioned ProviderAccess %s (%d models)',
                    mutation.provider_id, len(model_ids))
    return mutation.changed


def deprovision_provider(agent_id: str, *, user_id: object, repository=None) -> bool:
    from lib.llm_dispatch import reset_dispatcher
    from lib.model_routing import ModelRoutingRepository
    from lib.model_routing.managed_provider import delete_managed_provider

    boundary = _adapter_owner_boundary(user_id)
    repo = repository or ModelRoutingRepository()
    mutation = delete_managed_provider(repo, boundary, provider_id=_provider_id(agent_id))
    if mutation.changed:
        reset_dispatcher()
        logger.info('[Adapter] deprovisioned ProviderAccess %s', mutation.provider_id)
    return mutation.changed

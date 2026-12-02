"""Owner-bound reference to a Codex-managed login; pure policy in Rust."""
from __future__ import annotations

import logging
import os
import threading
import time

from lib.identity import PERSONAL_USER_ID, require_user_id
from lib.log import get_logger, log_event
from lib.oauth._rust_bridge import call as call_rust
from lib.ttl_cache import TTLCache
from lib.weak_lock_pool import WeakLockPool
from runtime_guards import resolve_resource_budget

logger = get_logger(__name__)
_TRANSIENT_READ_ISSUES = frozenset({
    'codex_command_timeout', 'codex_command_unavailable',
    'codex_home_storage_full', 'codex_home_unavailable',
    'desktop_login_stale', 'desktop_login_unavailable', 'desktop_disconnected',
})
_REMOTE_TTL = 30
_remote = TTLCache(ttl=_REMOTE_TTL, max_size=resolve_resource_budget(
    'TOFU_MAX_INFLIGHT_TASKS', maximum=1024), name='codex_shared_access')
_locks = WeakLockPool(threading.Lock)


def local_owner(owner_user_id=None) -> int | None:
    from runtime_guards import load_deployment_configuration
    if os.environ.get('TOFU_CODEX_SHARED_LOGIN', '1') == '0' or load_deployment_configuration().mode != 'personal':
        return None
    owner = PERSONAL_USER_ID if owner_user_id is None else require_user_id(owner_user_id, context='Codex shared login')
    return owner if owner == PERSONAL_USER_ID else None


def _agents(owner: int) -> list[dict]:
    from lib.desktop.bridge import list_agents
    return call_rust('codex_shared_filter_agents', {'agents': list_agents(user_id=str(owner)), 'owner': int(owner)}, sanitize=True)


def _snapshot(value, account: str = '') -> dict:
    return call_rust('validate_desktop_snapshot', {'value': value, 'account': account or '', 'now': time.time()}, sanitize=True)


def _remote_snapshot(owner: int, agent_id: str, account: str, *, refresh: bool) -> dict:
    key = (owner, agent_id, account)
    if not any(a['agent_id'] == agent_id for a in _agents(owner)):
        _remote.invalidate(key)
        return {'shared_login_issue': 'desktop_disconnected'}
    with _locks.lock_for(key):
        cached = _remote.get(key)
        if cached and not refresh:
            return _snapshot(cached, account)
        if not refresh:
            return {'shared_login_issue': 'desktop_login_stale'}
        from lib.desktop.bridge import send_desktop_command
        result, error = send_desktop_command('codex_login_read', {'account_id': account}, timeout=5,
                                             target_agent_id=agent_id, user_id=str(owner), ttl=5)
        snapshot = _snapshot(None if error else result, account)
        _remote.set(key, snapshot) if snapshot.get('access_token') else _remote.invalidate(key)
        return snapshot


def resolve_reference(reference: dict, *, refresh: bool = False) -> dict:
    started = time.monotonic()
    snapshot = _resolve_reference(reference, refresh=refresh)
    if refresh:
        from lib.oauth.token_store import forget_token_snapshot
        forget_token_snapshot('codex')
    if (issue := snapshot.get('shared_login_issue')):
        source = reference.get('kind') if reference.get('kind') in {'local', 'desktop'} else 'unknown'
        elapsed_ms = round((time.monotonic() - started) * 1000)
        phase = 'refresh' if refresh else 'read'
        log_event(logger, logging.WARNING, 'codex_shared_login_read_failed',
                  '[CodexSharedLogin] source=%s phase=%s issue=%s elapsed_ms=%d',
                  source, phase, issue, elapsed_ms,
                  credential_source=source, phase=phase, auth_issue=issue, elapsed_ms=elapsed_ms)
    return snapshot


def refresh_bound_reference(reference: dict) -> dict:
    from lib.json_store import locked_path
    from lib.oauth.token_store import load_stored_token, token_path
    with locked_path(token_path('codex') + '.refresh'):
        if (load_stored_token('codex') or {}).get('codex_shared_reference') != reference:
            return {'shared_login_issue': 'codex_source_changed'}
        return resolve_reference(reference, refresh=True)


def recover_bound_access(reference: dict, *, initial_issue: str) -> dict | None:
    started = time.monotonic()
    snapshot = refresh_bound_reference(reference)
    dec = call_rust('codex_shared_classify_recovery', {'snapshot': snapshot, 'reference': reference}, sanitize=True)
    elapsed_ms = round((time.monotonic() - started) * 1000)
    outcome = 'recovered' if dec['recovered'] else 'failed'
    log_event(logger, logging.WARNING, 'codex_shared_login_recovery',
              '[CodexSharedLogin] source=%s initial_issue=%s outcome=%s final_issue=%s elapsed_ms=%d',
              dec['source'], initial_issue, outcome, dec['issue'], elapsed_ms,
              credential_source=dec['source'], initial_issue=initial_issue,
              outcome=outcome, auth_issue=dec['issue'], elapsed_ms=elapsed_ms)
    if dec['action'] == 'return_snapshot':
        return snapshot
    if dec['action'] == 'return_none':
        return None
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError
    raise SubscriptionCredentialUnavailableError(
        reason=dec['issue'], credential_source=dec['source'], transient=bool(dec['transient']))


def _resolve_reference(reference: dict, *, refresh: bool = False) -> dict:
    raw_owner = reference.get('owner_user_id') if isinstance(reference, dict) else None
    resolved_owner = local_owner(raw_owner) if type(raw_owner) is int and raw_owner > 0 else None
    checked = call_rust('codex_shared_validate_reference', {
        'reference': reference, 'local_owner_id': resolved_owner,
    }, sanitize=True)
    if not checked['ok']:
        return {'shared_login_issue': checked['issue']}
    if checked['kind'] == 'local':
        from lib.oauth.codex_local_login import read_local_login
        return read_local_login(expected_account_id=checked['account'], refresh=refresh)
    return _remote_snapshot(checked['owner'], checked['agent_id'], checked['account'], refresh=refresh)


def discover_reference(*, owner_user_id: int, expected_account_id: str = '') -> dict | None:
    if (owner := local_owner(owner_user_id)) is None:
        return None
    from lib.oauth.codex_local_login import read_local_login
    snapshot = read_local_login(expected_account_id=expected_account_id, refresh=True)
    if snapshot.get('shared_login_issue') == 'codex_home_unavailable':
        return None
    kind, agent_id = 'local', ''
    if not snapshot.get('access_token'):
        from lib.oauth.codex_command_login import explicit_home_is_unavailable
        if explicit_home_is_unavailable():
            return None
        agents = _agents(owner)
        if len(agents) != 1:
            return None
        kind, agent_id = 'desktop', agents[0]['agent_id']
        snapshot = _remote_snapshot(owner, agent_id, expected_account_id, refresh=True)
    if not snapshot.get('access_token'):
        return None
    reference = {'owner_user_id': owner, 'kind': kind, 'account_id': snapshot['account_id']}
    if agent_id:
        reference['agent_id'] = agent_id
        _remote.set((owner, agent_id, reference['account_id']), snapshot)
    return reference


def reconcile_shared_login(*, owner_user_id=None, explicit: bool = False) -> None:
    if (owner := local_owner(owner_user_id)) is None:
        return
    if explicit:
        from lib.oauth.codex_command_login import clear_command_context
        clear_command_context()
    from lib.json_store import locked_path, read_json
    from lib.oauth.token_store import load_stored_token, save_token, token_path
    tpath = token_path('codex')
    with locked_path(tpath + '.refresh'):
        stored = load_stored_token('codex')
        dec = call_rust('codex_shared_decide_reconcile', {
            'stored': stored, 'file_exists': os.path.exists(tpath),
            'explicit': bool(explicit),
            'shared_disabled': bool(read_json(tpath + '.shared-disabled', default=False)) if not explicit else False,
            'now': time.time(),
        }, sanitize=True)
        if dec['action'] == 'skip':
            return
        if dec['action'] == 'resolve_ref':
            resolve_reference(dec['reference'], refresh=True)
            return
        reference = discover_reference(owner_user_id=owner, expected_account_id=dec['expected_account_id'])
        if reference and save_token('codex', {'codex_shared_reference': reference}):
            disabled = tpath + '.shared-disabled'
            if os.path.exists(disabled):
                os.remove(disabled)


def local_login_issue(*, owner_user_id: int) -> str:
    if local_owner(owner_user_id) is None:
        return 'owner_unavailable'
    from lib.oauth.codex_local_login import read_local_login
    return read_local_login().get('shared_login_issue', '')


def clear_shared_cache() -> None:
    _remote.clear()
    from lib.oauth.codex_command_login import clear_command_context
    clear_command_context()

"""lib/memory/user_profile/_pending.py — propose-then-confirm gate (Rust-backed)."""

from __future__ import annotations

import os
import time

from lib.log import audit_log, get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.user_profile._mutate import _DEFAULT_HEADER, apply_new_preference
from lib.memory.user_profile._paths import _pending_path

logger = get_logger(__name__)
_CLAIM_LEASE_SECONDS = 300.0


def _private_store_path(scope: str) -> str:
    path = _pending_path(scope)
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, mode=0o700, exist_ok=True)
        try:
            os.chmod(parent, 0o700)
        except OSError as error:
            logger.warning('[UserProfile] pending directory permissions could not be restricted: %s', error)
    if os.path.exists(path):
        try:
            os.chmod(path, 0o600)
        except OSError as error:
            logger.warning('[UserProfile] pending file permissions could not be restricted: %s', error)
    return path


def load_pending(scope: str = '') -> list[dict]:
    from lib.json_store import read_json
    data = read_json(_private_store_path(scope), default=[])
    if not isinstance(data, list):
        return []
    return [{k: v for k, v in e.items() if not k.startswith('_resolution_')}
            for e in data if isinstance(e, dict)]


def stage_pending(proposal: dict, scope: str = '') -> dict:
    from lib.json_store import JsonStoreReadError, update_json_atomic
    outcome: dict = {}

    def _mutate(pending):
        if not isinstance(pending, list):
            raise JsonStoreReadError('pending profile store is not a list')
        res = _rb.call('profile', {'action': 'pending_stage', 'pending': pending, 'proposal': proposal})
        if res.get('empty'):
            outcome['entry'] = {}
            return None
        outcome['entry'] = res['entry']
        outcome['created'] = bool(res.get('created'))
        return res.get('updated')

    update_json_atomic(_private_store_path(scope), _mutate, default=[], strict=True, mode=0o600)
    if outcome.get('created'):
        audit_log('user_profile_pending_staged', pref_id=outcome['entry']['id'])
    return outcome.get('entry', {})


def resolve_pending(pending_id: str, accept: bool,
                    edited_text: str | None = None, scope: str = '') -> dict:
    from lib.ids import short_id
    from lib.json_store import JsonStoreReadError, update_json_atomic
    path = _private_store_path(scope)
    claim = short_id(n=16)
    claimed: dict = {}
    now = time.time()

    def _claim(pending):
        if not isinstance(pending, list):
            raise JsonStoreReadError('pending profile store is not a list')
        res = _rb.call('profile', {
            'action': 'pending_claim', 'pending': pending, 'pending_id': pending_id,
            'claim': claim, 'now_secs': now, 'lease_secs': _CLAIM_LEASE_SECONDS,
        })
        claimed.update(res)
        return res.get('updated') if res.get('status') == 'claimed' else None

    update_json_atomic(path, _claim, default=[], strict=True, mode=0o600)
    if claimed.get('status') == 'not_found':
        return {'resolved': False, 'accepted': False, 'profile': None, 'not_found': True}
    if claimed.get('status') == 'busy':
        return {'resolved': False, 'accepted': False, 'profile': None, 'busy': True}

    target = claimed['target']
    save_res = None
    if accept:
        text = (edited_text or target.get('text') or '').strip()
        save_res = apply_new_preference(
            text, header=target.get('header') or _DEFAULT_HEADER, scope=scope)
        if not save_res.get('saved'):
            def _release(pending):
                if not isinstance(pending, list):
                    raise JsonStoreReadError('pending profile store is not a list')
                return _rb.call('profile', {
                    'action': 'pending_release', 'pending': pending,
                    'pending_id': pending_id, 'claim': claim,
                })
            update_json_atomic(path, _release, default=[], strict=True, mode=0o600)
            return {'resolved': False, 'accepted': False, 'profile': save_res, 'error': 'profile_save_failed'}

    removed: dict = {}

    def _finalize(pending):
        if not isinstance(pending, list):
            raise JsonStoreReadError('pending profile store is not a list')
        updated = _rb.call('profile', {
            'action': 'pending_finalize', 'pending': pending,
            'pending_id': pending_id, 'claim': claim,
        })
        if updated is not None:
            removed['yes'] = True
        return updated

    update_json_atomic(path, _finalize, default=[], strict=True, mode=0o600)
    if not removed:
        return {'resolved': False, 'accepted': False, 'profile': save_res, 'error': 'resolution_claim_lost'}
    audit_log('user_profile_pending_resolved', pref_id=pending_id, accepted=bool(accept))
    return {'resolved': True, 'accepted': bool(accept), 'profile': save_res}

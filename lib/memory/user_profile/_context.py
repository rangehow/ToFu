"""Structured per-user My Context store and bounded undo history (Rust-backed)."""

from __future__ import annotations

import hashlib
import importlib
import json
import os
import threading
from contextlib import contextmanager
from copy import deepcopy
from datetime import datetime, timezone
from typing import NamedTuple

from lib.identity import PERSONAL_USER_ID
from lib.ids import short_id
from lib.json_store import locked_path, read_json, write_json_atomic, write_text_atomic
from lib.log import audit_log, get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import MEMORY_STATUS_REASONS
from lib.memory.user_profile._paths import context_changes_path, context_path, profile_path

logger = get_logger(__name__)
_CONTEXT_TRANSACTIONS = threading.local()

CONTEXT_VERSION = 1
CONTEXT_TYPES = ('identity', 'work_rule', 'response_preference', 'delegation_grant')
CONTEXT_SOURCES = ('manual', 'assistant', 'legacy_migration')
CONTEXT_STATUSES = ('active', 'superseded', 'needs_confirmation')
CONTEXT_STATUS_REASONS = MEMORY_STATUS_REASONS
CONTEXT_CHANGE_LIMIT = 50
_LEGACY_AUDIT_MODULE = 'lib.memory.user_profile._legacy_audit'


class ContextValidationError(ValueError):
    """A context item or document failed validation."""


class ContextConflictError(RuntimeError):
    """An undo could not be applied without overwriting a newer edit."""


class LegacyVerdict(NamedTuple):
    """One audited legacy entry, bound to the SHA-256 of its exact text."""
    text_sha256: str
    status: str
    status_reason: str = ''
    superseded_by: dict | None = None


@contextmanager
def context_transaction(scope: str = ''):
    """One scope's RMW/mirror/history transaction; nested helpers share it."""
    path = os.path.abspath(context_path(scope))
    held = getattr(_CONTEXT_TRANSACTIONS, 'held', None)
    if held is None:
        held = _CONTEXT_TRANSACTIONS.held = set()
    if path in held:
        yield
        return
    with locked_path(path):
        held.add(path)
        try:
            yield
        finally:
            held.remove(path)


def _now() -> str:
    return datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z')


def is_active_context_item(item: dict) -> bool:
    return bool(_rb.call('profile', {'action': 'is_active_context_item', 'item': item or {}}))


def _normalize_item(raw: dict, *, source_default: str = 'manual',
                    now: str | None = None, keep_lifecycle: bool = False) -> dict | None:
    return _rb.call('profile', {
        'action': 'normalize_item', 'raw': raw, 'source_default': source_default,
        'now': now, 'keep_lifecycle': bool(keep_lifecycle),
    })


def context_markdown(items: list[dict]) -> str:
    return _rb.call('profile', {'action': 'context_markdown', 'items': list(items or [])})


def context_char_count(items: list[dict]) -> int:
    return int(_rb.call('profile', {'action': 'context_char_count', 'items': list(items or [])}))


def _legacy_markdown(items: list[dict]) -> str:
    return _rb.call('profile', {'action': 'legacy_markdown', 'items': list(items or [])})


def _legacy_items(body: str) -> list[dict]:
    return _rb.call('profile', {'action': 'legacy_items', 'body': body or ''})


def _valid_doc(data) -> dict | None:
    return _rb.call('profile', {'action': 'valid_doc', 'data': data})


def _entries_fingerprint(doc: dict) -> str:
    return _rb.call('profile', {'action': 'entries_fingerprint', 'doc': doc})


def _legacy_open_scope_audit() -> tuple[str, dict]:
    try:
        audit = importlib.import_module(_LEGACY_AUDIT_MODULE)
    except ModuleNotFoundError as exc:
        if exc.name != _LEGACY_AUDIT_MODULE:
            raise
        return '', {}
    return audit.LEGACY_OPEN_SCOPE_AUDIT_ID, audit.LEGACY_OPEN_SCOPE_VERDICTS


def _write_legacy_mirror(items: list[dict], scope: str) -> None:
    path = profile_path(scope)
    body = _legacy_markdown(items)
    if not body:
        try:
            if os.path.isfile(path):
                os.remove(path)
        except OSError as exc:
            logger.warning('[UserContext] legacy mirror clear failed: %s', exc)
        return
    os.makedirs(os.path.dirname(path), exist_ok=True)
    write_text_atomic(path, body + '\n')


def _inherit_legacy_open_scope(scope: str, path: str) -> dict | None:
    if scope != str(PERSONAL_USER_ID) or os.path.exists(path):
        return None
    source_path = context_path('')
    try:
        with open(source_path, 'rb') as handle:
            raw = handle.read()
    except FileNotFoundError:
        return None
    except OSError as exc:
        logger.warning('[UserContext] legacy open-mode context unreadable: %s', exc)
        return None
    try:
        source = _valid_doc(json.loads(raw))
    except ValueError as exc:
        logger.warning('[UserContext] legacy open-mode context is not JSON: %s', exc)
        return None
    if not source:
        return None
    audit_id, verdicts = _legacy_open_scope_audit()
    verdicts_json = {
        k: {
            'text_sha256': v.text_sha256, 'status': v.status,
            'status_reason': v.status_reason, 'superseded_by': v.superseded_by,
        }
        for k, v in (verdicts or {}).items()
    }
    doc = _rb.call('profile', {
        'action': 'build_inherited_doc',
        'source_doc': source,
        'source_file': os.path.basename(source_path),
        'source_sha256': hashlib.sha256(raw).hexdigest(),
        'audit_id': audit_id,
        'verdicts': verdicts_json,
    })
    if not doc:
        return None
    os.makedirs(os.path.dirname(path), exist_ok=True)
    write_json_atomic(path, doc)
    _write_legacy_mirror(doc['items'], scope)
    audit_log('user_context_inherited', active=len(doc['items']), inactive=len(doc['inactive_items']))
    return doc


def undo_legacy_context_inheritance(scope: str) -> dict:
    with context_transaction(scope):
        path = context_path(scope)
        doc = _valid_doc(read_json(path, default=None))
        record = (doc or {}).get('inherited')
        if not record:
            return {'undone': False, 'not_found': True}
        if record.get('undone_at'):
            return {'undone': True, 'already_undone': True}
        if _entries_fingerprint(doc) != record.get('fingerprint'):
            raise ContextConflictError(
                'My Context changed after the legacy entries were inherited; '
                'edit it directly instead of undoing the inheritance')
        write_json_atomic(path, {
            'version': CONTEXT_VERSION, 'items': [], 'inactive_items': [],
            'inherited': {**record, 'undone_at': _now()},
        })
        _write_legacy_mirror([], scope)
        audit_log('user_context_inheritance_undone')
        return {'undone': True}


def load_context(scope: str = '') -> dict:
    with context_transaction(scope):
        path = context_path(scope)
        data = _valid_doc(read_json(path, default=None))
        if data is not None:
            return data
        legacy = ''
        try:
            with open(profile_path(scope), encoding='utf-8') as handle:
                legacy = handle.read().strip()
        except FileNotFoundError:
            pass
        except OSError as exc:
            logger.warning('[UserContext] legacy profile read failed: %s', exc)
        data = {'version': CONTEXT_VERSION, 'items': _legacy_items(legacy), 'inactive_items': []}
        if legacy:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            write_json_atomic(path, data)
            audit_log('user_context_migrated', items=len(data['items']))
            return data
        return _inherit_legacy_open_scope(scope, path) or data


def context_status(scope: str = '') -> dict:
    doc = load_context(scope)
    return {
        'version': CONTEXT_VERSION,
        'items': deepcopy(doc['items']),
        'inactive_items': deepcopy(doc['inactive_items']),
        'chars': context_char_count(doc['items']),
    }


def _append_change(scope: str, operation: str, before: dict | None, after: dict | None) -> str:
    path = context_changes_path(scope)
    data = read_json(path, default={})
    changes = list(data.get('changes') or []) if isinstance(data, dict) else []
    change_id = short_id('chg_', 16)
    changes.append({
        'id': change_id, 'operation': operation,
        'item_id': (after or before or {}).get('id', ''),
        'before': deepcopy(before), 'after': deepcopy(after),
        'created_at': _now(), 'undone_at': '',
    })
    os.makedirs(os.path.dirname(path), exist_ok=True)
    write_json_atomic(path, {'version': 1, 'changes': changes[-CONTEXT_CHANGE_LIMIT:]})
    return change_id


def save_context_items(items: list[dict], scope: str = '', *, source_default: str = 'manual') -> dict:
    with context_transaction(scope):
        if not isinstance(items, list):
            raise ContextValidationError('items must be a list')
        current = load_context(scope)
        prepared = _rb.call('profile', {
            'action': 'prepare_save',
            'items': items,
            'current_doc': current,
            'source_default': source_default,
        })
        path = context_path(scope)
        if prepared['should_write']:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            write_json_atomic(path, prepared['doc'])
        else:
            if os.path.isfile(path):
                os.remove(path)
        _write_legacy_mirror(prepared['items'], scope)
        for old in prepared['deleted']:
            _append_change(scope, 'delete', old, None)
        audit_log('user_context_saved', items=len(prepared['items']), chars=prepared['chars'])
        return {'saved': True, 'items': deepcopy(prepared['items']), 'chars': prepared['chars']}


def create_context_item(raw: dict, scope: str = '', *, source: str = 'manual',
                        record_change: bool = False) -> dict:
    with context_transaction(scope):
        doc = load_context(scope)
        item = _normalize_item({**(raw or {}), 'source': source}, source_default=source)
        if item is None:
            raise ContextValidationError('Context text is required')
        result = save_context_items(doc['items'] + [item], scope)
        change_id = _append_change(scope, 'create', None, item) if record_change else ''
        return {'item': deepcopy(item), 'change_id': change_id, **result}


def update_context_item(item_id: str, updates: dict, scope: str = '', *,
                        source: str | None = None, record_change: bool = False) -> dict | None:
    with context_transaction(scope):
        doc = load_context(scope)
        idx = next((i for i, item in enumerate(doc['items']) if item.get('id') == item_id), None)
        if idx is None:
            return None
        before = deepcopy(doc['items'][idx])
        merged = {**before, **(updates or {}), 'id': before['id'],
                  'created_at': before['created_at'], 'updated_at': _now()}
        if source:
            merged['source'] = source
        after = _normalize_item(merged, source_default=source or before['source'])
        if after is None:
            raise ContextValidationError('Context text is required')
        after = _rb.call('profile', {'action': 'with_server_lifecycle', 'item': after, 'stored': before})
        next_items = list(doc['items'])
        next_items[idx] = after
        result = save_context_items(next_items, scope)
        change_id = _append_change(scope, 'update', before, after) if record_change else ''
        return {'item': deepcopy(after), 'change_id': change_id, **result}


def delete_context_item(item_id: str, scope: str = '') -> bool:
    with context_transaction(scope):
        doc = load_context(scope)
        remaining = [item for item in doc['items'] if item.get('id') != item_id]
        if len(remaining) < len(doc['items']):
            save_context_items(remaining, scope)
            return True
        pending = next((item for item in doc['inactive_items']
                        if item.get('id') == item_id
                        and item.get('status') == 'needs_confirmation'), None)
        if pending is None:
            return False
        doc['inactive_items'] = [item for item in doc['inactive_items'] if item is not pending]
        write_json_atomic(context_path(scope), doc)
        _append_change(scope, 'delete', pending, None)
        audit_log('user_context_pending_deleted')
        return True


def undo_context_change(change_id: str, scope: str = '') -> dict:
    with context_transaction(scope):
        path = context_changes_path(scope)
        data = read_json(path, default={})
        changes = list(data.get('changes') or []) if isinstance(data, dict) else []
        doc = load_context(scope)
        prep = _rb.call('profile', {
            'action': 'prepare_undo', 'change_id': change_id, 'changes': changes, 'doc': doc,
        })
        if prep['status'] == 'not_found':
            return {'undone': False, 'not_found': True}
        if prep['status'] == 'already_undone':
            return {'undone': True, 'already_undone': True}
        result = save_context_items(prep['next_items'], scope)
        write_json_atomic(path, {'version': 1, 'changes': prep['changes']})
        audit_log('user_context_change_undone', change_id=change_id)
        return {'undone': True, 'item': prep['restored'], **result}


def legacy_profile_body(scope: str = '') -> str:
    return _legacy_markdown(load_context(scope)['items'])


def deleted_context_items(scope: str = '') -> list[dict]:
    with context_transaction(scope):
        data = read_json(context_changes_path(scope), default={})
        changes = list(data.get('changes') or []) if isinstance(data, dict) else []
        return _rb.call('profile', {'action': 'extract_deleted', 'changes': changes})


def legacy_items_to_context(items: list[dict]) -> list[dict]:
    return _rb.call('profile', {'action': 'legacy_items_to_context', 'items': list(items or [])})


__all__ = [
    'CONTEXT_VERSION', 'CONTEXT_TYPES', 'CONTEXT_STATUSES', 'CONTEXT_STATUS_REASONS',
    'is_active_context_item', 'undo_legacy_context_inheritance',
    'ContextValidationError', 'ContextConflictError', 'load_context', 'context_status',
    'context_markdown', 'context_char_count', 'save_context_items', 'create_context_item',
    'update_context_item', 'delete_context_item', 'undo_context_change',
    'deleted_context_items', 'legacy_profile_body', 'legacy_items_to_context',
]

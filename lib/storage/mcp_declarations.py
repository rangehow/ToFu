"""Durable MCP wire declarations, not execution grants.

Wire zlib+RFC1924-base85 framing, slot validation, and v1->v2 slot compaction
run in pure Rust (`packages/tofu-storage-ops`).
"""
from __future__ import annotations

import copy
import json
import threading
import time
from typing import Any
import uuid

from lib.conversation_sync.settings_policy import (
    MCP_WIRE_DECLARATIONS_SETTING_KEY as SETTING_KEY,
    TOOL_WIRE_BASELINE_SETTING_KEY,
)
from lib.log import get_logger
from lib.mcp.declarations import MAX_DECLARATION_BYTES, MAX_DECLARATIONS as MAX_DECLARATIONS, validate_definitions
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage_contracts.tool_errors import MCPDeclarationError

logger = get_logger(__name__)

_MAX_CAS_ATTEMPTS = 8
_SLOT_VERSION = 2
_LEGACY_SLOT_VERSION = 1
_WIRE_FIELD = 'wireZlibBase85'
_LEGACY_WIRE_FIELD = 'wireJson'
_CATALOG_PAGE_LIMIT = 1000


def _map_mcp_error(error_type: str, message: str, _c: str | None = None, _d: Any = None) -> Exception | None:
    return MCPDeclarationError(message) if error_type in ('MCPDeclarationError', 'ValueError') else None


def _pack_wire(wire_text: str) -> str:
    return _ops_call('storage.mcp.pack_wire', {'wire_text': wire_text}, error_mapper=_map_mcp_error)


def _unpack_wire(packed) -> str:
    return _ops_call('storage.mcp.unpack_wire', {'packed': packed, 'max_bytes': MAX_DECLARATION_BYTES}, error_mapper=_map_mcp_error)


def _validated_slot(slot) -> dict:
    return _ops_call('storage.mcp.validate_slot', {'slot': slot}, error_mapper=_map_mcp_error)


def _valid_scope(user_id, conversation_id) -> str | None:
    if isinstance(user_id, bool) or not isinstance(user_id, int) or user_id < 1 or not isinstance(conversation_id, str) or not conversation_id.strip():
        return None
    return conversation_id.strip()


class MCPDeclarationStore:
    """Explicit-owner repository over conversation.get/settings.update."""

    def __init__(self, client=None):
        self._client = client

    def _storage(self):
        if self._client is not None:
            return self._client
        from lib.storage import get_storage_client
        return get_storage_client(write=True)

    @staticmethod
    def _identity(user_id, conversation_id):
        conv = _valid_scope(user_id, conversation_id)
        if conv is None:
            raise MCPDeclarationError('MCP declarations require owner and conversation')
        return {'ownerUserId': user_id, 'conversationId': conv}

    def _settings(self, identity):
        doc = self._storage().query('conversation.get', {'conv_id': identity['conversationId'], 'user_id': identity['ownerUserId'], 'derive_messages': False})
        if not doc:
            raise MCPDeclarationError('MCP declaration conversation is missing or not owned')
        settings = (doc.get('metadata') or {}).get('settings') or {}
        if not isinstance(settings, dict):
            raise MCPDeclarationError('Malformed conversation settings')
        return settings

    @staticmethod
    def _wire(settings, identity):
        if SETTING_KEY not in settings:
            return None
        wire = _ops_call('storage.mcp.extract_wire_text', {'slot': settings[SETTING_KEY], 'identity': identity, 'max_bytes': MAX_DECLARATION_BYTES}, error_mapper=_map_mcp_error)
        if wire is None:
            return None
        try:
            return validate_definitions(json.loads(wire))
        except (TypeError, ValueError) as exc:
            raise MCPDeclarationError('Malformed MCP declaration wire') from exc

    def get(self, *, user_id: int, conversation_id: str) -> list[dict] | None:
        identity = self._identity(user_id, conversation_id)
        try:
            return self._wire(self._settings(identity), identity)
        except MCPDeclarationError:
            raise
        except Exception as exc:
            raise MCPDeclarationError('MCP declaration read failed') from exc

    def freeze(self, definitions, *, user_id: int, conversation_id: str) -> list[dict]:
        return self._update(definitions, user_id=user_id, conversation_id=conversation_id)

    def reset(self, *, user_id: int, conversation_id: str) -> None:
        self._update(None, user_id=user_id, conversation_id=conversation_id, reset=True)

    def _replace_settings(self, identity, before, after) -> bool:
        result = self._storage().command('conversation.settings.update', {
            'conv_id': identity['conversationId'], 'user_id': identity['ownerUserId'],
            'updates': after, 'replace': True, 'expected_settings': before,
        }, f'mcp-declarations:{uuid.uuid4().hex}')
        if result.get('missing'):
            raise MCPDeclarationError('MCP declaration conversation disappeared')
        return bool(result.get('applied'))

    def _update(self, definitions, *, user_id, conversation_id, reset=False):
        identity = self._identity(user_id, conversation_id)
        candidate = None if reset else validate_definitions(definitions)
        try:
            for _ in range(_MAX_CAS_ATTEMPTS):
                before = self._settings(identity)
                current = None if reset else self._wire(before, identity)
                if not reset and current is not None:
                    return current
                after = copy.deepcopy(before)
                after[SETTING_KEY] = {'version': _SLOT_VERSION, **identity}
                if reset:
                    after[SETTING_KEY]['reset'] = True
                else:
                    after[SETTING_KEY][_WIRE_FIELD] = _pack_wire(json.dumps(candidate, ensure_ascii=False, allow_nan=False, separators=(',', ':')))
                if after == before:
                    return candidate
                if self._replace_settings(identity, before, after):
                    return copy.deepcopy(candidate)
            raise MCPDeclarationError('MCP declaration settings contention exhausted')
        except MCPDeclarationError:
            raise
        except Exception as exc:
            raise MCPDeclarationError('MCP declaration write failed') from exc

    def compact(self, *, user_id: int, conversation_id: str) -> bool:
        identity = self._identity(user_id, conversation_id)
        try:
            for _ in range(_MAX_CAS_ATTEMPTS):
                before = self._settings(identity)
                if SETTING_KEY not in before:
                    return False
                res = _ops_call('storage.mcp.compact_slot', {'slot': before[SETTING_KEY], 'max_bytes': MAX_DECLARATION_BYTES}, error_mapper=_map_mcp_error)
                if not res['changed']:
                    return False
                after = copy.deepcopy(before)
                after[SETTING_KEY] = res['slot']
                if self._replace_settings(identity, before, after):
                    return True
            raise MCPDeclarationError('MCP declaration settings contention exhausted')
        except MCPDeclarationError:
            raise
        except Exception as exc:
            raise MCPDeclarationError('MCP declaration compaction failed') from exc

    def _live_conversation_ids(self, user_id, should_stop):
        payload = {'user_id': user_id, 'catalog_page': True, 'include_messages': False, 'order_by': 'updated_at_desc', 'limit': _CATALOG_PAGE_LIMIT, 'before_id': '', 'settings_keys': []}
        while not should_stop():
            page = self._storage().query('conversation.list', payload) or {}
            headers = [item['metadata'] for item in page.get('items') or []]
            for h in headers:
                yield h['id']
            if not page.get('has_more') or not headers:
                return
            payload = dict(payload, before_updated_at=headers[-1]['updated_at'], before_id=headers[-1]['id'])

    def compact_legacy_slots(self, *, user_id: int, should_stop=lambda: False) -> dict:
        stats = {'scanned': 0, 'compacted': 0, 'failed': 0}
        for cid in self._live_conversation_ids(user_id, should_stop):
            if should_stop():
                break
            stats['scanned'] += 1
            try:
                stats['compacted'] += self.compact(user_id=user_id, conversation_id=cid)
            except MCPDeclarationError as exc:
                stats['failed'] += 1
                logger.warning('[MCPDeclarations] legacy slot kept for %s: %s', cid, exc)
        return stats


_compaction_lock = threading.Lock()
_compaction_stop: threading.Event | None = None
_compaction_thread: threading.Thread | None = None


def start_legacy_slot_compaction(*, user_id: int, store: MCPDeclarationStore | None = None) -> threading.Thread:
    global _compaction_stop, _compaction_thread
    owner_store = store or MCPDeclarationStore()
    with _compaction_lock:
        if _compaction_thread is not None and _compaction_thread.is_alive():
            return _compaction_thread
        stop = threading.Event()

        def _run() -> None:
            started = time.monotonic()
            try:
                stats = owner_store.compact_legacy_slots(user_id=user_id, should_stop=stop.is_set)
            except Exception as exc:
                logger.warning('[MCPDeclarations] legacy slot compaction aborted: %s', exc)
                return
            logger.info('[MCPDeclarations] legacy slot compaction %s in %.1fs', stats, time.monotonic() - started)

        thread = threading.Thread(target=_run, name='tofu-mcp-declaration-compaction', daemon=True)
        thread.start()
        _compaction_stop, _compaction_thread = stop, thread
        return thread


def stop_legacy_slot_compaction(*, timeout: float = 2.0) -> None:
    global _compaction_stop, _compaction_thread
    with _compaction_lock:
        stop, thread = _compaction_stop, _compaction_thread
        if stop is not None:
            stop.set()
        if thread is not None and thread.is_alive():
            thread.join(timeout=timeout)
        if thread is None or not thread.is_alive():
            _compaction_stop, _compaction_thread = None, None


def read_tool_wire_baseline(*, user_id: int, conversation_id: str, compaction_boundary: str = '', client=None) -> dict | None:
    conv = _valid_scope(user_id, conversation_id)
    if conv is None:
        return None
    try:
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client(write=False)
        doc = client.query('conversation.get', {'conv_id': conv, 'user_id': user_id, 'derive_messages': False})
        settings = (doc.get('metadata') or {}).get('settings') or {} if isinstance(doc, dict) else None
        if not isinstance(settings, dict) or TOOL_WIRE_BASELINE_SETTING_KEY not in settings:
            return None
        from lib.tools.gateway import validate_tool_wire_baseline
        return validate_tool_wire_baseline(settings[TOOL_WIRE_BASELINE_SETTING_KEY], owner_user_id=user_id, conversation_id=conv, compaction_boundary=compaction_boundary)
    except Exception as exc:
        logger.debug('[ToolWireBaseline] read skipped for conv=%s: %s', conv, exc)
        return None


def save_tool_wire_baseline(slot: dict | None, *, user_id: int, conversation_id: str, reset: bool = False, client=None) -> bool:
    conv = _valid_scope(user_id, conversation_id)
    if conv is None:
        return False
    try:
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client(write=True)
        for _ in range(_MAX_CAS_ATTEMPTS):
            doc = client.query('conversation.get', {'conv_id': conv, 'user_id': user_id, 'derive_messages': False})
            before = (doc.get('metadata') or {}).get('settings') or {} if isinstance(doc, dict) else None
            if not isinstance(before, dict):
                return False
            after = copy.deepcopy(before)
            if reset:
                if TOOL_WIRE_BASELINE_SETTING_KEY not in after:
                    return True
                after[TOOL_WIRE_BASELINE_SETTING_KEY] = {'version': 1, 'ownerUserId': user_id, 'conversationId': conv, 'reset': True}
            else:
                if not isinstance(slot, dict):
                    return False
                after[TOOL_WIRE_BASELINE_SETTING_KEY] = dict(slot)
            if after == before:
                return True
            res = client.command('conversation.settings.update', {'conv_id': conv, 'user_id': user_id, 'updates': after, 'replace': True, 'expected_settings': before}, f'tool-wire-baseline:{uuid.uuid4().hex}')
            if res.get('missing'):
                return False
            if res.get('applied'):
                return True
        return False
    except Exception as exc:
        logger.debug('[ToolWireBaseline] save skipped for conv=%s: %s', conv, exc)
        return False

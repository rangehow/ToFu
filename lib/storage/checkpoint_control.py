"""Shared instance-bound checkpoint negotiation over the selected transport.

Capability and control envelope validation execute in pure Rust (`packages/tofu-storage-ops`).
"""

import threading
import time

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import StorageError
from lib.storage.protocol import validate_finite_json_numbers


def _map_storage_error(error_type, message, code, detail):
    del detail
    if error_type == 'StorageError':
        return StorageError(code or 'database_protocol_error', message)
    return None


class CheckpointClientPort:
    def __init__(self, *, timeout, request_once, check_scope, is_closed):
        self.timeout = timeout
        self.request_once = request_once
        self.check_scope = check_scope
        self.is_closed = is_closed
        self._lock = threading.Lock()
        self._bindings = {}
        self._unavailable_binding = None
        self._closed = threading.Event()

    def close(self):
        self._closed.set()

    def _open(self, owner):
        if type(owner) is not int or not 0 < owner < 1 << 64:
            raise StorageError('database_forbidden', 'native checkpoint owner differs')
        self.check_scope(owner)
        if self._closed.is_set() or self.is_closed():
            raise StorageError('database_unavailable', 'native checkpoint client closed')

    def binding(self, owner, deadline_unix_ms):
        from tofu_db.generated_checkpoint_control import CAPABILITIES_OPERATION, TRANSPORT_FORMAT
        self._open(owner)
        remaining = min(self.timeout, deadline_unix_ms / 1000 - time.time())
        if remaining <= 0 or not self._lock.acquire(timeout=remaining):
            raise StorageError('database_timeout', 'checkpoint binding deadline elapsed')
        try:
            self._open(owner)
            if self._unavailable_binding is not None:
                return self._unavailable_binding
            if owner not in self._bindings:
                if deadline_unix_ms / 1000 <= time.time():
                    raise StorageError('database_timeout', 'checkpoint binding deadline elapsed')
                result = self.request_once(CAPABILITIES_OPERATION, {}, owner, deadline_unix_ms)
                try:
                    checked = _ops_call(
                        'storage.checkpoint_control.validate_capabilities',
                        {'result': result, 'transport_format': TRANSPORT_FORMAT},
                        error_mapper=_map_storage_error,
                    )
                except (TypeError, ValueError) as exc:
                    raise StorageError('database_protocol_error', 'invalid checkpoint capability response') from exc
                self._open(owner)
                binding = (checked['runtime_id'], checked['maximum_response_bytes'], checked['available'])
                if not checked['available']:
                    self._unavailable_binding = binding
                    return binding
                self._bindings[owner] = binding
            return self._bindings[owner]
        finally:
            self._lock.release()

    def available(self, *, user_id):
        return self.binding(user_id, int((time.time() + self.timeout) * 1000))[2]

    def control(self, operation, payload, *, user_id, deadline_unix_ms, response_bytes):
        from tofu_db.generated_checkpoint_control import CONTROL_OPERATION, FORMAT, OPERATIONS, TRANSPORT_FORMAT
        try:
            _ops_call(
                'storage.checkpoint_control.validate_control',
                {
                    'stage': 'admission',
                    'operation': operation if isinstance(operation, str) else None,
                    'operations': list(OPERATIONS),
                    'payload': {} if isinstance(payload, dict) else None,
                    'response_bytes': response_bytes,
                    'deadline_unix_ms': deadline_unix_ms,
                },
                error_mapper=_map_storage_error,
            )
        except (TypeError, ValueError) as exc:
            raise StorageError('database_protocol_error', 'invalid checkpoint control admission') from exc
        validate_finite_json_numbers(payload)
        runtime_id, _maximum_response, available = self.binding(user_id, deadline_unix_ms)
        if not available:
            raise StorageError('database_unsupported', 'selected authority lacks durable native checkpoint control')
        if deadline_unix_ms / 1000 <= time.time():
            raise StorageError('database_timeout', 'checkpoint deadline elapsed before effects')
        self._open(user_id)
        result = self.request_once(
            CONTROL_OPERATION,
            dict(format=TRANSPORT_FORMAT, runtime_id=runtime_id, operation=operation,
                 payload=payload, response_bytes=response_bytes),
            user_id, deadline_unix_ms,
        )
        self._open(user_id)
        try:
            _ops_call(
                'storage.checkpoint_control.validate_control',
                {'stage': 'response', 'result': result, 'format': FORMAT},
                error_mapper=_map_storage_error,
            )
        except (TypeError, ValueError) as exc:
            raise StorageError('database_protocol_error', 'invalid checkpoint control response') from exc
        return result

"""Application-facing storage.v2 client over the embedded Tofu-DB transport.

This is :class:`lib.storage.v2_client.StorageV2Client` with its session
connector replaced by an in-process adapter over
``tofu_db.embedded.EmbeddedRuntime`` (the cffi handle over ``libtofu_db.so``;
``packages/tofu-db/src/embed.rs``). The Rust client still owns the pool,
replay classification, deadline and committed-event rules; the adapter is the
only Python transport, because the runtime handle's lifetime belongs to the
supervisor.

Two embedded capabilities are transport ports rather than semantic operations,
so they stay on the runtime handle here:

* ``commit_watch`` is an engine wait primitive (``embed_commit_watch.rs``),
  not a ``server::dispatch_one_request`` operation;
* ``checkpoint_control`` negotiates against the embedded engine's native
  checkpoint store.

Neither adds a retry loop or a second client; both are one transport call plus
the stable :class:`~lib.storage.errors.StorageError` mapping.
"""

from __future__ import annotations

from typing import Any

from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client
from tofu_db.embedded import EmbeddedRuntime, EmbeddedTransportError

_PAYLOAD_TOO_LARGE = 'exceeds the storage.v2 payload'


def _transport_failure(message: str, *, payload_too_large: bool = False) -> dict[str, Any]:
    """The daemon-shaped envelope for one refused embedded transport call."""
    if payload_too_large:
        # The engine's request-size admission rejected the same bytes the
        # framed daemon's per-operation bound rejects. A deterministic,
        # caller-correctable boundary failure, never retryable availability.
        return {
            'status': 1, 'payload': None,
            'error_code': 'storage_payload_too_large',
            'error_message': message,
            'retryable': False,
        }
    return {
        'status': 1, 'payload': None,
        'error_code': 'database_unavailable',
        'error_message': message,
        'retryable': True,
    }


def _normalize_envelope(envelope: dict[str, Any]) -> dict[str, Any]:
    """Map the FFI's ``status == -1`` transport leg onto the stable taxonomy."""
    if int(envelope.get('status') or 0) != -1:
        return envelope
    message = str(envelope.get('error_message') or envelope.get('error_code') or '')
    if _PAYLOAD_TOO_LARGE in message:
        return _transport_failure(
            f'embedded storage request rejected before dispatch: {message}',
            payload_too_large=True)
    return _transport_failure(
        f'embedded storage authority is unavailable: {message}')


class _EmbeddedSessionAdapter:
    """One cheap session facade over the shared runtime handle.

    The wire deadline travels inside the request (the engine answers
    ``deadline_elapsed`` exactly like the daemon), so ``set_timeout`` has no
    socket to configure. ``probe_liveness`` lets the inherited pool retire
    adapters after the runtime closes instead of lending out a dead handle.
    """

    __slots__ = ('_runtime',)

    def __init__(self, runtime: EmbeddedRuntime):
        self._runtime = runtime

    def set_timeout(self, _seconds: float) -> None:
        pass

    def probe_liveness(self) -> bool:
        return not self._runtime.closed

    def request(
        self,
        operation: str,
        body: dict[str, Any],
        command_id: str | None,
        deadline_unix_ms: int,
    ) -> dict[str, Any]:
        try:
            envelope = self._runtime.execute_json(
                operation,
                body,
                command_id=command_id,
                deadline_unix_ms=deadline_unix_ms,
            )
        except EmbeddedTransportError as exc:
            # Handle closed or response-framing failure: availability, not an
            # engine verdict. Replay safety stays with the Rust client.
            return _transport_failure(
                f'embedded storage authority is unavailable: {exc}')
        except (ValueError, TypeError) as exc:
            # The engine decoded a response the local codec cannot carry:
            # the former in-process client contained it as a protocol error.
            return {
                'status': 1, 'payload': None,
                'error_code': 'database_protocol_error',
                'error_message': (
                    f'embedded storage codec failure: '
                    f'{type(exc).__name__}: {exc}'),
                'retryable': False,
            }
        return _normalize_envelope(dict(envelope))

    def request_many(
        self,
        requests: list[tuple[str, dict[str, Any]]],
        deadline_unix_ms: int,
    ) -> list[dict[str, Any]]:
        """In-process calls have no round trip to share: run each in turn."""
        return [
            self.request(operation, body, None, deadline_unix_ms)
            for operation, body in requests
        ]

    def close(self) -> None:
        # The supervisor owns the runtime lifecycle; the pool facade holds
        # no per-session resource.
        pass


class _Response:
    """``StorageV2Response``-shaped view of one daemon-shaped JSON envelope."""

    __slots__ = ('status', 'error_code', 'error_message', 'retryable', '_payload')

    def __init__(self, envelope: dict[str, Any]):
        self.status = int(envelope.get('status') or 0)
        self.error_code = envelope.get('error_code')
        self.error_message = envelope.get('error_message')
        self.retryable = bool(envelope.get('retryable'))
        self._payload = envelope.get('payload')

    def json(self) -> Any:
        return self._payload


class EmbeddedStorageV2Client(StorageV2Client):
    """``StorageV2Client`` whose sessions execute in-process.

    The ``(host, port)`` identity is inert — nothing is ever dialed; it only
    satisfies the inherited loopback-only constructor contract. The embedded
    runtime must outlive this client (the supervisor closes it after
    ``close()`` here drains the native pool).
    """

    def __init__(
        self,
        runtime: EmbeddedRuntime,
        secret: bytes,
        *,
        owner_id: int,
        tenant_id: int | None,
        timeout: float = 5.0,
        read_attempts: int = 3,
        session_pool_size: int | None = None,
    ):
        self._embedded_runtime = runtime
        self._adapter = _EmbeddedSessionAdapter(runtime)
        super().__init__(
            '127.0.0.1',
            0,
            secret,
            owner_id=owner_id,
            tenant_id=tenant_id,
            timeout=timeout,
            read_attempts=read_attempts,
            session_pool_size=session_pool_size,
            _transport_adapter=self._adapter,
        )

    @property
    def endpoint(self) -> tuple[str, int]:
        return ('embedded', 0)

    def _embedded_watch(self, operation, cursor, deadline_unix_ms, cancellation):
        if self._closed:
            raise StorageError(
                'database_unavailable', 'native commit watch client closed')
        try:
            envelope = self._embedded_runtime.commit_watch(
                operation, cursor,
                deadline_unix_ms=int(deadline_unix_ms),
                cancellation=cancellation,
            )
        except EmbeddedTransportError as error:
            raise StorageError(
                'database_unavailable', 'embedded commit watch failed',
                True) from error
        response = _Response(_normalize_envelope(dict(envelope)))
        if response.status != 0:
            raise self._storage_error(response, operation)
        return response.json()

    @staticmethod
    def _storage_error(response: _Response, operation: str) -> StorageError:
        return StorageError(
            str(response.error_code or 'database_internal'),
            str(response.error_message or 'embedded storage request failed'),
            bool(response.retryable),
            None,
            operation_id=operation,
        )

    def worker_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        from lib.storage.generated_worker_control import WATCH_OPERATION
        return self._embedded_watch(
            WATCH_OPERATION, cursor, deadline_unix_ms, cancellation)

    def conversation_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        from lib.storage.generated_worker_control import CONVERSATION_WATCH_OPERATION
        return self._embedded_watch(
            CONVERSATION_WATCH_OPERATION, cursor, deadline_unix_ms, cancellation)

    def native_checkpoint_available(self, *, user_id: int) -> bool:
        """Read-only capability check on the selected authority; no fallback/open."""
        if type(user_id) is not int or user_id != self._owner_id:
            raise StorageError(
                'authority_scope_mismatch', 'native checkpoint owner differs')
        if self._closed:
            raise StorageError(
                'database_unavailable', 'native checkpoint client closed')
        return (not self._embedded_runtime.closed
                and self._embedded_runtime.checkpoint_supported)

    def native_checkpoint_control(
        self, operation: str, payload: dict[str, Any], *,
        user_id: int, deadline_unix_ms: int, response_bytes: int,
    ) -> dict[str, Any]:
        if not self.native_checkpoint_available(user_id=user_id):
            raise StorageError(
                'database_unsupported',
                'selected authority lacks native checkpoint control')
        try:
            return self._embedded_runtime.checkpoint_control(
                operation, payload,
                deadline_unix_ms=int(deadline_unix_ms),
                response_bytes=int(response_bytes))
        except EmbeddedTransportError as error:
            raise StorageError(
                'database_unavailable', 'native checkpoint transport failed',
                True) from error


__all__ = ['EmbeddedStorageV2Client']

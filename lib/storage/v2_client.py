"""Application-facing storage.v2 client for the native Tofu-DB backend.

This module is the Python boundary, not a second client. Transport, session
pooling, replay classification, backoff, deadlines, commit watches and
checkpoint control live in ``packages/tofu-storage-client`` and are reached
through the compiled ``tofu_storage_client`` extension; the only Python
transport left is the supervisor-owned embedded engine adapter in
:mod:`lib.storage.v2_embedded_client`. See ``docs/RUST_REWRITE_EVIDENCE.md``,
"Phase 3a".

What stays here, because it is a process-local owner rather than transport
state:

* credential redaction before a command is dispatched
  (``lib.tool_results.credential_redaction``, the Python oracle);
* committed-event publication and wake hints (``lib.storage.commit_events``);
* latency/metrics recording, retry logging and slow-wait presentation;
* readiness formatting (``eventBatchComposition``) and the frame-admission
  hand-off the resource controller binds;
* the asyncio guard: a call on an event-loop thread keeps its attempt bound
  instead of parking the loop on the authority's liveness.

The public surface and the :class:`StorageError` taxonomy are unchanged.
"""

from __future__ import annotations

import asyncio
import logging
import threading
import uuid
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from lib.log import get_logger, log_event, log_fields
from lib.storage._v2_native import load_native_client
from lib.storage.commit_events import publish_committed_events, publish_committed_operation
from lib.storage.deadline_policy import observe_storage_service
from lib.storage.errors import StorageError
from lib.storage.event_composition import EventBatchCompositionBudget, native_event_batch_composition_budget
from lib.storage.frame_admission import FrameByteAdmission, process_response_frame_admission
from lib.storage.protocol import materialize_json_mappings, validate_finite_json_numbers
from lib.storage.retry import observe_storage_wait
from lib.storage.retry_log import RetryLogThrottle, retry_log_throttle
from lib.tool_results.credential_redaction import redact_value as redact_known_credentials

logger = get_logger(__name__)

# A successful call this slow is authority pressure that no retry or error
# surfaced. Exact counts stay in tofu_storage_rpc_seconds; the WARNING adds
# the caller identity, at most once per operation per throttle interval.
SLOW_RPC_WARN_SECONDS = 2.0
_slow_rpc_log_throttle = RetryLogThrottle()


class _ConnectionClosedError(StorageError):
    """Compatibility alias for the former Python transport classification.

    The Rust client reports a frame-boundary close as a retryable
    ``database_unavailable`` with its connection-closed replay proof; policy
    oracles and older tests still import this name to script that answer.
    """

    __slots__ = ()


def _record_elapsed_rpc(kind: str, operation: str, elapsed: float,
                        outcome: str, code: str = '') -> None:
    """Best-effort latency record; metrics must never break the RPC path."""
    try:
        from lib.observability import record_storage_rpc
        record_storage_rpc(kind, operation, elapsed, outcome, code=code)
    except Exception as _e:  # pragma: no cover - observability is optional
        logger.debug('record rpc failed: %s', _e)


def _warn_slow_rpc(kind: str, operation: str, elapsed: float, attempts: int,
                   command_id: str | None) -> None:
    """Correlate one slow success via the ambient request/task log context."""
    if elapsed < SLOW_RPC_WARN_SECONDS:
        return
    try:
        if not _slow_rpc_log_throttle.allow(f'v2:slow:{kind}:{operation}'):
            return
        ambient = log_fields()
        elapsed_ms = int(elapsed * 1000)
        log_event(logger, logging.WARNING, 'storage_rpc_slow',
                  'storage.v2 slow %s %s succeeded elapsedMs=%d attempts=%d '
                  'task=%s conv=%s',
                  kind, operation, elapsed_ms, attempts,
                  ambient.get('task_id') or '-', ambient.get('conversation_id') or '-',
                  kind=kind, operation=operation, elapsed_ms=elapsed_ms,
                  attempts=attempts, command_id=command_id or '')
    except Exception as error:  # pragma: no cover - logging is best effort
        logger.debug('slow rpc warning dropped: %s', type(error).__name__)


def _admitted(payload: Mapping[str, Any] | None) -> Mapping[str, Any] | None:
    """Reject values JSON cannot represent before any transport is borrowed.

    The shared admission owner raises the stable ``database_protocol_error``;
    the Rust boundary would otherwise turn a NaN into a raw ``ValueError``.
    """
    if payload is not None:
        payload = materialize_json_mappings(payload)
        validate_finite_json_numbers(payload)
    return payload


def _storage_error_from_native(error: BaseException) -> StorageError:
    """Map the extension's classified failure onto the stable taxonomy."""
    native_code = str(getattr(error, 'code', '') or 'database_internal')
    return StorageError(
        native_code,
        str(error) or 'storage.v2 request failed',
        bool(getattr(error, 'retryable', False)),
        getattr(error, 'retry_after_ms', None),
        operation_id=str(getattr(error, 'operation_id', '') or ''),
        request_not_dispatched=bool(
            getattr(error, 'request_not_dispatched', False)),
        wire_code=str(getattr(error, 'wire_code', '') or ''),
    )


class _Observer:
    """The Python owner of metrics, retry logging and commit publication.

    The extension calls these on the RPC's thread. ``rpc``/``retry``/
    ``slow_wait`` may never break the call; a post-commit publication failure
    propagates after the command returns (the extension re-raises it), exactly
    as the former in-process client published before returning.
    """

    __slots__ = ()

    def rpc(self, kind: str, operation: str, elapsed: float, outcome: str,
            code: str, command_id: str | None, attempts: int) -> None:
        try:
            _record_elapsed_rpc(kind, operation, elapsed, outcome, code)
            # The health lane is a bounded supervision probe, not authority
            # service time: the former client recorded the RPC but never fed
            # its deadline window or the slow-RPC warning.
            if outcome == 'success' and kind != 'health':
                observe_storage_service(kind, operation, elapsed)
                _warn_slow_rpc(kind, operation, elapsed, attempts, command_id)
        except Exception as error:  # pragma: no cover - observers never break calls
            logger.debug('storage observer rpc failed: %s', type(error).__name__)

    def retry(self, notice: Mapping[str, Any]) -> None:
        try:
            error = notice.get('error')
            code = getattr(error, 'code', '') or ''
            if retry_log_throttle().allow(f"v2:{notice.get('kind')}:{notice.get('operation')}"):
                logger.warning(
                    'storage.v2 retrying %s %s (attempt %d/%s) in %.2fs '
                    'after %s, waiting %.1fs so far: %s',
                    notice.get('kind'), notice.get('operation'),
                    notice.get('next_attempt'), notice.get('attempt_cap') or
                    'while the authority is alive', float(notice.get('pause') or 0.0),
                    code, float(notice.get('waited') or 0.0),
                    str(error)[:160])
        except Exception as logging_error:  # pragma: no cover
            logger.debug('storage retry log dropped: %s', type(logging_error).__name__)

    def slow_wait(self, error: BaseException) -> None:
        try:
            observe_storage_wait(error)
        except Exception as wait_error:  # pragma: no cover
            logger.debug('storage slow wait dropped: %s', type(wait_error).__name__)

    def committed_events(self, events: list[Any]) -> None:
        publish_committed_events(events)

    def committed_operation(self, operation: str) -> None:
        publish_committed_operation(operation)


class _PoolView:
    """Read-only compatibility view of the native pool counters.

    The pool itself lives in Rust. Only the public counters survive here; no
    caller acquires or releases a session through Python any more.
    """

    __slots__ = ('_client',)

    def __init__(self, client: StorageV2Client) -> None:
        self._client = client

    def resource_snapshot(self) -> dict[str, int]:
        return self._client.resource_snapshot()


class StorageV2Client:
    """Synchronous ``StorageClient``-compatible client over storage.v2.

    Construction resolves the native extension and fails closed when it is
    absent. Every RPC, watch and checkpoint control is one call into the Rust
    client; this class only adapts Python owners around it.
    """

    def __init__(
        self,
        host: str,
        port: int,
        secret: bytes,
        *,
        owner_id: int,
        tenant_id: int | None,
        timeout: float = 5.0,
        read_attempts: int = 3,
        session_pool_size: int | None = None,
        response_frame_admission: FrameByteAdmission | None = None,
        _transport_adapter: Any = None,
    ):
        if host not in {'127.0.0.1', 'localhost', '::1'}:
            raise ValueError('storage.v2 is loopback-only')
        if not 32 <= len(secret) <= 256:
            raise ValueError('storage.v2 secret must contain 32..256 bytes')
        if owner_id <= 0 or (tenant_id is not None and tenant_id <= 0):
            raise ValueError('storage.v2 owner/tenant IDs must be positive')
        self._host = host
        self._port = int(port)
        self._secret = bytes(secret)
        self._owner_id = int(owner_id)
        self._tenant_id = tenant_id if tenant_id is None else int(tenant_id)
        self._timeout = max(0.05, float(timeout))
        self._read_attempts = max(1, int(read_attempts))
        self._native_module = load_native_client()
        native_type = self._native_module.StorageV2Client
        if _transport_adapter is None:
            self._native = native_type(
                host, self._port, self._secret,
                owner_id=self._owner_id, tenant_id=self._tenant_id,
                timeout=self._timeout, read_attempts=self._read_attempts,
                session_pool_size=session_pool_size,
            )
        else:
            self._native = native_type.with_python_transport(
                host, self._port, self._secret, _transport_adapter,
                owner_id=self._owner_id, tenant_id=self._tenant_id,
                timeout=self._timeout, read_attempts=self._read_attempts,
                session_pool_size=session_pool_size,
            )
        self._native.set_observer(_Observer())
        self._readiness_lock = threading.Lock()
        self._readiness_budget: dict[str, Any] = {}
        self._event_composition_budget: EventBatchCompositionBudget | None = None
        # The process-wide in-flight response budget, shared with the
        # storage.v1 client. The native transport no longer consumes it, but
        # the resource controller still binds the process budget through this
        # port.
        self._response_frame_admission = (
            response_frame_admission
            if response_frame_admission is not None
            else process_response_frame_admission()
        )
        self._recovery_resolver: Callable[[float], StorageV2Client] | None = None
        self._pending = threading.local()
        self._closed = False

    # ── Construction and lifecycle ──────────────────────────────────────
    @property
    def request_timeout_seconds(self) -> float:
        """Configured per-request I/O policy shared by native transport ports."""
        return self._timeout

    @property
    def endpoint(self) -> tuple[str, int]:
        return (self._host, self._port)

    @property
    def _pool(self) -> _PoolView:
        """Compatibility view for callers that only read pool counters."""
        return _PoolView(self)

    def close(self) -> None:
        """Close every idle session and the health lane; idempotent."""
        self._closed = True
        self._native.close()

    def __del__(self) -> None:  # best-effort GC teardown; close() is explicit
        try:
            self._native.close()
        except Exception as _e:
            logger.debug('finalize client failed: %s', _e)

    def bind_runtime_recovery(
            self, resolve: Callable[[float], StorageV2Client]) -> None:
        """Bind the selected runtime's liveness witness before publication.

        ``resolve(pause)`` waits out one backoff pause and returns the ready
        generation, or raises once the authority is proven down or the runtime
        is stopping. Only ordinary replay-safe calls use this port. Health
        supervision and instance-bound checkpoint control keep their original
        handle.
        """
        self._recovery_resolver = resolve

        def native_resolve(pause: float):
            try:
                candidate = resolve(pause)
            except BaseException as error:
                self._pending.error = error
                raise
            if not isinstance(candidate, StorageV2Client):
                raise TypeError(
                    'storage recovery must return a StorageV2Client')
            return candidate._native

        self._native.bind_runtime_recovery(native_resolve)

    # ── Readiness and resource policy ───────────────────────────────────
    def resource_snapshot(self) -> dict[str, int]:
        return dict(self._native.resource_snapshot())

    def resource_frame_admission(self):
        return self._response_frame_admission

    def resize_resource_capacity(self, capacity: int) -> None:
        ceiling = int(self._native.resource_snapshot()['ceiling'])
        if type(capacity) is not int or not 1 <= capacity <= ceiling:
            raise ValueError('storage capacity exceeds selected authority budget')
        self._native.resize_resource_capacity(capacity)

    def set_readiness_budget(self, budget: Mapping[str, Any] | None) -> None:
        """Record the daemon's credential-free readiness ``resourceBudget``.

        The supervisor captures this from the storage.ready envelope so
        ``health()``/``metrics()`` can report the probe-derived budgets without
        a storage RPC. Only aggregate numbers/booleans are accepted.
        """
        recorded = dict(budget or {})
        try:
            composition = native_event_batch_composition_budget(
                recorded.get('eventBatchComposition'))
        except Exception as diagnostic_error:
            logger.debug('set_readiness_budget failure handled: %s',
                         type(diagnostic_error).__name__)
            composition = None
        with self._readiness_lock:
            self._readiness_budget = recorded
            self._event_composition_budget = composition
        self._native.set_readiness_budget(recorded)

    def event_batch_composition_budget(self) -> EventBatchCompositionBudget | None:
        """Read only the native format declaration cached at daemon readiness."""
        with self._readiness_lock:
            return self._event_composition_budget

    # ── Call boundary ───────────────────────────────────────────────────
    def _waits_while_alive(self, kind: str) -> bool:
        """Whether a transient failure of this call waits on authority liveness.

        Only a runtime-bound client has a liveness witness. Metrics observe the
        authority and must answer while it is slow, and a thread running an
        asyncio event loop must never park on storage; both keep the attempt
        bound.
        """
        if self._recovery_resolver is None or kind not in ('query', 'command'):
            return False
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return True
        if retry_log_throttle().allow('v2:event-loop-call'):
            logger.warning(
                'storage.v2 call on an event-loop thread keeps its attempt '
                'bound instead of waiting for the authority; move it off the loop')
        return False

    def _invoke(self, method_name: str, *args: Any, cancellation=None,
                **kwargs: Any) -> Any:
        """Call the extension, preserving cancellation and Python owner errors."""
        self._pending.error = None
        method = getattr(self._native, method_name)
        try:
            if cancellation is None:
                result = method(*args, **kwargs)
            else:
                token = self._native_module.Cancellation()
                with cancellation.bind(token.cancel):
                    result = method(*args, cancellation=token, **kwargs)
        except self._native_module.StorageClientError as error:
            pending = getattr(self._pending, 'error', None)
            self._pending.error = None
            if pending is not None:
                raise pending from None
            raise _storage_error_from_native(error) from None
        except (TypeError, ValueError) as error:
            # A payload/response value JSON cannot carry is the same codec
            # class the former in-process client raised, never a raw builtin.
            raise StorageError(
                'database_protocol_error',
                f'storage.v2 codec failure: {type(error).__name__}: {error}',
            ) from error
        except OSError as error:
            # A caller cancelled before dispatch: the binding refuses to lend
            # a connection. The former client classified the same refusal as
            # a retryable pre-dispatch unavailability.
            raise StorageError(
                'database_unavailable',
                'storage.v2 request cancelled before dispatch: authority unavailable',
                True,
                100,
                request_not_dispatched=True,
            ) from error
        pending = getattr(self._pending, 'error', None)
        self._pending.error = None
        if pending is not None:
            raise pending
        self._native.raise_observer_error()
        return result

    # ── Semantic operations ─────────────────────────────────────────────
    def query(
        self,
        operation: str,
        payload: Mapping[str, Any] | None = None,
        deadline: float | None = None,
        *,
        cancellation=None,
    ) -> Any:
        return self._invoke(
            'query', operation, _admitted(payload), deadline,
            cancellation=cancellation,
            wait_for_authority=self._waits_while_alive('query'))

    def query_many(
        self,
        requests: Sequence[tuple[str, Mapping[str, Any] | None]],
        deadline: float | None = None,
    ) -> list[Any]:
        """Reads answered by one pipelined exchange on one pooled session.

        Element ``i`` is what ``query(*requests[i])`` returns, or the
        ``StorageError`` it raises. The native client answers each read on its
        own and re-reads transient/unanswered ones through ``query``.
        """
        admitted = [(operation, _admitted(payload)) for operation, payload in requests]
        outcomes = self._invoke(
            'query_many', admitted, deadline,
            wait_for_authority=self._waits_while_alive('query'))
        native_error = self._native_module.StorageClientError
        return [
            _storage_error_from_native(outcome)
            if isinstance(outcome, native_error) else outcome
            for outcome in outcomes
        ]

    def send_query_many(
        self,
        requests: Sequence[tuple[str, Mapping[str, Any] | None]],
        deadline: float | None = None,
    ):
        """Decline the split half-exchange; callers use ``query_many``.

        The Rust client has no split send/receive seam (Phase 3a: "not ported,
        adds no behaviour a Rust caller needs"), so this returns ``None`` as a
        client without ``send_many`` always did; the port then sends the whole
        exchange through ``query_many``.
        """
        return None

    def command(
        self,
        operation: str,
        payload: Mapping[str, Any] | None,
        command_id: str | None,
        priority: str = 'user',
        deadline: float | None = None,
    ) -> Any:
        # Redaction stays the Python oracle's job and runs before dispatch;
        # the extension's command entry accepts the already-redacted payload
        # (its own `command` still refuses one without an installed redactor).
        if command_id is None:
            command_id = f'{operation}:{uuid.uuid4().hex}'
        redacted = _admitted(redact_known_credentials(
            payload, owner_user_id=self._owner_id))
        return self._invoke(
            'command', operation, redacted, command_id, priority, deadline,
            wait_for_authority=self._waits_while_alive('command'))

    def health(self, deadline: float | None = 2.0) -> Any:
        """Daemon-reported health, or the ``conversation.count`` fallback."""
        return self._invoke('health', deadline)

    def metrics(self, deadline: float | None = 2.0) -> Any:
        """Daemon-reported engine metrics plus the readiness budgets."""
        return self._invoke('metrics', deadline)

    def maintenance(
        self,
        operation: str,
        payload: Mapping[str, Any] | None = None,
        deadline: float | None = 30.0,
    ) -> Any:
        return self._invoke('maintenance', operation, _admitted(payload), deadline)

    def worker_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        """Wait for committed worker changes without a semantic DB read."""
        return self._invoke('worker_watch', cursor, int(deadline_unix_ms),
                            cancellation=cancellation)

    def conversation_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        """Wait for committed conversation changes without a semantic DB read."""
        return self._invoke('conversation_watch', cursor, int(deadline_unix_ms),
                            cancellation=cancellation)

    def _checkpoint_scope(self, user_id: Any) -> int:
        """Only the authenticated owner's exact int identity may bind."""
        if type(user_id) is not int or user_id != self._owner_id:
            raise StorageError(
                'database_forbidden', 'native checkpoint owner differs')
        return user_id

    def native_checkpoint_available(self, *, user_id: int) -> bool:
        owner = self._checkpoint_scope(user_id)
        return bool(self._invoke('native_checkpoint_available', owner))

    def native_checkpoint_control(
        self, operation: str, payload: dict[str, Any], *,
        user_id: int, deadline_unix_ms: int, response_bytes: int,
    ) -> dict[str, Any]:
        owner = self._checkpoint_scope(user_id)
        # The transport's admission bounds reject before any binding probe.
        if (not isinstance(operation, str) or not isinstance(payload, dict)
                or type(deadline_unix_ms) is not int
                or not 0 < deadline_unix_ms <= (1 << 64) - 1
                or type(response_bytes) is not int
                or not 0 < response_bytes <= (1 << 63) - 1):
            raise StorageError(
                'database_protocol_error',
                'invalid checkpoint control admission')
        return self._invoke(
            'native_checkpoint_control', operation, _admitted(payload),
            user_id=owner, deadline_unix_ms=deadline_unix_ms,
            response_bytes=response_bytes)


__all__ = ['StorageV2Client']

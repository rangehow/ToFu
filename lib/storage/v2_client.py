"""Application-facing storage.v2 client for the native Tofu-DB backend.

This is the ``StorageClient``-compatible surface the repositories and services
already consume, backed directly by a ``tofu-db serve`` process over its
authenticated storage.v2 protocol (no Python sidecar in the hot path). The
wire codec is the single shared implementation in
``tofu_db/wire.py`` (also used by the migration importer and the
semantic differential gate); this module only adapts its session/response
model to the synchronous ``query``/``command``/``health``/``metrics``/
``maintenance`` interface and the stable :class:`StorageError` taxonomy the
application already handles.

Protocol source of truth: ``contracts/storage_v2.json`` and
``packages/tofu-db/src/daemon.rs`` / ``server.rs``. The operation catalog the
application issues is frozen in ``contracts/storage_operations_v1.json`` and is
served 1:1 by tofu-db's semantic executor.
"""

from __future__ import annotations

import asyncio
import itertools
import logging
import random
import threading
import time
import uuid
from collections.abc import Callable, Mapping, Sequence
from typing import Any

from lib.tool_results.credential_redaction import redact_value as redact_known_credentials
from lib.log import get_logger, log_event, log_fields
from lib.storage.commit_events import publish_committed_events, publish_committed_operation
from lib.storage.deadline_policy import observe_storage_service
from lib.storage.errors import StorageError
from lib.storage.event_composition import EventBatchCompositionBudget, native_event_batch_composition_budget
from lib.storage.frame_admission import (
    FrameByteAdmission,
    process_response_frame_admission,
)
from lib.storage.retry import observe_storage_wait
from lib.storage.retry_log import RetryLogThrottle, retry_log_throttle
from lib.storage.v2_semantics import application_notice, application_result, request_payload
from lib.storage.protocol import validate_operation
from lib.storage.session_pool import SessionPool as _SessionPool

logger = get_logger(__name__)

from scripts.generated_storage_operations import STORAGE_SCHEMA_VERSION
from tofu_db.generated_v2 import MAX_COMMIT_NOTICE_KEYS, COMMITTED_EVENTS_CONTRACT
from tofu_db.wire import (
    StorageV2AdmissionRejected,
    StorageV2ConnectionClosedError,
    StorageV2Error,
    StorageV2ProtocolError,
    StorageV2Session,
)


# Native queries replay freely; commands preserve their receipt identity
# across classified transient failures. Protocol/integrity failures and the
# instance-bound checkpoint port never enter this ordinary semantic retry loop.
# A runtime-bound client waits these failures out while its supervised
# authority is alive, with no aggregate time window: the runtime's liveness
# verdict ends the wait, never elapsed time (docs/STORAGE.md, "Client retry
# contract"). A client without that witness (standalone tools and tests), a
# metrics observer and a call on an event-loop thread keep an attempt bound:
# _BUSY_COMMAND_ATTEMPTS for a busy command, read_attempts otherwise. Busy is
# flow control, not failure, and its backoff starts fine-grained: rotation
# install windows are millisecond-scale, so a 10 ms first retry turns an
# invisible wait into a p99 event.
_RETRYABLE_CODES = {'database_timeout', 'database_busy', 'database_unavailable'}
_BUSY_COMMAND_ATTEMPTS = 16
_BUSY_COMMAND_BASE_DELAY_S = 0.002
_BUSY_COMMAND_MAX_DELAY_S = 0.250

# Availability-class failures (starved/unreachable authority, pool admission
# exhaustion) escalate beyond the flat ``retry_after_ms`` hint: that hint is
# tuned for a healthy authority's millisecond blips. Against a starved
# authority every retry re-pays the full execution window, and a fleet of
# caller threads re-attempting at 50–100 ms spacing is the storm that keeps
# the authority starved (2026-09-22 cgroup memory-pressure incident: the
# supervisor withheld recycling while 120 sync threads retry-spun the
# pool). The FIRST retry keeps the server hint — a healthy blip pays nothing
# — and consecutive failures of these (all availability-class) codes space
# out exponentially with jitter up to the cap. Busy COMMANDS keep their own
# finer WAL-rotation schedule above.
_AVAILABILITY_BACKOFF_BASE_S = 0.5
_AVAILABILITY_BACKOFF_CAP_S = 8.0

# A runtime-bound call waits out a live authority, but not forever. The
# 2026-11-07 authority hold that motivated the liveness wait lasted 121.6 s;
# the worst successful replay observed in the 2026-12-02 local log window took
# 501.4 s across 40 attempts. 600 s keeps every observed recovery and only ends
# a pathological wait, as a retryable database_timeout whose message names the
# operation, attempts, elapsed time and last failure. Set to None to restore
# the pre-guardrail unbounded wait (rollback seam; no env/config).
_LIVE_AUTHORITY_RETRY_BUDGET_S: float | None = 600.0

# A pipelined read whose answer is still to be decided (``query_many``).
_UNANSWERED = object()

# tofu-db's semantic executor emits storage.v1 error codes directly, except
# for these v2-specific classifications, which map onto the stable taxonomy.
_V2_TO_STORAGE_CODE = {
    'authority_scope_mismatch': 'database_forbidden',
    'deadline_elapsed': 'database_timeout',
}


def _retry_budget_exhausted(kind: str, operation: str, elapsed: float,
                            attempts: int, last: StorageError) -> StorageError:
    """The actionable failure for a call that exhausted its live wait.

    ``database_timeout`` keeps the classification transient so the owning
    retry layer (``wait_for_persistence`` and friends) can re-issue the same
    operation with its receipt identity; the wire code is diagnostic only.
    """
    budget = float(_LIVE_AUTHORITY_RETRY_BUDGET_S or 0.0)
    return StorageError(
        'database_timeout',
        (f'storage.v2 {kind} {operation} stopped after {elapsed:.1f}s and '
         f'{attempts} attempt(s) because another replay would exceed its '
         f'{budget:.0f}s retry budget; last failure {last.code}: '
         f'{str(last)[:160]}. The authority is alive but has not completed '
         'this operation; retry the operation, or inspect storage health and '
         'logs.'),
        True,
        None,
        operation_id=operation,
        wire_code='retry_budget_exhausted',
    )


def _resource_exhaustion_code(retryable: bool) -> str:
    """Split the native resource-exhaustion wire code by its retry policy.

    A retryable refusal is transient load shedding and keeps the historic
    ``database_unavailable`` classification (back off and re-ask). A
    non-retryable refusal is a deterministic per-request bound (contract
    reason ``domain_resource_bound``): replaying the identical request
    re-hits the bound, so it keeps its own non-transient code and callers
    shrink the request instead.
    """
    return 'database_unavailable' if retryable else 'database_resource_exhausted'

# Deterministic request-oversize rejections from tofu_db/wire.py, raised
# BEFORE any byte is written to the socket (the per-operation payload bound
# and the streamed-chunk bound). They are caller-correctable boundary
# failures, not codec misalignment: the session stays aligned and the
# rejection classifies exactly like the v1 sidecar payload cap
# (``storage_payload_too_large``), so every downstream deterministic-overflow
# fence (lib/turn_lifecycle.py::_is_frame_overflow_error, slim settle, the
# cooperative abort) engages uniformly across backends.
_REQUEST_OVERSIZE_MARKERS = (
    'payload exceeds its operation bound',
    'request requires too many chunks',
)


def _record_rpc(kind: str, operation: str, started_at: float,
                outcome: str, code: str = '') -> None:
    """Best-effort latency record; metrics must never break the RPC path.

    Mirrors lib/storage/client.py so the native backend feeds the same
    ``tofu_storage_rpc_seconds`` histogram the v1 sidecar client feeds, with
    the same classified ``code`` label on every error series.
    """
    try:
        from lib.observability import record_storage_rpc
        record_storage_rpc(
            kind, operation, time.monotonic() - started_at, outcome,
            code=code)
    except Exception as _e:
        logger.debug('record rpc failed: %s', _e)
        pass


# A successful call this slow is authority pressure that no retry or error
# surfaced. Exact counts stay in tofu_storage_rpc_seconds; the WARNING adds
# the caller identity, at most once per operation per throttle interval.
SLOW_RPC_WARN_SECONDS = 2.0
_slow_rpc_log_throttle = RetryLogThrottle()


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
    except Exception as error:
        logger.debug('slow rpc warning dropped: %s', type(error).__name__)


# Pool size controls only idle socket retention. Active callers always claim
# a reusable session or create one immediately; launch observations never cap
# request admission. An older daemon's positive maximumConnections field can
# seed the idle hint, while an unlimited/absent declaration uses four.
_POOL_SIZE_LEAN_FALLBACK = 4
# Socket-level slack beyond the per-attempt wire deadline: the daemon answers
# `deadline_elapsed` at the wire deadline, so the socket only needs to outlive
# the network round trip that carries that answer.
_SOCKET_TIMEOUT_SLACK_S = 1.0

# Idle-session freshness bound. The daemon's mid-frame socket I/O timeout is
# 30 s (packages/tofu-db/src/listener.rs `io_timeout`), and daemon builds may
# retire a session that idles past their policy — older builds close it at
# that 30 s mark. The pool therefore retires an idle session well before any
# daemon build would: a reconnect costs ~130 µs of loopback TCP+Hello,
# amortized over the whole freshness window. The acquire-time liveness probe
# (``StorageV2Session.probe_liveness``) covers the residual race — a daemon
# restart, crash, or idle close that landed between release and reuse.
_SESSION_IDLE_CAP_S = 20.0

class _ConnectionClosedError(StorageError):
    """``database_unavailable`` for a peer close at a frame boundary.

    EOF does not prove whether the authority committed. A receipt-backed
    native command that committed before its response was lost left a durable
    (tenant, owner, command_id) receipt; replaying that same identity returns
    the recorded outcome without applying it twice. A receipt-free command is
    re-executed, so its operation must be idempotent under re-execution.
    Other classified native availability failures share this replay rule.
    """

    __slots__ = ()


def _pool_size_from_budget(budget: Mapping[str, Any] | None) -> int:
    maximum = (budget or {}).get('maximumConnections')
    if type(maximum) is not int or maximum < 1:
        return _POOL_SIZE_LEAN_FALLBACK
    return max(1, maximum // 2)


class StorageV2Client:
    """Synchronous ``StorageClient``-compatible client over storage.v2.

    RPCs borrow demand-created persistent authenticated sessions
    (``_SessionPool``): a fresh connection per RPC paid TCP+Hello+negotiation
    (~130 µs) against ~5 µs of in-daemon point-read execution. Idle reuse
    derives from the daemon's advertised connection budget
    (``set_readiness_budget``), a session that hits a transport/protocol
    error is retired, and replay-safety classification is unchanged from the
    per-call-session model (reads replay-safe; commands fail-fast without
    pre-dispatch proof). The owner/tenant scope is fixed at Hello time by
    the daemon, so it is supplied once here and reused for every session.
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
        self._recovery_client: Callable[[float], StorageV2Client] | None = None
        self._readiness_lock = threading.Lock()
        self._readiness_budget: dict[str, Any] = {}
        self._event_composition_budget: EventBatchCompositionBudget | None = None
        # The process-wide in-flight response budget, shared with the
        # storage.v1 client. Without it, a full pool of streamed responses
        # could retain 8 × 64 MiB with no process-level bound (2026-09-21
        # hardening review); per-response wire caps stay as the second tier.
        self._response_frame_admission = (
            response_frame_admission
            if response_frame_admission is not None
            else process_response_frame_admission()
        )
        size = (session_pool_size if session_pool_size is not None
                else _POOL_SIZE_LEAN_FALLBACK)
        self._pool = _SessionPool(self._open_session, size, idle_cap_s=_SESSION_IDLE_CAP_S)
        # Health owns a separate lazy session so query socket failures and
        # slow application work cannot prevent observer-based supervision.
        self._health_lock = threading.Lock()
        self._health_session: StorageV2Session | None = None
        from lib.storage.checkpoint_control import CheckpointClientPort
        self._checkpoint_port = CheckpointClientPort(timeout=self._timeout, request_once=self._checkpoint_request,
            check_scope=self._checkpoint_scope, is_closed=self._checkpoint_closed)

    @property
    def request_timeout_seconds(self) -> float:
        """Configured per-request I/O policy shared by native transport ports."""
        return self._timeout

    def bind_runtime_recovery(self, resolve: Callable[[float], StorageV2Client]) -> None:
        """Bind the selected runtime's liveness witness before publication.

        ``resolve(pause)`` waits out one backoff pause and returns the ready
        generation, or raises once the authority is proven down or the
        runtime is stopping. Only ordinary replay-safe calls use this port.
        Health supervision and instance-bound checkpoint control always keep
        their original handle.
        """
        self._recovery_client = resolve

    @property
    def endpoint(self) -> tuple[str, int]:
        return (self._host, self._port)

    def _new_session(self, timeout: float) -> StorageV2Session:
        """One disposable session (supervisor probes, tests).

        The pooled RPC path uses ``_open_session``; this per-call shape
        remains for callers that explicitly want connection isolation.
        """
        return self._open_session(timeout)

    def _open_session(self, timeout: float | None = None, *, cancellation=None) -> StorageV2Session:
        timeout = self._timeout if timeout is None else timeout
        session = StorageV2Session(
            self._host,
            self._port,
            self._secret,
            owner_id=self._owner_id,
            tenant_id=self._tenant_id,
            schema_ids=(STORAGE_SCHEMA_VERSION,),
            timeout=timeout,
            response_admission=self._response_frame_admission,
            **({'cancellation': cancellation} if cancellation is not None else {}),
        )
        # Pooled sessions rely on the caller to re-arm the per-attempt
        # budget via set_timeout before each request; sessions owned by a
        # single caller (the health lane) skip that step, so honor the
        # requested timeout up front. Callers that re-arm anyway get the
        # same value twice — a no-op.
        try:
            set_timeout = getattr(session, 'set_timeout', None)
            if set_timeout is not None:
                set_timeout(timeout)
        except BaseException:
            # The pool has not received ownership yet, so its acquisition
            # rollback cannot close this successfully negotiated socket.
            _SessionPool._close_quietly(session)
            raise
        return session

    def close(self) -> None:
        """Close every idle pooled session and the health lane; in-flight
        sessions retire on release. Idempotent; a closed client answers
        classified errors."""
        self._pool.close()
        with self._health_lock:
            session, self._health_session = self._health_session, None
        if session is not None:
            _SessionPool._close_quietly(session)

    def __del__(self) -> None:  # best-effort GC teardown; close() is explicit
        # Pool-only, matching the pre-health-lane GC contract: closing the
        # health session here would fire during GC at an arbitrary point
        # (e.g. inside another test's monkeypatched session fake). The
        # daemon reaps a dropped socket as an ordinary client EOF, so an
        # un-closed health lane is never a leak; explicit close() is the
        # deterministic teardown and closes both.
        try:
            self._pool.close()
        except Exception as _e:
            logger.debug('finalize client failed: %s', _e)
            pass

    def resource_snapshot(self) -> dict[str, int]:
        snapshot = self._pool.resource_snapshot()
        with self._readiness_lock:
            snapshot['ceiling'] = _pool_size_from_budget(self._readiness_budget)
        return snapshot

    def resource_frame_admission(self):
        return self._response_frame_admission

    def resize_resource_capacity(self, capacity: int) -> None:
        with self._readiness_lock:
            ceiling = _pool_size_from_budget(self._readiness_budget)
        if type(capacity) is not int or not 1 <= capacity <= ceiling:
            raise ValueError('storage capacity exceeds selected authority budget')
        self._pool.resize(capacity)

    def set_readiness_budget(self, budget: Mapping[str, Any] | None) -> None:
        """Record the daemon's credential-free readiness resourceBudget.

        The supervisor captures this from the storage.ready envelope so
        ``health()``/``metrics()`` can report the probe-derived budgets without
        a storage RPC. Only aggregate numbers/booleans are accepted.
        """
        recorded = dict(budget or {})
        try:
            composition = native_event_batch_composition_budget(recorded.get('eventBatchComposition'))
        except Exception as diagnostic_error:
            logger.debug('set_readiness_budget failure handled: %s', type(diagnostic_error).__name__)
            composition = None
        with self._readiness_lock:
            self._readiness_budget = recorded
            self._event_composition_budget = composition
        self._pool.resize(_pool_size_from_budget(budget))

    def event_batch_composition_budget(self) -> EventBatchCompositionBudget | None:
        """Read only the native format declaration cached at daemon readiness.

        Older daemons and standalone clients without a readiness declaration
        retain legacy batching; this accessor never probes the server.
        """
        with self._readiness_lock:
            return self._event_composition_budget

    def _call(
        self,
        kind: str,
        operation: str,
        payload: Mapping[str, Any] | None,
        *,
        deadline: float | None,
        command_id: str | None = None,
        cancellation=None,
    ) -> Any:
        operation = validate_operation(operation)
        timeout = self._timeout if deadline is None else max(0.001, float(deadline))
        read_replay_safe = kind in {'query', 'health', 'metrics'}
        attempts = self._read_attempts if read_replay_safe or kind == 'command' else 1
        # tofu-db rejects any state-mutating op that lacks a command_id
        # (mutates_state() == kind != Query), and maintenance-kind ops such as
        # project_brain.recovery.snapshot mutate. Only reads may omit it.
        if kind != 'query' and command_id is None:
            command_id = f'{operation}:{uuid.uuid4().hex}'
        wire_command_id = None if kind == 'query' else command_id
        started_at = time.monotonic()
        active_client = self
        waits_while_alive = None
        for attempt in itertools.count():
            # Every replay gets the full wire deadline: no aggregate budget
            # shrinks it, so a retry after a slow attempt is never born
            # expired.
            try:
                result = active_client._attempt(
                    operation, payload,
                    timeout=timeout,
                    command_id=wire_command_id,
                    deadline_unix_ms=int((time.time() + timeout) * 1000),
                    cancellation=cancellation,
                )
                _record_rpc(kind, operation, started_at, 'success')
                elapsed = time.monotonic() - started_at
                observe_storage_service(kind, operation, elapsed)
                _warn_slow_rpc(kind, operation, elapsed, attempt + 1, wire_command_id)
                return result
            except StorageError as exc:
                if cancellation is not None and cancellation.cancelled:
                    # The owner left: no replay and no wait for the authority.
                    _record_rpc(kind, operation, started_at, 'cancelled')
                    raise
                # ``deadline_elapsed`` arrives with retryable=False because
                # that single wire flag also gates command replay, but both
                # server variants are replay-safe here: admission rejects
                # pre-dispatch, and an execution deadline aborts the
                # transaction pre-commit. Only a
                # receipt-backed command that did commit replays its recorded
                # outcome; a receipt-free one is re-executed, so its operation
                # must be idempotent under re-execution.
                timeout_transient = exc.code == 'database_timeout'
                retry_classified = (
                    (exc.retryable or timeout_transient)
                    and exc.code in _RETRYABLE_CODES)
                busy_command = kind == 'command' and exc.code == 'database_busy'
                # Frame-boundary EOF carries the same native receipt proof.
                closed_transient = isinstance(exc, _ConnectionClosedError)
                unavailable_transient = exc.code == 'database_unavailable'
                command_replay_safe = kind == 'command' and (
                    exc.request_not_dispatched or busy_command
                    or timeout_transient or closed_transient
                    or unavailable_transient)
                replay_safe = read_replay_safe or command_replay_safe
                if not retry_classified or not replay_safe:
                    _record_rpc(kind, operation, started_at, 'error', exc.code)
                    raise
                if waits_while_alive is None:
                    waits_while_alive = self._waits_while_alive(kind)
                attempt_cap = None
                if not waits_while_alive:
                    attempt_cap = _BUSY_COMMAND_ATTEMPTS if busy_command else attempts
                    if attempt + 1 >= attempt_cap:
                        _record_rpc(kind, operation, started_at, 'error', exc.code)
                        raise
                # Local admission pressure needs congestion backoff; the
                # millisecond schedule is only for authority WAL flow control.
                if busy_command and not exc.request_not_dispatched:
                    delay = min(
                        _BUSY_COMMAND_BASE_DELAY_S * (2 ** min(attempt, 16)),
                        _BUSY_COMMAND_MAX_DELAY_S)
                elif attempt >= 1:
                    delay = min(
                        _AVAILABILITY_BACKOFF_BASE_S * (2 ** min(attempt - 1, 16)),
                        _AVAILABILITY_BACKOFF_CAP_S)
                else:
                    delay = (exc.retry_after_ms or 50) / 1000.0
                pause = delay + random.uniform(0.0, min(delay * 0.25, 1.0))
                waited = time.monotonic() - started_at
                budget = _LIVE_AUTHORITY_RETRY_BUDGET_S
                if (waits_while_alive and budget is not None
                        and waited + pause >= budget):
                    # Stop before dispatching another replay, not during one:
                    # an authority that answers inside the in-flight attempt
                    # still succeeds, so every observed recovery is preserved.
                    _record_rpc(kind, operation, started_at, 'error',
                                'database_timeout')
                    raise _retry_budget_exhausted(
                        kind, operation, waited, attempt + 1, exc)
                if retry_log_throttle().allow(f'v2:{kind}:{operation}'):
                    logger.warning(
                        'storage.v2 retrying %s %s (attempt %d/%s) in %.2fs '
                        'after %s, waiting %.1fs so far: %s',
                        kind, operation, attempt + 2,
                        attempt_cap or 'while the authority is alive', pause,
                        exc.code, waited, str(exc)[:160])
                if not waits_while_alive:
                    time.sleep(pause)
                    continue
                try:
                    # A slow call's wait belongs to its thread's owner, which
                    # presents it and may end it (Stop, shutdown).
                    if waited >= SLOW_RPC_WARN_SECONDS:
                        observe_storage_wait(exc)
                    # The runtime pauses, then answers the live generation or
                    # raises once the authority is proven down or stopping.
                    # Transport loss does not prove whether a command
                    # committed; replaying its unchanged receipt identity on
                    # that generation resolves the ambiguity.
                    candidate = self._recovery_client(pause)
                    if (not isinstance(candidate, StorageV2Client)
                            or (candidate._owner_id, candidate._tenant_id)
                            != (self._owner_id, self._tenant_id)):
                        raise StorageError('database_integrity',
                            'Storage recovery changed the authenticated authority scope')
                except BaseException as exc:
                    _record_rpc(kind, operation, started_at, 'error',
                                getattr(exc, 'code', ''))
                    raise
                active_client = candidate

    def _waits_while_alive(self, kind: str) -> bool:
        """Whether a transient failure of this call waits on authority liveness.

        Only a runtime-bound client has a liveness witness. Metrics observe the
        authority and must answer while it is slow, and a thread running an
        asyncio event loop must never park on storage; both keep the attempt
        bound.
        """
        if self._recovery_client is None or kind not in ('query', 'command'):
            return False
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return True
        if retry_log_throttle().allow('v2:event-loop-call'):
            logger.warning('storage.v2 call on an event-loop thread keeps its attempt '
                           'bound instead of waiting for the authority; move it off the loop')
        return False

    def _checkpoint_scope(self, owner):
        if owner != self._owner_id:
            raise StorageError('database_forbidden', 'native checkpoint owner differs')

    def _checkpoint_closed(self):
        with self._pool._condition:
            return self._pool._closed

    def _checkpoint_request(self, operation, payload, owner, deadline_unix_ms):
        remaining = min(self._timeout, deadline_unix_ms/1000 - time.time())
        if remaining <= 0:
            raise StorageError('database_timeout', 'checkpoint deadline elapsed before effects')
        return self._request_once(operation, payload, timeout=remaining,
                                  command_id=None, deadline_unix_ms=deadline_unix_ms)

    def worker_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        """Wait for committed worker changes without a semantic DB read."""
        from lib.storage.generated_worker_control import WATCH_OPERATION
        return self._commit_watch(WATCH_OPERATION, cursor, deadline_unix_ms, cancellation)

    def conversation_watch(self, *, cursor, deadline_unix_ms, cancellation=None):
        """Wait for committed conversation changes without a semantic DB read."""
        from lib.storage.generated_worker_control import CONVERSATION_WATCH_OPERATION
        return self._commit_watch(CONVERSATION_WATCH_OPERATION, cursor, deadline_unix_ms, cancellation)

    def _commit_watch(self, operation, cursor, deadline_unix_ms, cancellation):
        remaining = deadline_unix_ms / 1000 - time.time()
        if remaining <= 0:
            raise StorageError('database_timeout', 'Commit watch deadline elapsed')
        return self._request_once(operation, {'cursor': cursor}, timeout=remaining,
                                  command_id=None, deadline_unix_ms=deadline_unix_ms,
                                  cancellation=cancellation)

    def native_checkpoint_available(self, *, user_id: int) -> bool:
        return self._checkpoint_port.available(user_id=user_id)

    def native_checkpoint_control(self, operation: str, payload: dict[str, Any], *,
                                  user_id: int, deadline_unix_ms: int,
                                  response_bytes: int) -> dict[str, Any]:
        return self._checkpoint_port.control(operation, payload, user_id=user_id,
            deadline_unix_ms=deadline_unix_ms, response_bytes=response_bytes)

    def _attempt(
        self,
        operation: str,
        payload: Mapping[str, Any] | None,
        *,
        timeout: float,
        command_id: str | None,
        deadline_unix_ms: int,
        cancellation=None,
    ) -> Any:
        body = request_payload(operation, payload, owner_id=self._owner_id)
        return self._request_once(operation, body, timeout=timeout,
                                  command_id=command_id, deadline_unix_ms=deadline_unix_ms,
                                  cancellation=cancellation)

    def _request_once(self, operation, body, *, timeout, command_id, deadline_unix_ms,
                      cancellation=None):
        """One pooled transport attempt; replay policy belongs to the caller."""
        def decode(response):
            if response.status != 0:
                raise self._to_storage_error(response, operation)
            return response.json()
        return self._exchange_once(
            lambda session: session.request(
                operation, body, command_id=command_id, deadline_unix_ms=deadline_unix_ms),
            decode, operation, timeout=timeout, cancellation=cancellation)

    def _exchange_once(self, transfer, decode, operation, *, timeout, cancellation=None,
                       held=None):
        """One pooled-session exchange: ``transfer`` owns the wire, ``decode`` its answer.

        ``held`` is a session ``send_query_many`` already took from the pool
        and sent on; the exchange finishes on it and returns it to the pool.
        """
        stop_at = time.monotonic() + timeout
        session = held
        # A held session carries unread answers until ``transfer`` completes.
        broken = held is not None
        try:
            if session is None:
                session = (self._pool.acquire(timeout) if cancellation is None else
                           self._pool.acquire(timeout, cancellation=cancellation))
            remaining = stop_at - time.monotonic()
            if remaining <= 0:
                raise StorageError('database_timeout',
                    'storage.v2 request expired before dispatch', True, 25,
                    request_not_dispatched=True)
            # Per-attempt caller budget on the reused socket: the daemon
            # answers at the wire deadline; the socket bound only covers a
            # wedged peer (see _SOCKET_TIMEOUT_SLACK_S).
            set_timeout = getattr(session, 'set_timeout', None)
            if set_timeout is not None:
                set_timeout(remaining + _SOCKET_TIMEOUT_SLACK_S)
            # Only a complete exchange proves alignment. Cancellation and
            # unexpected callback errors can interrupt any send/read phase.
            from contextlib import nullcontext
            binding = cancellation.bind(session.interrupt) if cancellation is not None else nullcontext()
            with binding:
                broken = True
                answer = transfer(session)
            broken = False
            return decode(answer)
        except StorageError:
            raise
        except StorageV2Error as exc:
            # Defensive: request() raises this only for transport-class
            # failures today, whose session state is unknowable — retire it.
            broken = True
            raise self._to_storage_error(exc, operation) from exc
        except StorageV2ConnectionClosedError as exc:
            # The peer closed at a frame boundary without emitting one
            # response byte (idle reaping, daemon restart): an availability
            # failure, not a framing violation. Classified retryable so the
            # replay policy in _call can reissue on a fresh session.
            broken = True
            raise _ConnectionClosedError(
                'database_unavailable',
                'storage.v2 authority closed the connection',
                True,
                50,
            ) from exc
        except StorageV2ProtocolError as exc:
            broken = True
            raise StorageError(
                'database_protocol_error',
                f'storage.v2 protocol violation: {exc}',
            ) from exc
        except StorageV2AdmissionRejected as exc:
            # The process response-byte budget declined this response within
            # its bounded wait — the same classified retryable rejection the
            # storage.v1 frame admission raises, never a silent wait. The
            # frame stream is desynchronized, so the session is retired.
            broken = True
            raise StorageError(
                'database_unavailable',
                'storage.v2 response frame budget exhausted',
                True,
                50,
            ) from exc
        except (TimeoutError, OSError) as exc:
            broken = True
            raise StorageError(
                'database_unavailable',
                'storage.v2 authority is unavailable',
                True,
                100,
            ) from exc
        except (ValueError, TypeError) as exc:
            if type(exc) is ValueError and any(
                    marker in str(exc) for marker in _REQUEST_OVERSIZE_MARKERS):
                broken = False
                # Raised before dispatch: no request byte reached the wire,
                # so the pooled session is provably still aligned and must
                # NOT be retired — sustained oversize rejections (an
                # executor emitting multi-MiB frames) would otherwise churn
                # the pool into a reconnect storm.
                raise StorageError(
                    'storage_payload_too_large',
                    f'storage.v2 request rejected before dispatch: {exc}',
                ) from exc
            # Native codec/contract failures must never escape as raw
            # builtins: wire.py raises ValueError on oversize payloads,
            # TypeError on unencodable field values, and the response
            # decoders raise JSONDecodeError/UnicodeDecodeError (both
            # ValueError) — tofu_db/embedded.py's _loads mirrors them for
            # the in-process transport. Map to the v1 error class
            # (lib/storage/protocol.py) and conservatively retire the
            # session: local codec state is no longer provably aligned.
            broken = True
            raise StorageError(
                'database_protocol_error',
                f'storage.v2 codec failure: {type(exc).__name__}: {exc}',
            ) from exc
        finally:
            if session is not None:
                self._pool.release(session, broken=broken or (
                    cancellation is not None and cancellation.cancelled))

    @staticmethod
    def _to_storage_error(exc: StorageV2Error | Any,
                          operation: str = '') -> StorageError:
        wire_code = getattr(exc, 'error_code', None) or getattr(exc, 'code', '') or ''
        retryable = bool(getattr(exc, 'retryable', False))
        message = (
            getattr(exc, 'error_message', None)
            or getattr(exc, 'message', '')
            or 'storage.v2 request failed'
        )
        if retryable and message == 'database_resource_exhausted':
            # Engines predating the domain_resource_bound split shed the
            # deterministic per-request bound as a retryable availability
            # failure whose whole message is the wire code
            # (lib/storage_contracts/errors.py::is_resource_bound_refusal
            # relies on this exact shape). Replaying the identical request
            # re-hits the bound, so it must fail fast instead of entering the
            # retry loop.
            code = 'database_resource_exhausted'
            retryable = False
        elif wire_code == 'database_resource_exhausted':
            code = _resource_exhaustion_code(retryable)
        else:
            code = _V2_TO_STORAGE_CODE.get(wire_code, wire_code)
        if retryable:
            # ``database_resource_exhausted`` is the authority shedding load
            # ("back off now"), not a millisecond blip. Honoring the 50 ms
            # blip hint against it re-hammers an already-exhausted authority —
            # the 2026-09-24 turn.sync.changes storm retried at a flat 50 ms
            # for hours. Give load-shed the availability base as its FIRST
            # retry hint so even a 3-attempt query backs off meaningfully;
            # the jitter in _call then decorrelates the fleet. A generic
            # blip keeps the cheap 50 ms hint.
            if wire_code == 'database_resource_exhausted':
                retry_after_ms = int(_AVAILABILITY_BACKOFF_BASE_S * 1000)
            else:
                retry_after_ms = 50
        else:
            retry_after_ms = None
        return StorageError(
            code,
            message,
            retryable,
            retry_after_ms,
            operation_id=operation,
        )

    def query(
        self,
        operation: str,
        payload: Mapping[str, Any] | None = None,
        deadline: float | None = None,
        *,
        cancellation=None,
    ) -> Any:
        return application_result(
            operation, self._call('query', operation, payload, deadline=deadline,
                                  cancellation=cancellation)
        )

    def send_query_many(
        self,
        requests: Sequence[tuple[str, Mapping[str, Any] | None]],
        deadline: float | None = None,
    ):
        """Send ``query_many``'s exchange now; ``.answers()`` on the result reads it.

        The caller overlaps the authority's work with its own and reads the
        answers when it needs them; they are exactly ``query_many``'s. None
        (nothing sent) when the exchange cannot be split: fewer than two
        reads, a session without ``send_many``, an exchange that does not fit
        one send segment, or no session within the budget. ``.discard()``
        drops unwanted answers and keeps the session; a pending exchange that
        is never read or discarded returns its session to the pool retired.
        """
        import weakref
        requests = [(validate_operation(operation), payload) for operation, payload in requests]
        if len(requests) < 2:
            return None
        timeout = self._timeout if deadline is None else max(0.001, float(deadline))
        started_at = time.monotonic()
        bodies = [(operation, request_payload(operation, payload, owner_id=self._owner_id))
                  for operation, payload in requests]
        deadline_unix_ms = int((time.time() + timeout) * 1000)
        try:
            session = self._pool.acquire(timeout)
        except StorageError:
            return None
        sent = None
        try:
            if callable(getattr(session, 'send_many', None)):
                set_timeout = getattr(session, 'set_timeout', None)
                if set_timeout is not None:
                    set_timeout(timeout + _SOCKET_TIMEOUT_SLACK_S)
                sent = session.send_many(bodies, deadline_unix_ms=deadline_unix_ms)
        except Exception:
            # Unknown alignment after a partial send: retire it; the reads go live.
            self._pool.release(session, broken=True)
            return None
        if sent is None:
            self._pool.release(session, broken=False)
            return None
        client = self

        class _PendingQueries:
            def answers(self) -> list[Any]:
                if not abandon.detach():
                    raise RuntimeError('pending storage exchange already read')
                try:
                    responses = client._exchange_once(
                        lambda held: sent.receive(), lambda answers: answers,
                        requests[0][0], timeout=max(0.001, timeout - (time.monotonic() - started_at)),
                        held=session)
                except StorageError:
                    responses = []
                return client._query_many_outcomes(requests, responses, started_at, deadline)

            def discard(self) -> None:
                """Read and drop the answers so the session returns to the pool aligned."""
                if not abandon.detach():
                    return
                try:
                    client._exchange_once(
                        lambda held: sent.receive(), lambda answers: None, requests[0][0],
                        timeout=max(0.001, timeout - (time.monotonic() - started_at)), held=session)
                except StorageError:
                    pass  # the failed exchange retired its session

        pending = _PendingQueries()
        abandon = weakref.finalize(pending, self._pool.release, session, broken=True)
        return pending

    def query_many(
        self,
        requests: Sequence[tuple[str, Mapping[str, Any] | None]],
        deadline: float | None = None,
    ) -> list[Any]:
        """Reads answered by one pipelined exchange on one pooled session.

        Element ``i`` is what ``query(*requests[i])`` returns, or the
        ``StorageError`` it raises. The authority answers each read on its own,
        exactly as a lone ``query``. A read answered with a classified transient
        failure, or left unanswered because the exchange failed, is read again
        through ``query`` and its whole replay policy.
        """
        requests = [(validate_operation(operation), payload) for operation, payload in requests]
        if len(requests) > 1:
            timeout = self._timeout if deadline is None else max(0.001, float(deadline))
            started_at = time.monotonic()
            bodies = [(operation, request_payload(operation, payload, owner_id=self._owner_id))
                      for operation, payload in requests]
            deadline_unix_ms = int((time.time() + timeout) * 1000)
            try:
                responses = self._exchange_once(
                    lambda session: session.request_many(bodies, deadline_unix_ms=deadline_unix_ms),
                    lambda answers: answers, requests[0][0], timeout=timeout)
            except StorageError:
                responses = []
            return self._query_many_outcomes(requests, responses, started_at, deadline)
        return self._query_many_outcomes(requests, [], time.monotonic(), deadline)

    def _query_many_outcomes(self, requests, responses, started_at, deadline) -> list[Any]:
        """Decode an exchange's answers; unanswered and transient reads go through ``query``."""
        outcomes: list[Any] = [_UNANSWERED] * len(requests)
        if responses:
            for index, response in enumerate(responses):
                if response is None:
                    continue  # needs a streamed upload: read alone below
                operation = requests[index][0]
                try:
                    if response.status != 0:
                        raise self._to_storage_error(response, operation)
                    outcomes[index] = application_result(operation, response.json())
                except StorageError as error:
                    if (error.retryable or error.code == 'database_timeout') and error.code in _RETRYABLE_CODES:
                        continue
                    _record_rpc('query', operation, started_at, 'error',
                                error.code)
                    outcomes[index] = error
                    continue
                except (ValueError, TypeError) as exc:
                    _record_rpc('query', operation, started_at, 'error',
                                'database_protocol_error')
                    outcomes[index] = StorageError(
                        'database_protocol_error',
                        f'storage.v2 codec failure: {type(exc).__name__}: {exc}')
                    continue
                elapsed = time.monotonic() - started_at
                _record_rpc('query', operation, started_at, 'success')
                observe_storage_service('query', operation, elapsed)
                _warn_slow_rpc('query', operation, elapsed, 1, None)
        for index, outcome in enumerate(outcomes):
            if outcome is _UNANSWERED:
                try:
                    outcomes[index] = self.query(*requests[index], deadline=deadline)
                except StorageError as error:
                    outcomes[index] = error
        return outcomes

    def command(
        self,
        operation: str,
        payload: Mapping[str, Any] | None,
        command_id: str | None,
        priority: str = 'user',
        deadline: float | None = None,
    ) -> Any:
        result = self._call(
            'command', operation,
            redact_known_credentials(payload, owner_user_id=self._owner_id),
            deadline=deadline, command_id=command_id,
        )
        if not isinstance(result, Mapping) or '_storageCommitContract' not in result:
            value = application_result(operation, result)
            publish_committed_operation(operation)
            return value
        if result.get('_storageCommitContract') != COMMITTED_EVENTS_CONTRACT:
            raise StorageError(
                'database_protocol_error',
                'Storage committed-event envelope version mismatch',
            )
        events = result.get('events')
        if ('value' not in result or not isinstance(events, list)
                or len(events) > MAX_COMMIT_NOTICE_KEYS
                or not all(isinstance(event, Mapping) for event in events)):
            raise StorageError(
                'database_protocol_error',
                'Malformed storage committed-event envelope',
            )
        publish_committed_events([
            application_notice(event, owner_id=self._owner_id) for event in events
        ])
        value = application_result(operation, result.get('value'))
        publish_committed_operation(operation)
        return value

    def health(self, deadline: float | None = 2.0) -> Any:
        """Daemon-reported health, or a synthetic liveness probe on old builds.

        Current tofu-db builds serve an authenticated ``system.health``
        control operation answered from observer handles — never the authority
        mutex — so it responds even while a commit holds the authority.
        Older pinned binaries reject it as ``unknown_operation``; the fallback
        keeps the previous ``conversation.count`` round-trip semantic.

        The probe runs on a dedicated session (``_health_call``), never the
        query pool, so slow or broken application sessions cannot fail it.
        """
        with self._readiness_lock:
            budget = dict(self._readiness_budget)
        result: dict[str, Any] = {
            'ready': False,
            'backend': 'tofudb',
            'protocol': 'storage.v2',
            'owner_id': self._owner_id,
            'tenant_id': self._tenant_id,
        }
        try:
            reported = self._health_call(
                'system.health', {}, deadline=deadline)
        except StorageError as exc:
            if exc.code != 'unknown_operation':
                # Preserve sanitized classification without exposing error text
                # or changing the false readiness verdict / probe retry budget.
                result['probe_error'] = exc.code
                if budget:
                    result['resourceBudget'] = budget
                return result
        else:
            if isinstance(reported, Mapping):
                result.update(reported)
                result.update({
                    'ready': bool(reported.get('ready')),
                    'backend': 'tofudb',
                    'protocol': 'storage.v2',
                    'owner_id': self._owner_id,
                    'tenant_id': self._tenant_id,
                })
                if budget and 'resourceBudget' not in result:
                    result['resourceBudget'] = budget
                return result
        # Fallback for binaries without the control operation: readiness is
        # the ability to complete an authenticated semantic round-trip.
        try:
            self._health_call(
                'conversation.count', {}, deadline=deadline)
            result['ready'] = True
        except StorageError as exc:
            result['ready'] = False
            result['probe_error'] = exc.code
        if budget:
            result['resourceBudget'] = budget
        return result

    def _health_call(
        self,
        operation: str,
        payload: Mapping[str, Any] | None,
        *,
        deadline: float | None,
    ) -> Any:
        """One bounded RPC on the dedicated health session, never the pool.

        A single attempt: the supervisor's liveness cadence is the retry
        loop, so this layer must not multiply the probe deadline by a retry
        budget (a 1.5 s probe would otherwise block up to 3×). The daemon's
        wire deadline is the caller's deadline exactly as in ``_call``; the
        socket bound only covers a wedged peer (``_SOCKET_TIMEOUT_SLACK_S``).
        A failed session is dropped and rebuilt on the next probe, so a
        wedged or recycled daemon never latches the lane closed. Serialized
        by ``_health_lock``; the lock is held for at most the bounded wire
        deadline, so concurrent probers queue rather than contending.
        """
        operation = validate_operation(operation)
        timeout = self._timeout if deadline is None else max(0.001, float(deadline))
        deadline_unix_ms = int((time.time() + timeout) * 1000)
        started_at = time.monotonic()
        if not self._health_lock.acquire(timeout=timeout):
            raise StorageError('database_timeout',
                'storage.v2 health lane deadline elapsed', True, 25,
                request_not_dispatched=True)
        try:
            with self._pool._condition:
                if self._pool._closed:
                    raise StorageError('database_unavailable',
                        'storage.v2 client is closed', request_not_dispatched=True)
            remaining = timeout - (time.monotonic() - started_at)
            if remaining <= 0:
                raise StorageError('database_timeout',
                    'storage.v2 health lane deadline elapsed', True, 25,
                    request_not_dispatched=True)
            session = self._health_session
            broken = False
            try:
                if session is None:
                    session = self._open_session(remaining)
                    self._health_session = session
                remaining = timeout - (time.monotonic() - started_at)
                if remaining <= 0:
                    raise StorageError('database_timeout',
                        'storage.v2 health request expired before dispatch', True, 25,
                        request_not_dispatched=True)
                set_timeout = getattr(session, 'set_timeout', None)
                if set_timeout is not None:
                    set_timeout(remaining)
                body = request_payload(
                    operation, payload, owner_id=self._owner_id)
                broken = True
                response = session.request(
                    operation,
                    body,
                    command_id=None,
                    deadline_unix_ms=deadline_unix_ms,
                )
                broken = False
                if response.status != 0:
                    raise self._to_storage_error(response, operation)
                _record_rpc('health', operation, started_at, 'success')
                return response.json()
            except StorageError:
                raise
            except StorageV2Error as exc:
                broken = True
                raise self._to_storage_error(exc, operation) from exc
            except StorageV2ConnectionClosedError as exc:
                # An idle-reaped/restarted peer closes at a frame boundary.
                # Retire this dedicated lane just like the pooled path; the
                # next probe opens a new session without retrying this probe.
                broken = True
                raise StorageError('database_unavailable',
                    'storage.v2 authority closed the health connection', True, 100) from exc
            except StorageV2ProtocolError as exc:
                broken = True
                raise StorageError('database_protocol_error',
                    'storage.v2 health protocol violation') from exc
            except StorageV2AdmissionRejected as exc:
                broken = True
                raise StorageError('database_unavailable',
                    'storage.v2 response frame budget exhausted', True, 50) from exc
            except (TimeoutError, OSError) as exc:
                broken = True
                raise StorageError(
                    'database_unavailable',
                    'storage.v2 authority is unavailable',
                    True,
                    100,
                ) from exc
            except (ValueError, TypeError) as exc:
                broken = True
                raise StorageError(
                    'database_protocol_error',
                    f'storage.v2 codec failure: {type(exc).__name__}: {exc}',
                ) from exc
            finally:
                if broken and session is not None and self._health_session is session:
                    self._health_session = None
                    _SessionPool._close_quietly(session)
        finally:
            self._health_lock.release()

    def metrics(self, deadline: float | None = 2.0) -> Any:
        """Daemon-reported engine metrics plus the readiness budgets.

        Prefers the authenticated ``system.metrics`` control operation
        (listener/maintenance/packer counters, commit-stage totals, launch
        budgets). Older pinned binaries reject it as ``unknown_operation``
        and receive the previous synthetic envelope. Metrics never raise: an
        unreachable daemon degrades to the synthetic envelope, matching the
        pre-control-operation behavior callers rely on.
        """
        with self._readiness_lock:
            budget = dict(self._readiness_budget)
        try:
            reported = self._call('metrics', 'system.metrics', {}, deadline=deadline)
        except StorageError:
            reported = None
        if isinstance(reported, Mapping):
            metrics: dict[str, Any] = dict(reported)
            metrics['backend'] = 'tofudb'
            metrics['protocol'] = 'storage.v2'
            if budget and 'resourceBudget' not in metrics:
                metrics['resourceBudget'] = budget
            return metrics
        metrics = {
            'backend': 'tofudb',
            'protocol': 'storage.v2',
        }
        if budget:
            metrics['resourceBudget'] = budget
        return metrics

    def maintenance(
        self,
        operation: str,
        payload: Mapping[str, Any] | None = None,
        deadline: float | None = 30.0,
    ) -> Any:
        return self._call(
            'maintenance', operation, payload, deadline=deadline)


__all__ = ['StorageV2Client']

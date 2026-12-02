"""Native gateway evidence composition; Rust owns streaks and stop decisions.

One immutable current batch retains hashes/counts, bounded by the existing native
feedback budget. Tools publish evidence after canonical settlement in their
existing worker. The stdio observer copies this small completed snapshot without
another executor, message history or task/financial state machine.
"""
from __future__ import annotations

from dataclasses import dataclass
import time
import threading

from lib.agent_core.native_process import ProgressLimits
from lib.agent_core.progress_evidence import (
    counted_result_evidence, nonretryable_failure_signature, tool_result_evidence,
)


@dataclass(frozen=True, slots=True)
class _Batch:
    round: int
    calls: int = 0
    evidence: tuple[tuple[str, int], ...] = ()
    failures: tuple[str, ...] = ()
    all_failed: bool = True
    complete: bool = True
    bytes: int = 0


class NativeGatewayProgress:
    def __init__(self, gateway, limits: ProgressLimits, feedback_bytes: int):
        if (not isinstance(limits, ProgressLimits) or type(feedback_bytes) is not int
                or feedback_bytes <= 0):
            raise ValueError('native gateway progress requires explicit limits and budget')
        self.gateway, self.limits, self.feedback_bytes = gateway, limits, feedback_bytes
        self.batch = None
        self._lock = threading.Lock()

    def record(self, round_num: int, call: dict, result, *, execution_status: str | None = None):
        # Hashing/decoding borrows the completed result outside the shared lock.
        # Only bounded hash/count publication is serialized across callbacks.
        signature = (nonretryable_failure_signature(call, result, execution_status=execution_status)
                     if self.limits.nonretryable_failure_rounds else None)
        digest = tool_result_evidence(call, result) if self.limits.no_progress_rounds else None
        with self._lock:
            if self.gateway is None:
                return
            from lib.tasks_pkg import _core_rust_bridge as _core_bridge
            current = None
            if self.batch is not None:
                current = {
                    'round': self.batch.round,
                    'calls': self.batch.calls,
                    'evidence': [[d, c] for d, c in self.batch.evidence],
                    'failures': list(self.batch.failures),
                    'all_failed': self.batch.all_failed,
                    'complete': self.batch.complete,
                    'bytes': self.batch.bytes,
                }
            res = _core_bridge.call(
                'runtime_and_workspace.update_native_progress_batch',
                {
                    'batch': current,
                    'round_num': round_num,
                    'digest': digest,
                    'signature': signature,
                    'feedback_bytes': self.feedback_bytes,
                },
            )
            self.batch = _Batch(
                res['round'],
                res['calls'],
                tuple((d, c) for d, c in res['evidence']),
                tuple(res['failures']),
                res['all_failed'],
                res['complete'],
                res['bytes'],
            )

    async def observe(self, request):
        gateway = self.gateway
        if (gateway is None or gateway._closed or request.principal.require_owner(context='native gateway progress') != gateway.owner
                or request.task_id != gateway.task_id or gateway.task.get('id') != gateway.task_id
                or type(gateway.task.get('_userId')) is not int or gateway.task['_userId'] != gateway.owner
                or gateway.task.get('status') not in {'pending', 'running'}):
            raise ValueError('native gateway progress ownership changed')
        stopped = request.cancelled.is_set() or (request.deadline_monotonic_ns is not None
                  and time.monotonic_ns() >= request.deadline_monotonic_ns)
        with self._lock:
            if self.gateway is not gateway:
                raise ValueError('native gateway progress ownership changed')
            batch, self.batch = self.batch, None
        complete = bool(not stopped and batch is not None and batch.round == request.round
                        and batch.calls == request.tool_calls and batch.complete)
        world = str(gateway.task.get('_worldVersion') or '')
        # Leave room for both always-present strings under the Rust byte rule.
        if len(world.encode('utf-8')) + (batch.bytes if complete else 0) + 2 > self.feedback_bytes:
            world, complete = '', False
        observation = dict(worldVersion=world,
                           evidenceIds=list(counted_result_evidence(dict(batch.evidence))) if complete else [],
                           resultEvidenceComplete=complete, verification='',
                           nonretryableFailureSignatures=list(batch.failures) if complete and batch.all_failed else [])
        return observation

    def close(self):
        with self._lock:
            self.batch = None
            self.gateway = None

"""Durable run projection shared by worker execution and startup recovery (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.error_envelope import normalize_envelope
from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.graph import FlowEventDeliveryError
from lib.orchestration.mutation_result import MUTATION_CONFLICT as MUTATION_CONFLICT
from lib.orchestration.runtime_ports import OrchestrationDurableRunPort

logger = get_logger(__name__)


class DurableProjectionError(FlowEventDeliveryError, RuntimeError):
    """A durable run could not project an event or lifecycle fact."""


@dataclass(frozen=True)
class DurableFinalization:
    accepted: bool = False
    abort_won: bool = False
    error: DurableProjectionError | None = None


class DurableRunProjection:
    """Fail-closed durable event and lifecycle projection for one run."""

    def __init__(self, runs: OrchestrationDurableRunPort, run_id: str):
        self._runs = runs
        self.run_id = str(run_id or '')

    def project_event(self, seq: int, event: dict, status: str = '') -> None:
        try:
            projected = self._runs.project_event(self.run_id, seq, event, status)
        except Exception as error:
            raise DurableProjectionError(
                f'failed to atomically project durable orchestration event {self.run_id}/{seq}') from error
        if projected is False:
            raise DurableProjectionError(
                f'failed to atomically project durable orchestration event {self.run_id}/{seq}')

    def finalize(self, status: str, *, final: str = '',
                 error: dict | str | None = None) -> DurableFinalization:
        error = normalize_envelope(
            error, context='durable finalization',
            source='orchestration:durable-projection', require_complete=True,
        )
        try:
            transition = self._runs.transition_status(self.run_id, status, final=final, error=error)
        except Exception as exception:
            logger.error('[OrchestrationRuntime] durable finalization failed run=%s: %s',
                         self.run_id, exception, exc_info=True)
            pe = DurableProjectionError(f'failed to finalize durable orchestration run {self.run_id}')
            pe.__cause__ = exception
            return DurableFinalization(error=pe)
        verdict = _rust_call('service.classify_durable_finalization', {
            'run_id': self.run_id, 'transition_ok': bool(transition.ok),
            'transition_reason': str(transition.reason or ''),
            'transition_status': str(transition.run_status or ''),
        })
        if verdict['abort_won']:
            logger.info('[OrchestrationRuntime] persisted abort won terminal race run=%s', self.run_id)
        err_msg = verdict.get('error_msg')
        return DurableFinalization(
            accepted=bool(verdict['accepted']),
            abort_won=bool(verdict['abort_won']),
            error=DurableProjectionError(err_msg) if err_msg else None,
        )

    def record_error(self, error: dict | str | None, *,
                     context: str = 'projection failure') -> bool:
        envelope = normalize_envelope(
            error, context=context, source='orchestration:durable-projection',
            require_complete=True,
        )
        try:
            transition = self._runs.transition_status(self.run_id, 'error', final='', error=envelope)
        except Exception:
            logger.error('[OrchestrationRuntime] failed to record %s run=%s',
                         context, self.run_id, exc_info=True)
            return False
        if not transition.ok:
            logger.error('[OrchestrationRuntime] %s status was not persisted run=%s reason=%s current=%s',
                         context, self.run_id, transition.reason, transition.run_status)
            return False
        return True


__all__ = ['DurableProjectionError', 'DurableFinalization', 'DurableRunProjection']

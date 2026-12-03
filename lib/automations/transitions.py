"""Pure occurrence/step transitions, fenced by the existing durable worker (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import math

from lib.billing import _rust_bridge
from .conditions import check_json_bounds
from .errors import AutomationError
from .repository import VersionedEntity


def _now(value: float) -> float:
    if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
        raise AutomationError('invalid_timestamp', 'Automation requires a positive finite timestamp')
    return float(value)


@dataclass(frozen=True, slots=True)
class ExecutionFence:
    job_id: str
    worker_id: str
    token: int

    def __post_init__(self):
        if not isinstance(self.job_id, str) or not 1 <= len(self.job_id) <= 200 or not isinstance(self.worker_id, str) or not 1 <= len(self.worker_id) <= 200 or type(self.token) is not int or self.token < 1:
            raise AutomationError('invalid_fence', 'Execution requires an explicit durable claim')

    def document(self) -> dict:
        return {'jobId': self.job_id, 'workerId': self.worker_id, 'token': self.token}


def validate_trigger(trigger: dict) -> None:
    check_json_bounds(trigger)
    _rust_bridge.call('auto_validate_trigger', {'trigger': trigger}, strict=True)


def occurrence_id(definition_id: str, trigger: dict) -> str:
    check_json_bounds(trigger)
    return _rust_bridge.call('auto_occurrence_id', {'definition_id': definition_id, 'trigger': trigger}, strict=True)


def trigger_digest(trigger: dict) -> str:
    check_json_bounds(trigger)
    return _rust_bridge.call('auto_trigger_digest', {'trigger': trigger}, strict=True)


def new_run(definition: VersionedEntity, trigger: dict, *, now: float) -> dict:
    now = _now(now)
    check_json_bounds(trigger)
    return _rust_bridge.call('auto_new_run', {'definition_id': definition.id, 'definition_version': definition.version, 'stored': definition.value, 'trigger': trigger, 'now': now}, strict=True)


def bind_fence(run: dict, fence: ExecutionFence, *, now: float) -> dict:
    return _rust_bridge.call('auto_bind_fence', {'run': run, 'fence': fence.document(), 'now': _now(now)}, strict=True)


def prepare_step(run: dict, fence: ExecutionFence, *, now: float) -> tuple[dict, str | None]:
    res = _rust_bridge.call('auto_prepare_step', {'run': run, 'fence': fence.document(), 'now': _now(now)}, strict=True)
    return res['run'], res['step_id']


def record_output(run: dict, step_id: str, output: dict, fence: ExecutionFence, *, now: float) -> dict:
    check_json_bounds(output)
    return _rust_bridge.call('auto_record_output', {'run': run, 'step_id': step_id, 'output': output, 'fence': fence.document(), 'now': _now(now)}, strict=True)


def record_failure(run: dict, step_id: str, error: dict, fence: ExecutionFence, *, now: float, uncertain: bool = False, retryable: bool = False) -> dict:
    now = _now(now)
    try:
        return _rust_bridge.call('auto_record_failure', {'run': run, 'step_id': step_id, 'error': error, 'fence': fence.document(), 'now': now, 'uncertain': uncertain, 'retryable': retryable}, strict=True)
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_action_error', 'Errors require a bounded code and message') from exc


def request_cancel(run: dict, *, reason: str, now: float) -> dict:
    now = _now(now)
    if not isinstance(reason, str) or not 1 <= len(reason) <= 200:
        raise AutomationError('invalid_cancel_reason', 'Cancellation requires a bounded reason')
    return _rust_bridge.call('auto_request_cancel', {'run': run, 'reason': reason, 'now': now}, strict=True)

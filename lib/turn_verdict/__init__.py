"""Pure, fail-closed turn verdict derivation (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from types import MappingProxyType

from lib.llm.stream_result import ProviderStreamResult, ProviderStreamState
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


class TurnStatus(str, Enum):
    COMPLETED = 'completed'
    INTERRUPTED = 'interrupted'
    TRUNCATED = 'truncated'
    FAILED = 'failed'


class TurnOutcome(str, Enum):
    COMPLETED = 'completed'
    INTERRUPTED = 'interrupted'
    TRUNCATED = 'truncated'
    FAILED = 'failed'


class TurnTerminationEvidence(str, Enum):
    PROVIDER_FINISH = 'provider_finish'
    LEGACY_FINISH = 'legacy_finish'
    PROVIDER_LIMIT = 'provider_limit'
    USER_ABORT = 'user_abort'
    PROVIDER_STREAM_FAILURE = 'provider_stream_failure'
    GENERATION_ERROR = 'generation_error'
    MISSING_COMPLETION_EVIDENCE = 'missing_completion_evidence'
    EXTERNAL_AUTHORITY = 'external_authority'
    SYSTEM_RECOVERY = 'system_recovery'


DISPATCH_GRANT_REVOKED = 'dispatch_grant_revoked'
DISPATCH_AUTHORITY_LOST = 'dispatch_authority_lost'
RESTART_RECOVERY = 'restart_recovery'
STOPPED_ELSEWHERE = 'attempt_stopped_by_user'
STUCK_NO_PROGRESS = 'stuck_no_progress'
LEAD_HOLD = 'lead_hold'
AWAITING_USER_ACTION = 'awaiting_user_action'


class AbortInitiator(str, Enum):
    """Who stopped work that carries an ``_abort_reason`` stamp."""

    PERSON = 'person'
    SERVER_RESTART = 'server_restart'
    LEAD_HOLD = 'lead_hold'
    STORAGE_FENCE = 'storage_fence'
    DISPATCH_AUTHORITY = 'dispatch_authority'
    STUCK_TASK_REAPER = 'stuck_task_reaper'
    TOFU_GUARD = 'tofu_guard'


@dataclass(frozen=True, slots=True)
class AbortCause:
    initiator: AbortInitiator
    label: str = ''
    error_kind: str | None = None


_PERSON = AbortCause(AbortInitiator.PERSON)
_SERVER_RESTART = AbortCause(AbortInitiator.SERVER_RESTART, 'server restart')
_STORAGE_FENCE = AbortCause(
    AbortInitiator.STORAGE_FENCE, 'storage authority fence ({reason})', 'storage_fence')

ABORT_CAUSES: Mapping[str, AbortCause] = MappingProxyType({
    'user_abort': _PERSON,
    STOPPED_ELSEWHERE: _PERSON,
    'send_abort_race': _PERSON,
    'conversation_deleted': _PERSON,
    'human_stop': _PERSON,
    'superseded_by_human': _PERSON,
    'superseded_by_new_task': _PERSON,
    'real_message_preempts_vu': _PERSON,
    'server_shutdown': _SERVER_RESTART,
    RESTART_RECOVERY: _SERVER_RESTART,
    LEAD_HOLD: AbortCause(AbortInitiator.LEAD_HOLD, 'project lead hold'),
    'storage_authority_integrity': _STORAGE_FENCE,
    'storage_frame_overflow': _STORAGE_FENCE,
    'turn_attempt_stale_fence': _STORAGE_FENCE,
    'conversation_attempt_stale_fence': _STORAGE_FENCE,
    'worker_lease_lost': _STORAGE_FENCE,
    DISPATCH_GRANT_REVOKED: AbortCause(
        AbortInitiator.DISPATCH_AUTHORITY, 'project dispatch authority ({reason})', DISPATCH_GRANT_REVOKED),
    DISPATCH_AUTHORITY_LOST: AbortCause(
        AbortInitiator.DISPATCH_AUTHORITY, 'project dispatch authority ({reason})', DISPATCH_AUTHORITY_LOST),
    STUCK_NO_PROGRESS: AbortCause(AbortInitiator.STUCK_TASK_REAPER, 'stuck-task reaper'),
    'hallucination_loop': AbortCause(AbortInitiator.TOFU_GUARD, 'unattended tool-loop breaker', 'tool_loop'),
    AWAITING_USER_ACTION: AbortCause(AbortInitiator.TOFU_GUARD, 'user-action guard', 'tool_call_rejected'),
    'legacy_autopilot_retired': AbortCause(AbortInitiator.TOFU_GUARD, 'retired Legacy Autopilot', 'bad_request'),
})
_UNREGISTERED_REPORTED: set[str] = set()


def _report_unregistered(reason: str | None) -> None:
    if reason and reason not in _UNREGISTERED_REPORTED:
        _UNREGISTERED_REPORTED.add(reason)
        logger.error("[TurnVerdict] unregistered abort reason %r reads as a person's Stop; "
                     'register it in lib.turn_verdict.ABORT_CAUSES', reason)


def _abort_info(abort_reason: object) -> dict:
    info = _tail_call('turn_verdict.abort_info', {'abort_reason': str(abort_reason or '')})
    _report_unregistered(info.get('unregistered_reason'))
    return info


def abort_cause(abort_reason: object) -> AbortCause:
    """The registered cause of an ``_abort_reason`` stamp; a person's Stop when none was stamped."""
    reason = str(abort_reason or '')
    _abort_info(reason)
    return ABORT_CAUSES.get(reason, _PERSON)


def _stamped_by(initiator: AbortInitiator) -> frozenset[str]:
    return frozenset(r for r, c in ABORT_CAUSES.items() if c.initiator is initiator)


INTERNAL_FENCE_ABORT_REASONS = _stamped_by(AbortInitiator.STORAGE_FENCE)
DISPATCH_AUTHORITY_ABORT_REASONS = _stamped_by(AbortInitiator.DISPATCH_AUTHORITY)
RESTART_ABORT_REASONS = _stamped_by(AbortInitiator.SERVER_RESTART)
PAUSE_ABORT_REASONS = RESTART_ABORT_REASONS | _stamped_by(AbortInitiator.LEAD_HOLD)
PAUSE_SETTLEMENT_CAUSES = frozenset({'server_restart', LEAD_HOLD})

RESTART_CONTINUE_GUIDANCE = ("This was a server restart, not a person's Stop and not a "
                             'revoked authorization; continue the task when it resumes.')
HOLD_CONTINUE_GUIDANCE = ("This was your project lead's hold, not a person's Stop and not a "
                          'revoked authorization: the project dispatch grant is unchanged. '
                          'Continue the task when it resumes.')

CONTENT_FILTER_SETTLEMENT_KEY = '_contentFilterSettlement'
MODEL_REFUSAL_CAUSE = 'model_refusal'
GATEWAY_CONTENT_FILTER_CAUSE = 'content_filter'
CONTENT_FILTER_CAUSES = frozenset({MODEL_REFUSAL_CAUSE, GATEWAY_CONTENT_FILTER_CAUSE})


def system_abort_label(abort_reason: object) -> str:
    return str(_abort_info(abort_reason)['system_label'])


def pause_subject(abort_reason: object) -> str:
    return str(_tail_call('turn_verdict.abort_info', {'abort_reason': str(abort_reason or '')})['pause_subject'])


def pause_continue_guidance(abort_reason: object) -> str:
    return str(_tail_call('turn_verdict.abort_info', {'abort_reason': str(abort_reason or '')})['pause_continue_guidance'])


def stopped_tool_result(abort_reason: object) -> str:
    return str(_abort_info(abort_reason)['stopped_tool_result'])


def aborted_wait_text(abort_reason: object) -> str:
    return str(_abort_info(abort_reason)['aborted_wait_text'])


def dispatch_authority_stop_detail(reason: str, provenance: str = '') -> str:
    return str(_tail_call('turn_verdict.dispatch_authority_stop_detail', {
        'reason': reason, 'provenance': provenance,
    }))


@dataclass(frozen=True, slots=True)
class TurnTerminalEvidence:
    event_type: str
    finish_reason: str
    stream_state: ProviderStreamState | None
    has_error: bool
    aborted: bool
    task_status: str
    abort_reason: str = ''
    invocation_stop_reason: str = ''
    content_filter_cause: str = ''


@dataclass(frozen=True, slots=True)
class TurnVerdict:
    status: TurnStatus
    outcome: TurnOutcome
    cause: str
    evidence: TurnTerminationEvidence

    def __post_init__(self) -> None:
        if not isinstance(self.status, TurnStatus):
            raise TypeError('status must be a TurnStatus')
        if not isinstance(self.outcome, TurnOutcome):
            raise TypeError('outcome must be a TurnOutcome')
        if not isinstance(self.evidence, TurnTerminationEvidence):
            raise TypeError('evidence must be a TurnTerminationEvidence')
        _tail_call('turn_verdict.validate_verdict', {
            'status': self.status.value, 'outcome': self.outcome.value, 'evidence': self.evidence.value,
        })


class TerminalTaskFailure(RuntimeError):
    """A terminal consumer attempted to publish a failed task as output."""

    def __init__(self, verdict: TurnVerdict):
        self.verdict = verdict
        super().__init__(f'The model turn ended without a verified completion ({verdict.cause}).')


def parse_provider_stream_state(value: object) -> ProviderStreamState | None:
    """Parse an optional wire value; invalid explicit values fail closed."""
    if isinstance(value, ProviderStreamState):
        return value
    raw = _tail_call('turn_verdict.parse_stream_state', {
        'value': None if value is None else (value if isinstance(value, str) else str(value)),
    })
    return None if raw is None else ProviderStreamState(raw)


def terminal_finish_reason(task: Mapping[str, object]) -> str:
    """Project a terminal task's finish reason without inventing success."""
    wire = {k: task[k] for k in ('finishReason', 'finish_reason', 'status') if k in task}
    return str(_tail_call('turn_verdict.terminal_finish_reason', {'task': wire}, sanitize=True, strict=False))


def derive_turn_verdict(evidence: TurnTerminalEvidence) -> TurnVerdict:
    """Derive a verdict without any default-success branch."""
    res = _tail_call('turn_verdict.derive_verdict', {'evidence': {
        'event_type': evidence.event_type,
        'finish_reason': evidence.finish_reason,
        'stream_state': evidence.stream_state.value if evidence.stream_state is not None else None,
        'has_error': evidence.has_error,
        'aborted': evidence.aborted,
        'task_status': evidence.task_status,
        'abort_reason': evidence.abort_reason,
        'invocation_stop_reason': evidence.invocation_stop_reason,
        'content_filter_cause': evidence.content_filter_cause,
    }})
    _report_unregistered(res.get('unregistered_abort_reason'))
    return TurnVerdict(
        TurnStatus(res['status']),
        TurnOutcome(res['outcome']),
        res['cause'],
        TurnTerminationEvidence(res['evidence']),
    )


def derive_provider_stream_verdict(
    result: ProviderStreamResult,
    *,
    has_error: bool = False,
    aborted: bool = False,
    task_status: str = 'done',
) -> TurnVerdict:
    """Project typed provider evidence into the canonical turn verdict."""
    if not isinstance(result, ProviderStreamResult):
        raise TypeError('result must be a ProviderStreamResult')
    return derive_turn_verdict(TurnTerminalEvidence(
        event_type='done',
        finish_reason=result.provider_finish_reason or '',
        stream_state=result.state,
        has_error=has_error,
        aborted=aborted,
        task_status=task_status,
    ))


_TASK_EVIDENCE_KEYS = (
    'finishReason', 'finish_reason', 'streamState', 'stream_state', 'status',
    'aborted', '_abort_reason', '_invocationStopReason', CONTENT_FILTER_SETTLEMENT_KEY, 'error',
)
_EVENT_EVIDENCE_KEYS = ('type', 'finishReason', 'finish_reason', 'streamState', 'stream_state', 'error')


def _slice_wire(mapping: Mapping[str, object], keys: tuple[str, ...]) -> dict[str, object]:
    out: dict[str, object] = {}
    for k in keys:
        if k not in mapping:
            continue
        v = mapping[k]
        if isinstance(v, ProviderStreamState):
            out[k] = v.value
        elif k == 'error':
            out[k] = ({ek: v.get(ek) for ek in ('context', 'source', 'invocationStopReason')}
                      if isinstance(v, Mapping) else bool(v))
        elif k == CONTENT_FILTER_SETTLEMENT_KEY:
            out[k] = {'cause': v.get('cause')} if isinstance(v, Mapping) else None
        else:
            out[k] = v
    return out


def task_terminal_evidence(
    task: Mapping[str, object],
    terminal_event: Mapping[str, object] | None = None,
) -> TurnTerminalEvidence:
    """Extract one authoritative evidence record from task/event wire data."""
    event = terminal_event if isinstance(terminal_event, Mapping) else {}
    res = _tail_call('turn_verdict.task_terminal_evidence', {
        'task': _slice_wire(task, _TASK_EVIDENCE_KEYS),
        'event': _slice_wire(event, _EVENT_EVIDENCE_KEYS),
        'task_has_error': bool(task.get('error')),
        'event_has_error': bool(event.get('error')),
    }, sanitize=True, strict=False)
    ss = res['stream_state']
    return TurnTerminalEvidence(
        event_type=res['event_type'],
        finish_reason=res['finish_reason'],
        stream_state=None if ss is None else ProviderStreamState(ss),
        has_error=bool(res['has_error']),
        aborted=bool(res['aborted']),
        task_status=res['task_status'],
        abort_reason=res['abort_reason'],
        invocation_stop_reason=res['invocation_stop_reason'],
        content_filter_cause=res['content_filter_cause'],
    )


def derive_task_verdict(
    task: Mapping[str, object],
    terminal_event: Mapping[str, object] | None = None,
) -> TurnVerdict:
    return derive_turn_verdict(task_terminal_evidence(task, terminal_event))


def require_deliverable_task(
    task: Mapping[str, object],
    terminal_event: Mapping[str, object] | None = None,
) -> TurnVerdict:
    verdict = derive_task_verdict(task, terminal_event)
    if verdict.status is TurnStatus.FAILED:
        raise TerminalTaskFailure(verdict)
    return verdict


def normalize_turn_settlement(value: object, *, status: str) -> dict[str, object]:
    """Backfill the public settlement shape for historical/external rows."""
    wire = dict(value) if isinstance(value, Mapping) else {}
    if isinstance(wire.get('streamState'), ProviderStreamState):
        wire['streamState'] = wire['streamState'].value
    res = _tail_call('turn_verdict.normalize_settlement', {
        'value': wire, 'status': status or '',
    }, sanitize=True, strict=False)
    settlement = res['settlement']
    err_args = res.get('make_error_args')
    if err_args is not None:
        from lib.error_envelope import make_envelope
        settlement['error'] = make_envelope(**err_args)
    return settlement


__all__ = [
    'ABORT_CAUSES', 'AWAITING_USER_ACTION', 'AbortCause', 'AbortInitiator',
    'CONTENT_FILTER_CAUSES', 'CONTENT_FILTER_SETTLEMENT_KEY',
    'DISPATCH_AUTHORITY_ABORT_REASONS', 'DISPATCH_AUTHORITY_LOST', 'DISPATCH_GRANT_REVOKED',
    'GATEWAY_CONTENT_FILTER_CAUSE', 'INTERNAL_FENCE_ABORT_REASONS', 'LEAD_HOLD',
    'PAUSE_ABORT_REASONS', 'PAUSE_SETTLEMENT_CAUSES', 'MODEL_REFUSAL_CAUSE',
    'RESTART_ABORT_REASONS', 'RESTART_RECOVERY', 'STOPPED_ELSEWHERE',
    'TurnOutcome', 'TurnStatus', 'TerminalTaskFailure', 'TurnTerminalEvidence',
    'TurnTerminationEvidence', 'TurnVerdict', 'abort_cause', 'derive_task_verdict',
    'derive_provider_stream_verdict', 'derive_turn_verdict',
    'dispatch_authority_stop_detail', 'normalize_turn_settlement',
    'pause_continue_guidance', 'pause_subject', 'parse_provider_stream_state',
    'require_deliverable_task', 'stopped_tool_result', 'system_abort_label',
    'task_terminal_evidence', 'terminal_finish_reason',
]

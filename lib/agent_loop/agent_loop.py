"""lib/agent_loop/agent_loop.py — Shared multi-round tool-calling loop + abort seam (Rust-backed)."""

from __future__ import annotations

from collections import Counter
from typing import Any, Callable

from lib.llm.stream_result import (
    ProviderStreamResult,
    ProviderStreamState,
    require_verified_provider_stream_result,
)
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.tool_results.tool_call_identity import ensure_unique_tool_call_ids

logger = get_logger(__name__)

__all__ = [
    'AbortSignal', 'LoopDirective', 'LoopOutcome', 'run_agent_loop',
    'unparseable_tool_calls', 'agent_loop_checkpoint_limits',
    'detect_premature_close',
]

DEFAULT_MAX_RETRY_BONUS = 2
DEFAULT_MAX_CONSECUTIVE_TOOL_TIMEOUTS = 0
DEFAULT_MAX_CONSECUTIVE_NO_PROGRESS_ROUNDS = 0
DEFAULT_MAX_CONSECUTIVE_NONRETRYABLE_FAILURE_ROUNDS = 0


def detect_premature_close(_rnd: int, msg: Any, finish: Any, usage: Any) -> bool:
    """Return True when a round's provider stream did not verifiably finish."""
    state = ProviderStreamResult.from_legacy(
        msg if isinstance(msg, dict) else None, finish, usage).state
    return state not in (ProviderStreamState.PROVIDER_FINISHED, ProviderStreamState.CLIENT_ABORTED)


def unparseable_tool_calls(msg: dict) -> list:
    """Return the tool calls whose ``function.arguments`` is not valid JSON."""
    if not isinstance(msg, dict):
        return []
    return list(_tail_call(
        'agent_loop.unparseable_tool_calls',
        {'msg': {'tool_calls': msg.get('tool_calls')}},
        sanitize=True,
        strict=False,
    ))


class AbortSignal:
    """Uniform abort predicate over event, task-flag, and callback abort mechanisms."""

    __slots__ = ('_predicate', '_predicate_failure_logged')

    def __init__(self, predicate: Callable[[], bool]):
        self._predicate = predicate
        self._predicate_failure_logged = False

    @classmethod
    def from_event(cls, event) -> 'AbortSignal':
        return cls(lambda: bool(event.is_set()))

    @classmethod
    def from_task_flag(cls, task: dict, key: str = 'aborted') -> 'AbortSignal':
        return cls(lambda: bool(task.get(key)))

    @classmethod
    def from_callback(cls, fn: Callable[[], bool] | None) -> 'AbortSignal':
        return cls(lambda: False) if fn is None else cls(lambda: bool(fn()))

    @classmethod
    def never(cls) -> 'AbortSignal':
        return cls(lambda: False)

    @property
    def aborted(self) -> bool:
        try:
            return bool(self._predicate())
        except Exception as e:
            if not self._predicate_failure_logged:
                self._predicate_failure_logged = True
                logger.error(
                    '[AgentLoop] abort predicate raised — abort checks are degraded for this turn: %s',
                    e, exc_info=True, extra={'tofu_fingerprint': 'agent-loop.abort-predicate'})
            else:
                logger.debug('[AgentLoop] abort predicate raised again: %s', e)
            return False

    def is_set(self) -> bool:
        return self.aborted

    def __call__(self) -> bool:
        return self.aborted


class LoopDirective:
    """Typed control decision returned by optional runner policy hooks."""

    __slots__ = ('action', 'exit_reason', 'completed', 'aborted', 'halted')
    _PROCEED, _CONTINUE, _STOP = 'proceed', 'continue', 'stop'

    def __init__(
        self,
        action: str,
        *,
        exit_reason: str | None = None,
        completed: bool = False,
        aborted: bool = False,
        halted: bool = False,
    ):
        res = _tail_call('agent_loop.validate_directive', {
            'action': action,
            'exit_reason': exit_reason,
            'completed': bool(completed),
            'aborted': bool(aborted),
            'halted': bool(halted),
        })
        self.action = res['action']
        self.exit_reason = res['exit_reason']
        self.completed = bool(res['completed'])
        self.aborted = bool(res['aborted'])
        self.halted = bool(res['halted'])

    @classmethod
    def proceed(cls) -> 'LoopDirective':
        return cls(cls._PROCEED)

    @classmethod
    def continue_round(cls) -> 'LoopDirective':
        return cls(cls._CONTINUE)

    @classmethod
    def stop(cls, reason: str) -> 'LoopDirective':
        return cls(cls._STOP, exit_reason=reason)

    @classmethod
    def complete(cls, reason: str = 'completed') -> 'LoopDirective':
        return cls(cls._STOP, exit_reason=reason, completed=True)

    @classmethod
    def abort(cls, reason: str) -> 'LoopDirective':
        return cls(cls._STOP, exit_reason=reason, aborted=True)

    @classmethod
    def halt(cls, reason: str) -> 'LoopDirective':
        return cls(cls._STOP, exit_reason=reason, halted=True)


class LoopOutcome:
    """Result of :func:`run_agent_loop`."""

    __slots__ = (
        'aborted', 'completed', 'rounds', 'exit_reason', 'retry_bonus_used',
        'halted', 'consecutive_tool_timeouts',
        'consecutive_no_progress_rounds', 'consecutive_nonretryable_failure_rounds',
    )

    def __init__(
        self,
        aborted: bool = False,
        completed: bool = False,
        rounds: int = 0,
        exit_reason: str = 'running',
        retry_bonus_used: int = 0,
        halted: bool = False,
        consecutive_tool_timeouts: int = 0,
        consecutive_no_progress_rounds: int = 0,
        consecutive_nonretryable_failure_rounds: int = 0,
    ):
        self.aborted = aborted
        self.completed = completed
        self.rounds = rounds
        self.exit_reason = exit_reason
        self.retry_bonus_used = retry_bonus_used
        self.halted = halted
        self.consecutive_tool_timeouts = consecutive_tool_timeouts
        self.consecutive_no_progress_rounds = consecutive_no_progress_rounds
        self.consecutive_nonretryable_failure_rounds = consecutive_nonretryable_failure_rounds


def agent_loop_checkpoint_limits(
    *,
    max_retry_bonus=DEFAULT_MAX_RETRY_BONUS,
    max_consecutive_tool_timeouts=DEFAULT_MAX_CONSECUTIVE_TOOL_TIMEOUTS,
    max_consecutive_no_progress_rounds=DEFAULT_MAX_CONSECUTIVE_NO_PROGRESS_ROUNDS,
    max_consecutive_nonretryable_failure_rounds=DEFAULT_MAX_CONSECUTIVE_NONRETRYABLE_FAILURE_ROUNDS,
):
    """One default authority for execution and pre-execution recovery checks."""
    return _tail_call('agent_loop.checkpoint_limits', {
        'max_retry_bonus': max_retry_bonus,
        'max_consecutive_tool_timeouts': max_consecutive_tool_timeouts,
        'max_consecutive_no_progress_rounds': max_consecutive_no_progress_rounds,
        'max_consecutive_nonretryable_failure_rounds': max_consecutive_nonretryable_failure_rounds,
    })


def validate_agent_loop_checkpoint(checkpoint, *, expected_limits=None, require_continuable=True):
    """Validate completed-round state without running providers or tools."""
    res = _tail_call('agent_loop.validate_checkpoint', {
        'checkpoint': checkpoint,
        'expected_limits': expected_limits,
        'require_continuable': bool(require_continuable),
    }, sanitize=True, strict=False)
    if not res['needs_ledger']:
        return None
    from lib.agent_core.progress_ledger import ProgressLedgerV2
    ledger = ProgressLedgerV2.from_snapshot(checkpoint['progress'])
    if require_continuable:
        _tail_call('agent_loop.validate_checkpoint', {
            'checkpoint': checkpoint,
            'expected_limits': expected_limits,
            'require_continuable': True,
            'ledger_streaks': {
                'no_progress_streak': ledger.no_progress_streak,
                'nonretryable_failure_streak': ledger.nonretryable_failure_streak,
            },
        }, sanitize=True, strict=False)
    return ledger


def run_agent_loop(
    *,
    abort: AbortSignal,
    round_tools: Any,
    dispatch: Callable[[int, Any], ProviderStreamResult | tuple],
    execute_tool: Callable[[int, dict], Any] | None = None,
    on_round_result: Callable[[int, dict, Any, Any], None] | None = None,
    on_tool_round: Callable[[int, dict], None] | None = None,
    retry_bonus: Callable[[int, dict, Any, Any], bool] | None = None,
    max_retry_bonus: int = DEFAULT_MAX_RETRY_BONUS,
    before_round: Callable[[int], str | None] | None = None,
    execute_tools: Callable[[int, list], dict | None] | None = None,
    decide_round: Callable[[int, dict, Any, Any], LoopDirective | None] | None = None,
    before_tools: Callable[[int, dict], LoopDirective | None] | None = None,
    after_tools: Callable[[int, dict, dict | None], LoopDirective | None] | None = None,
    on_abort: Callable[[str, int, dict | None], str | None] | None = None,
    max_consecutive_tool_timeouts: int = DEFAULT_MAX_CONSECUTIVE_TOOL_TIMEOUTS,
    on_tool_timeout_state: Callable[[int, bool, int, int], None] | None = None,
    max_consecutive_no_progress_rounds: int = DEFAULT_MAX_CONSECUTIVE_NO_PROGRESS_ROUNDS,
    max_consecutive_nonretryable_failure_rounds: int = DEFAULT_MAX_CONSECUTIVE_NONRETRYABLE_FAILURE_ROUNDS,
    on_nonretryable_failure_state: Callable[[int, int, int], None] | None = None,
    progress_probe: Callable[[], dict] | None = None,
    on_round_end: Callable[[int], None] | None = None,
    resume_checkpoint: dict | None = None,
    initial_round: int = 0,
    on_checkpoint: Callable[[dict], None] | None = None,
) -> LoopOutcome:
    """Drive an LLM tool-calling loop until the model naturally completes."""
    if type(initial_round) is not int or initial_round < 0:
        raise ValueError('initial_round must be a non-negative integer')
    if resume_checkpoint is not None and initial_round != 0:
        raise ValueError('resume_checkpoint already owns the round frontier')
    outcome = LoopOutcome()
    checkpoint_limits = agent_loop_checkpoint_limits(
        max_retry_bonus=max_retry_bonus,
        max_consecutive_tool_timeouts=max_consecutive_tool_timeouts,
        max_consecutive_no_progress_rounds=max_consecutive_no_progress_rounds,
        max_consecutive_nonretryable_failure_rounds=max_consecutive_nonretryable_failure_rounds,
    )

    def apply_directive(directive: LoopDirective | None, *, hook_name: str, allow_continue: bool) -> str:
        if directive is None:
            return LoopDirective._PROCEED
        if not isinstance(directive, LoopDirective):
            raise TypeError('agent-loop policy hooks must return LoopDirective or None')
        res = _tail_call('agent_loop.apply_directive', {
            'action': directive.action,
            'exit_reason': directive.exit_reason,
            'completed': directive.completed,
            'aborted': directive.aborted,
            'halted': directive.halted,
            'hook_name': hook_name,
            'allow_continue': allow_continue,
        })
        patch = res.get('outcome_patch')
        if patch is not None:
            outcome.exit_reason = patch['exit_reason']
            outcome.completed = patch['completed']
            outcome.aborted = patch['aborted']
            outcome.halted = patch['halted']
        return res['action']

    def record_abort(phase: str, rnd: int, msg: dict | None = None) -> None:
        reason = f'aborted_{phase}'
        if on_abort is not None:
            caller_reason = on_abort(phase, rnd, msg)
            if caller_reason:
                reason = caller_reason
        outcome.aborted = True
        outcome.exit_reason = reason

    bonus = 0
    rnd = initial_round - 1
    claimed_tool_call_ids: set[str] = set()
    progress_ledger = None
    if max_consecutive_no_progress_rounds > 0 or max_consecutive_nonretryable_failure_rounds > 0:
        from lib.agent_core.progress_ledger import ProgressLedgerV2
        progress_ledger = ProgressLedgerV2()
    if resume_checkpoint is not None:
        progress_ledger = validate_agent_loop_checkpoint(resume_checkpoint, expected_limits=checkpoint_limits)
        if progress_ledger is not None:
            outcome.consecutive_no_progress_rounds = progress_ledger.no_progress_streak
            outcome.consecutive_nonretryable_failure_rounds = progress_ledger.nonretryable_failure_streak
        rnd = resume_checkpoint['next_round'] - 1
        bonus = resume_checkpoint['retry_bonus_used']
        outcome.retry_bonus_used = bonus
        outcome.consecutive_tool_timeouts = resume_checkpoint['consecutive_tool_timeouts']
        claimed_tool_call_ids = set(resume_checkpoint['claimed_tool_call_ids'])

    while True:
        rnd += 1
        if abort.aborted:
            record_abort('before_round', rnd)
            break
        if before_round is not None:
            reason = before_round(rnd)
            if reason:
                outcome.halted = True
                outcome.exit_reason = reason
                break

        dispatch_result = dispatch(rnd, round_tools)
        msg, finish, usage = dispatch_result
        outcome.rounds += 1
        if on_round_result is not None:
            on_round_result(rnd, msg, finish, usage)

        if retry_bonus is not None and bonus < max_retry_bonus and retry_bonus(rnd, msg, finish, usage):
            bonus += 1
            outcome.retry_bonus_used += 1
            continue

        if decide_round is not None:
            action = apply_directive(decide_round(rnd, msg, finish, usage), hook_name='decide_round', allow_continue=True)
            if action == LoopDirective._CONTINUE:
                continue
            if action == LoopDirective._STOP:
                break

        if abort.aborted:
            record_abort('post_stream', rnd, msg)
            break

        if isinstance(dispatch_result, ProviderStreamResult):
            require_verified_provider_stream_result(dispatch_result, context='agent-loop round')

        tool_calls = msg.get('tool_calls') if isinstance(msg, dict) else None
        if not tool_calls:
            outcome.completed = True
            outcome.exit_reason = 'completed'
            break

        if execute_tools is None:
            norm = _tail_call('agent_loop.normalize_tool_batch', {
                'tool_calls': [{} if isinstance(tc, dict) else None for tc in tool_calls],
            })
            normalized_calls = [tool_calls[i] for i in norm['keep_indices']]
            msg['tool_calls'] = normalized_calls
            tool_calls = normalized_calls
            malformed = int(norm['malformed_count'])
            if malformed:
                logger.warning('[AgentLoop] round %d: discarded %d non-object tool-call entr%s before history append',
                               rnd + 1, malformed, 'y' if malformed == 1 else 'ies')
            if norm['halted']:
                outcome.halted = True
                outcome.exit_reason = norm['exit_reason']
                break
            repaired_id_count = ensure_unique_tool_call_ids(
                tool_calls, claimed_tool_call_ids, id_prefix=f'agent_r{rnd}')
            if repaired_id_count:
                logger.warning('[AgentLoop] round %d: repaired %d blank/recycled tool call id(s) before history append',
                               rnd + 1, repaired_id_count)

        if on_tool_round is not None:
            on_tool_round(rnd, msg)

        if before_tools is not None:
            action = apply_directive(before_tools(rnd, msg), hook_name='before_tools', allow_continue=False)
            if action == LoopDirective._CONTINUE:
                continue
            if action == LoopDirective._STOP:
                break

        note = None
        direct_result_evidence: list[str] = []
        direct_result_evidence_complete = execute_tools is None
        if execute_tools is not None:
            note = execute_tools(rnd, tool_calls)
        else:
            for tc in tool_calls:
                if abort.aborted:
                    record_abort('between_tools', rnd, msg)
                    break
                visible_result = execute_tool(rnd, tc)
                if visible_result is None:
                    direct_result_evidence_complete = False
                else:
                    from lib.agent_core.progress_evidence import tool_result_evidence
                    direct_result_evidence.append(tool_result_evidence(tc, visible_result))
            if not outcome.aborted:
                from lib.agent_core.progress_evidence import counted_result_evidence
                note = {
                    'progress_evidence_ids': counted_result_evidence(Counter(direct_result_evidence)),
                    'result_evidence_complete': direct_result_evidence_complete,
                }

        if outcome.aborted:
            break

        if max_consecutive_tool_timeouts > 0:
            step = _tail_call('agent_loop.step_timeout_breaker', {
                'note': note if isinstance(note, dict) else None,
                'consecutive': outcome.consecutive_tool_timeouts,
                'limit': max_consecutive_tool_timeouts,
            }, sanitize=True, strict=False)
            outcome.consecutive_tool_timeouts = int(step['consecutive'])
            if on_tool_timeout_state is not None:
                on_tool_timeout_state(rnd, bool(step['timed_out']), outcome.consecutive_tool_timeouts,
                                      max_consecutive_tool_timeouts)
            if step['halted']:
                outcome.halted = True
                outcome.exit_reason = step['exit_reason']
                break

        if max_consecutive_no_progress_rounds > 0:
            assert progress_ledger is not None
            probe = progress_probe() if progress_probe is not None else {}
            ev = _tail_call('agent_loop.extract_progress_evidence', {
                'note': note if isinstance(note, dict) else {},
                'probe': probe if isinstance(probe, dict) else {},
            }, sanitize=True, strict=False)
            decision = progress_ledger.observe(
                tool_calls,
                world_version=ev['world_version'],
                evidence_ids=ev['evidence_ids'],
                verification=ev['verification'],
                evidence_complete=bool(ev['evidence_complete']),
            )
            outcome.consecutive_no_progress_rounds = int(decision['noProgressStreak'])
            if outcome.consecutive_no_progress_rounds >= max_consecutive_no_progress_rounds:
                logger.warning('[AgentLoop] no-progress breaker tripped at round %d: %d repeated call+world+visible-result rounds',
                               rnd + 1, outcome.consecutive_no_progress_rounds)
                outcome.halted = True
                outcome.exit_reason = 'no_progress'
                break

        if max_consecutive_nonretryable_failure_rounds > 0:
            assert progress_ledger is not None
            note_dict = note if isinstance(note, dict) else {}
            decision = progress_ledger.observe_nonretryable_failures(
                note_dict.get('nonretryable_failure_signatures') or ())
            outcome.consecutive_nonretryable_failure_rounds = int(decision['nonretryableFailureStreak'])
            if on_nonretryable_failure_state is not None:
                on_nonretryable_failure_state(rnd, outcome.consecutive_nonretryable_failure_rounds,
                                              max_consecutive_nonretryable_failure_rounds)
            if outcome.consecutive_nonretryable_failure_rounds >= max_consecutive_nonretryable_failure_rounds:
                logger.warning('[AgentLoop] terminal tool-failure breaker tripped at round %d: %d rounds with the same non-retryable failure',
                               rnd + 1, outcome.consecutive_nonretryable_failure_rounds)
                outcome.halted = True
                outcome.exit_reason = 'nonretryable_tool_failure'
                break

        if after_tools is not None:
            action = apply_directive(after_tools(rnd, msg, note), hook_name='after_tools', allow_continue=False)
            if action == LoopDirective._CONTINUE:
                continue
            if action == LoopDirective._STOP:
                break

        if on_round_end is not None:
            on_round_end(rnd)
        if on_checkpoint is not None:
            on_checkpoint(_tail_call('agent_loop.build_checkpoint', {
                'next_round': rnd + 1,
                'retry_bonus_used': bonus,
                'consecutive_tool_timeouts': outcome.consecutive_tool_timeouts,
                'claimed_tool_call_ids': list(claimed_tool_call_ids),
                'progress': progress_ledger.snapshot() if progress_ledger is not None else None,
                'limits': dict(checkpoint_limits),
            }))

    return outcome

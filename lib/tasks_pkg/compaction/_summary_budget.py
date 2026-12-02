"""Summary attempt lifecycle: cancellation and failure deduplication (Rust-backed)."""
import time

from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._summary_failure import (
    SUMMARY_FAILURE_CODES,
    _failure_matches_attempts,
    validate_summary_attempts,
    validate_summary_failure,
)

_BUDGET_FAILURE_REASONS = SUMMARY_FAILURE_CODES


def bounded_summary_task(task):
    """Tasks whose source must survive a failed summary, without lossy recovery."""
    from lib.tasks_pkg.invocation import is_child_invocation
    return isinstance(task, dict) and bool(
        task.get('_transientRuntime')
        or task.get('_invocationStorageFree')
        or is_child_invocation(task)
        or (task.get('id') and task.get('convId'))
        or (task.get('config') or {}).get('disableModelFallback'))


def summary_failure_reason(task):
    """Read current keyed-attempt failure; never revive an older task failure."""
    if not isinstance(task, dict):
        return ''
    state = task.get('_summaryAttemptBudget')
    if not isinstance(state, dict):
        state = task
    return str(state.get('_summaryBudgetFailure') or '')


class _SummaryAttemptState(dict):
    """Issued task/key state; copying or serializing retains data, never trust."""

    __slots__ = ('_owner_task', '_request_key', '_failure', '_attempts',
                 'projected_failure')

    def __init__(self, task, request_key):
        super().__init__(requestKey=request_key)
        self._owner_task = task
        self._request_key = request_key
        self._failure = None
        self._attempts = []
        self.projected_failure = None

    def __copy__(self):
        return dict(self)

    def __deepcopy__(self, memo):
        from copy import deepcopy
        return deepcopy(dict(self), memo)

    def is_current(self, task):
        return (self._owner_task is task
                and task.get('_summaryAttemptBudget') is self
                and type(self._request_key) is str and bool(self._request_key)
                and self.get('requestKey') == self._request_key)

    def validated_metadata(self):
        """Revalidate public fields against independently held safe snapshots."""
        attempts = validate_summary_attempts(self.get('_summaryAttempts'))
        if ('_summaryAttempts' in self and not attempts) or attempts != self._attempts:
            return None, []
        failure = validate_summary_failure(self.get('_summaryFailure'))
        if (failure != self._failure
                or (failure is not None and not _failure_matches_attempts(failure, attempts))):
            return None, attempts
        return failure, attempts

    def record_metadata(self, failure, attempts):
        """Store detached safe copies and invalidate the prior usage witness."""
        self.pop('_summaryFailure', None)
        self.pop('_summaryAttempts', None)
        self.projected_failure = None
        self._failure = dict(failure) if failure else None
        self._attempts = [dict(row) for row in attempts]
        if self._failure is not None:
            self['_summaryFailure'] = dict(self._failure)
        if self._attempts:
            self['_summaryAttempts'] = [dict(row) for row in self._attempts]


def cancel_summary_attempt(task):
    """Withdraw current issued failure authority when owner Stop wins later."""
    if not isinstance(task, dict):
        return
    state = task.get('_summaryAttemptBudget')
    if type(state) is _SummaryAttemptState and state.is_current(task):
        _failure, attempts = state.validated_metadata()
        state['_summaryBudgetFailure'] = 'summary_cancelled'
        state.record_metadata(None, attempts)


def _json_safe_arg(value):
    if value is None or isinstance(value, (str, bool, int, float)):
        return value
    if isinstance(value, list):
        return [_json_safe_arg(v) for v in value]
    if isinstance(value, dict):
        return {str(k): _json_safe_arg(v) for k, v in value.items() if isinstance(k, str)}
    return "__non_json__"


class SummaryBudget:
    """Compatibility name for a cancellation-only summary attempt guard."""

    def __init__(self, task, parent_abort=None, *, request_key=None):
        self.owner_task = task
        if request_key is None:
            self.task = task
        else:
            state = task.get('_summaryAttemptBudget')
            if (type(state) is not _SummaryAttemptState
                    or not state.is_current(task) or state.get('requestKey') != request_key):
                state = _SummaryAttemptState(task, request_key)
                task['_summaryAttemptBudget'] = state
            self.task = state
        self.parent_abort = parent_abort
        self.started = time.monotonic()

    def is_set(self):
        return bool(
            self.task.get('_summaryBudgetFailure')
            or (self.parent_abort and self.parent_abort()))

    def finish(self, success, *, failure_reason='summary_dispatch_failed',
               failure_evidence=None, attempts=None):
        """Settle one keyed attempt, including safe metadata without raw errors."""
        state = self.task if type(self.task) is _SummaryAttemptState else None
        if state is not None and not state.is_current(self.owner_task):
            return
        prior_failure, prior_attempts = state.validated_metadata() if state else (None, [])
        self.task['_summaryBudgetSpentSeconds'] = float(
            self.task.get('_summaryBudgetSpentSeconds') or 0) + max(
                0.0, time.monotonic() - self.started)
        cancelled = bool(self.parent_abort and self.parent_abort())
        res = _rust_bridge.call('summary_budget_settle', {
            'failure_reason': failure_reason if type(failure_reason) is str else None,
            'cancelled': cancelled,
            'success': bool(success),
            'prior_budget_failure': self.task.get('_summaryBudgetFailure') if isinstance(self.task.get('_summaryBudgetFailure'), str) else None,
            'prior_failure': prior_failure,
            'prior_attempts': prior_attempts,
            'failure_evidence': _json_safe_arg(failure_evidence) if failure_evidence is not None else None,
            'has_failure_evidence': failure_evidence is not None,
            'attempts': _json_safe_arg(attempts) if type(attempts) is list else ("__non_list__" if attempts is not None else None),
            'has_attempts': attempts is not None,
            'is_keyed': state is not None,
        })
        bf = res.get('budgetFailure')
        if bf is None:
            self.task.pop('_summaryBudgetFailure', None)
        else:
            self.task['_summaryBudgetFailure'] = bf
        if res.get('recordMetadata') and state is not None:
            state.record_metadata(res.get('safeFailure'), list(res.get('safeAttempts') or []))

    def project_usage(self, usage_out):
        """Publish the current key and detached safe metadata; never raw causes."""
        if not isinstance(usage_out, dict):
            return
        for key in ('_summaryRequestKey', '_summaryFailure', '_summaryAttempts'):
            usage_out.pop(key, None)
        state = self.task
        if type(state) is not _SummaryAttemptState or not state.is_current(self.owner_task):
            return
        failure, attempts = state.validated_metadata()
        usage_out['_summaryRequestKey'] = state['requestKey']
        if failure is not None and state.get('_summaryBudgetFailure') == failure['code']:
            usage_out['_summaryFailure'] = failure
            state.projected_failure = failure
        else:
            state.projected_failure = None
        if attempts:
            usage_out['_summaryAttempts'] = attempts

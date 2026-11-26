"""Summary failure at the admission guard defers when the prompt still fits.

TB2.1 v10 (2026-09-17): six trials died at ~128K of a 200K window when a
transient ``transport_error`` hit the L2 summary call under endpoint load —
the admission guard treated any summary failure as task-fatal even though
prompt + max_tokens still physically fit the window. The guard must now
proceed uncompacted (compaction retries on later rounds) whenever the
prompt physically fits, and keep the fatal path only for genuine overflow.
"""
from __future__ import annotations

import pytest

pytestmark = pytest.mark.unit


def _big_messages(target_tokens: int) -> list[dict]:
    # ~4 chars per token of filler across a realistic shape
    filler = 'x' * (target_tokens * 4 - 200)
    return [
        {'role': 'system', 'content': 'You are a coding agent.'},
        {'role': 'user', 'content': 'Fix the bug.'},
        {'role': 'assistant', 'content': filler},
        {'role': 'user', 'content': 'continue'},
    ]


def _task() -> dict:
    return {
        'id': 'admission-defer-1',
        'convId': 'admission-defer',
        '_userId': 1,
        'config': {'model': 'glm-5.3-m17', 'maxTokens': 65536,
                   'compaction': {}},
    }


def _patch_common(monkeypatch, admission, context_limit):
    def resolve(task, *, round_num, input_tokens=None):
        # Simulate an advisory rewrite target below a physical safety ceiling.
        # Deferral cannot borrow raw output or bypass that safety boundary.
        task['_contextBudgetDecision'] = {
            'contextWindowTokens': context_limit,
            'windowSafetyTokens': 140_000,
            'resolvedOutputTokens': 65_536,
        }
        return 140_000, 60_000
    monkeypatch.setattr(admission, '_resolved_ceiling', resolve)
    monkeypatch.setattr(admission, 'force_compact_if_needed',
                        lambda *a, **k: False)
    monkeypatch.setattr(
        admission, 'restore_checklist_context', lambda *a, **k: None)
    monkeypatch.setattr(
        admission, '_measure',
        lambda messages, tools, task, **kw: {
            'totalTokens': 128_000, 'messageTokens': 128_000,
            'toolSchemaTokens': 0})
    import lib.tasks_pkg.compaction._tokens as tokens_mod
    monkeypatch.setattr(
        tokens_mod, '_get_context_limit', lambda task: context_limit)


def test_summary_failure_defers_when_prompt_physically_fits(monkeypatch):
    from lib.tasks_pkg.compaction import _prompt_admission as admission

    _patch_common(monkeypatch, admission, 200_000)
    task = _task()
    task['_summaryBudgetFailure'] = 'summary_budget_exhausted'
    measurement = admission.enforce_dispatch_prompt_limit(
        _big_messages(128_000), [], task, round_num=5, model='glm-5.3-m17')
    # 128K + 65536 < 200K → proceed, not fatal.
    assert measurement['totalTokens'] == 128_000


def test_summary_failure_over_window_is_retryable_and_keeps_history(monkeypatch):
    """Over-window + failed summary is a retryable refusal, not a fatal turn.

    Regression 2026-11-27 (conv coordinator-3f091eb9): a summary dispatch
    rejection on the only auxiliary route left a 1.56M-token prompt; the
    admission guard raised a fatal ``internal`` error and the owner's Turn was
    discarded. Keeping the source intact is mandatory (no silent history
    loss), so the refusal is typed evidence for the existing bounded
    whole-turn retry: attempt 0 is admitted, the configured cap still stops
    the loop, and the message list is untouched.
    """
    from copy import deepcopy

    from lib.error_envelope import from_exception
    from lib.tasks_pkg.compaction import _prompt_admission as admission
    from lib.tasks_pkg.turn_retry import should_auto_retry_turn

    _patch_common(monkeypatch, admission, 130_000)
    task = _task()
    task['_summaryBudgetFailure'] = 'summary_dispatch_failed'
    messages = _big_messages(128_000)
    before = deepcopy(messages)
    with pytest.raises(admission.ContextCompactionError) as raised:
        admission.enforce_dispatch_prompt_limit(
            messages, [], task, round_num=5, model='glm-5.3-m17')

    assert messages == before, 'a failed summary must not drop history'
    assert raised.value.reason == 'summary_dispatch_failed'
    envelope = from_exception(
        raised.value, model='glm-5.3-m17', context='task-fatal',
        source='orchestrator')
    assert envelope['kind'] == 'context_compaction'
    assert envelope['retryable'] is True
    assert envelope['severity'] == 'warning'
    retry, backoff_s = should_auto_retry_turn(envelope, 0, task['config'])
    assert retry is True and backoff_s > 0
    # The shared whole-turn budget bounds the retries; this is not a spin.
    assert should_auto_retry_turn(envelope, 3, task['config']) == (False, 0.0)

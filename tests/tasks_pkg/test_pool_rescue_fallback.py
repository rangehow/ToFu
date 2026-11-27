"""Pool-rescue tests (owner directive 2026-08-03).

"Why does a 401/403 interrupt the turn instead of rotating to keys that DO
have permission? An error may surface ONLY when ALL keys are unavailable."

The fallback chain (primary → configured fallback model) covers two models.
When both fail — the incident: kimi-k3 (the fallback) is pinned by
``key_access`` to a single key whose AppId the vendor rejects with a durable
401 — the turn used to die with a "check your API keys" envelope while the
pool's other models sat healthy. ``_attempt_pool_rescue`` makes ONE more
pool-wide dispatch (non-strict, configured-default preferred, failed models excluded)
before any envelope may surface.

Pins:
  * fallback-model 401 + healthy pool → the RESCUE completes the round
    (pool_wide=True, failed models excluded), badge names the rescue model;
  * pool empty beyond the failed models → the original envelope path
    (unchanged);
  * disableModelFallback (explicit per-request opt-out) → NO rescue;
  * rescue dispatch itself failing → the original envelope path;
  * manager seam: ``stream_llm_response(pool_wide=True)`` dispatches
    non-strict with the soft preference and forwards exclude_models.

Run:  pytest tests/tasks_pkg/test_pool_rescue_fallback.py -m unit
"""
from __future__ import annotations

import lib.llm as _fallback_llm
import lib.tasks_pkg.llm_fallback._retry as _fallback_retry
import lib.tasks_pkg.llm_fallback._transport as _fallback_transport
import lib.tasks_pkg.llm_fallback._usage as _fallback_usage
import lib.tasks_pkg.manager._events as _fallback_events

import os
import sys
import threading

import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))


def _base_task(cfg=None):
    return {'id': 't-rescue01', 'convId': 'conv-rescue', '_userId': 1,
            '_coordinatorConversationPath': '',
            'config': cfg if cfg is not None else {},
            'content': '', 'thinking': '',
            'content_lock': threading.Lock(),
            'events': [], 'events_lock': threading.Lock()}


def _patch_common(monkeypatch, stream_impl, fallback='kimi-k3',
                  patch_fallback=True, rescue='kimi-k3'):
    import lib.tasks_pkg.llm_fallback._call as fb_pkg
    events = []
    monkeypatch.setattr(_fallback_transport, 'stream_llm_response', stream_impl)
    if patch_fallback:
        monkeypatch.setattr(_fallback_retry, '_get_fallback_model', lambda task: fallback)
    monkeypatch.setattr(
        _fallback_retry, '_get_pool_rescue_model',
        lambda failed: rescue if rescue and rescue not in set(failed or ()) else '')
    monkeypatch.setattr(_fallback_retry, '_flag_empty_stop_for_retry',
                        lambda *a, **kw: False)
    monkeypatch.setattr(_fallback_usage, '_emit_round_usage', lambda *a, **kw: None)
    monkeypatch.setattr(_fallback_events, 'append_event',
                        lambda task, ev: events.append(ev))
    return events


class _Gate:
    def __init__(self, has):
        self._has = has
        self.calls = []

    def has_capable_slots(self, *a, **kw):
        self.calls.append(kw)
        return self._has


def _set_gate(monkeypatch, has):
    gate = _Gate(has)
    monkeypatch.setattr('lib.llm_dispatch.factory.get_dispatcher',
                        lambda: gate)
    return gate


@pytest.mark.unit
class TestPoolRescue:
    def test_fallback_401_rescued_by_healthy_pool(self, monkeypatch):
        """Primary and configured fallback fail while the configured default
        remains healthy, so rescue tries that default before arbitrary slots."""
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append((body.get('model'), tag, kw))
            if len(calls) == 1:
                raise PermissionError_('429-saturated primary, whatever')
            if len(calls) == 2:
                raise PermissionError_('API HTTP 401: 无效的AppId: 1000000000000000001')
            return ({'role': 'assistant', 'content': 'rescued'}, 'stop',
                    {'prompt_tokens': 5, 'completion_tokens': 3,
                     '_dispatch': {'model': 'kimi-k3', 'key': 'k9'}})

        events = _patch_common(
            monkeypatch, _stream, fallback='glm-5.3', rescue='kimi-k3')
        gate = _set_gate(monkeypatch, has=True)

        task = _base_task()
        usage_acc, api_rounds = {}, []
        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5',
                   'messages': [{'role': 'user', 'content': 'hi'}]},
            'claude-opus-5', 0, 512, False, None,
            [{'role': 'user', 'content': 'hi'}],
            'low', False, usage_acc, api_rounds)

        assert len(calls) == 3, f'primary+fallback+rescue: {calls}'
        assert calls[1][2].get('max_429_attempts') == 3
        rescue_kw = calls[2][2]
        assert rescue_kw.get('pool_wide') is True, (
            'the rescue must dispatch NON-strict across the whole pool')
        assert rescue_kw.get('exclude_models') == {'claude-opus-5', 'glm-5.3'}, (
            'models already proven dead in this chain must not be re-tried '
            f'(got {rescue_kw.get("exclude_models")})')
        assert rescue_kw.get('max_429_attempts') == 3
        assert rescue_kw.get('pool_prefer_model') == 'kimi-k3'
        assert gate.calls and gate.calls[0].get('exclude_models') == {
            'claude-opus-5', 'glm-5.3'}

        assert res['_loop_action'] is None
        assert res['model'] == 'kimi-k3'
        assert res['finish_reason'] == 'stop'
        assert res['assistant_msg']['content'] == 'rescued'
        assert 'error' not in task, 'a rescued turn must not carry an envelope'

        # Badge: names the rescue model, keeps the original primary as from.
        assert task['_fallback_model'] == 'kimi-k3'
        assert task['_fallback_from'] == 'claude-opus-5'
        assert task['_fallback_kind'] == 'permission'
        assert 'permission' in task['_fallback_reason']

        # Honest accounting: the rescue round is billed into api_rounds.
        assert usage_acc.get('prompt_tokens') == 5
        assert any(r.get('model') == 'kimi-k3' and r.get('tag') == 'R1-RESCUE'
                   for r in api_rounds)
        assert any('其它可用模型' in (e.get('detail') or '') for e in events), (
            f'no rescue phase event: {events}')
        switches = [
            event for event in events
            if event.get('type') == 'model_fallback'
        ]
        switch = dict(switches[-1])
        # lib.agent_core.events stamps low-frequency boundaries with
        # emittedAt at construction; compare the semantic payload and pin
        # the stamp's shape separately.
        emitted_at = switch.pop('emittedAt', None)
        assert isinstance(emitted_at, (int, float)) and emitted_at > 0
        assert switch == {
            'type': 'model_fallback',
            'fallbackModel': 'kimi-k3',
            'fallbackFrom': 'glm-5.3',
            'fallbackKind': 'pool_rescue',
            'fallbackReason': task['_fallback_reason'],
        }

    def test_pool_rescue_discards_failed_fallback_prefix_not_accepted_work(self, monkeypatch):
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback
        calls = []

        def stream(task, body, **kwargs):
            calls.append((body.get('model'), kwargs.get('pool_wide', False)))
            if len(calls) == 1:
                raise PermissionError_('primary unavailable')
            if len(calls) == 2:
                task['content'] += 'unverified fallback prefix'
                raise PermissionError_('fallback unavailable')
            assert task['content'] == 'accepted prior work'
            return ({'role': 'assistant', 'content': 'rescued'}, 'stop',
                    {'prompt_tokens': 5, 'completion_tokens': 3,
                     '_dispatch': {'model': 'rescue-model', 'key': 'fixture'}})

        _patch_common(monkeypatch, stream, fallback='fallback-model', rescue='rescue-model')
        _set_gate(monkeypatch, has=True)
        task = _base_task()
        task['content'] = task['_round_base_content'] = 'accepted prior work'
        result = _llm_call_with_fallback(
            task, {'model': 'primary-model'}, 'primary-model', 2, 512,
            True, None, [{'role': 'user', 'content': 'task'}], 'low', False, {}, [])
        assert result['assistant_msg']['content'] == 'rescued'
        assert calls[:2] == [('primary-model', False), ('fallback-model', False)]
        assert len(calls) == 3 and calls[-1][1] is True
        assert task['content'] == 'accepted prior work'

    @pytest.mark.parametrize('rejection_kind', ['input-policy', 'model-refusal'])
    @pytest.mark.parametrize('logical_attributed', [False, True])
    def test_pool_input_policy_rejection_is_not_hidden_by_primary_failure(self, monkeypatch, rejection_kind, logical_attributed):
        from lib.llm import PermissionError_
        from lib.llm.llm_errors import ModelRefusalError, _classify_http_error
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback
        from lib.turn_verdict import CONTENT_FILTER_SETTLEMENT_KEY

        raw = ('{"error":{"code":"invalid_prompt","type":"invalid_request_error",'
               '"message":"your prompt was flagged as potentially violating our usage policy"}}')
        try:
            _classify_http_error(400, raw, 'rescue-model', '[test]')
        except Exception as error:
            rejection = error
        else:
            raise AssertionError('provider rejection was not classified')
        if rejection_kind == 'model-refusal':
            rejection = ModelRefusalError('wire-rescue-alias')
        if logical_attributed:
            rejection.logical_model = 'rescue-model'
        calls = []

        def stream(_task, body, **kwargs):
            calls.append((body.get('model'), kwargs.get('pool_wide', False)))
            if len(calls) < 3:
                raise PermissionError_('model unavailable')
            raise rejection

        _patch_common(monkeypatch, stream, fallback='fallback-model', rescue='rescue-model')
        _set_gate(monkeypatch, has=True)
        task = _base_task()
        result = _llm_call_with_fallback(
            task, {'model': 'primary-model'}, 'primary-model', 2, 512,
            True, None, [{'role': 'user', 'content': 'task'}], 'low', False, {}, [])
        assert len(calls) == 3 and calls[-1][1] is True
        assert result['finish_reason'] == 'content_filter'
        assert result['model'] == ('rescue-model' if logical_attributed else '')
        assert task[CONTENT_FILTER_SETTLEMENT_KEY]['error']['model'] == result['model']
        assert task[CONTENT_FILTER_SETTLEMENT_KEY]['error']['context'] == (
            'provider-input-policy' if rejection_kind == 'input-policy' else 'model-refusal')
        assert '_fallback_model' not in task

    def test_pool_empty_falls_through_to_envelope(self, monkeypatch):
        """No healthy slot beyond the failed models → original give-up."""
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append(kw)
            raise PermissionError_('401 everywhere')

        _patch_common(monkeypatch, _stream)
        _set_gate(monkeypatch, has=False)

        task = _base_task()
        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 2, 512,
            True, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])

        assert len(calls) == 2, 'no third (rescue) dispatch when pool is empty'
        assert res['_loop_action'] == 'break'
        assert res['finish_reason'] == 'error'
        assert task.get('error'), 'the original envelope must still surface'

    def test_disable_model_fallback_opts_out_of_rescue(self, monkeypatch):
        """An explicit per-request opt-out must skip the rescue entirely."""
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append(kw)
            raise PermissionError_('401')

        # patch_fallback=False → the REAL _get_fallback_model reads the
        # task's disableModelFallback flag and returns '' (no fallback).
        _patch_common(monkeypatch, _stream, patch_fallback=False)
        _set_gate(monkeypatch, has=True)

        task = _base_task(cfg={'disableModelFallback': True})
        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 0, 512,
            True, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])

        assert len(calls) == 1, 'opt-out must die on the first failure'
        assert not any(kw.get('pool_wide') for kw in calls)
        assert res['_loop_action'] == 'break'
        assert task.get('error')

    def test_rescue_dispatch_failure_keeps_original_envelope(self, monkeypatch):
        """Rescue tried and also failed → original give-up, honest envelope."""
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append(kw)
            raise PermissionError_('401 all the way down')

        _patch_common(monkeypatch, _stream)
        _set_gate(monkeypatch, has=True)

        task = _base_task()
        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 0, 512,
            True, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])

        assert len(calls) == 3, 'rescue was attempted before giving up'
        assert calls[2].get('pool_wide') is True
        assert res['_loop_action'] == 'break'
        assert res['finish_reason'] == 'error'
        assert task.get('error')

    def test_gate_probe_failure_still_attempts_rescue(self, monkeypatch):
        """A gate probe exception must not suppress the bounded rescue."""
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append(kw)
            if len(calls) < 3:
                raise PermissionError_('401')
            return ({'role': 'assistant', 'content': 'ok'}, 'stop', {})

        _patch_common(monkeypatch, _stream)

        def _boom():
            raise RuntimeError('dispatcher unavailable')

        monkeypatch.setattr('lib.llm_dispatch.factory.get_dispatcher', _boom)

        task = _base_task()
        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 0, 512,
            False, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])
        assert len(calls) == 3 and calls[2].get('pool_wide') is True
        assert res['assistant_msg']['content'] == 'ok'


@pytest.mark.unit
class TestFallbackTerminalSettlement:
    @pytest.mark.parametrize('fallback_error_factory', [
        lambda: RuntimeError('fallback transport exploded'),
        lambda: __import__(
            'lib.llm_dispatch._api_errors',
            fromlist=['DispatchRateLimitBudgetExceeded'],
        ).DispatchRateLimitBudgetExceeded(
            __import__('lib.llm.llm_errors', fromlist=['RateLimitError'])
            .RateLimitError('glm throttled', status_code=429),
            attempts=3,
            limit=3,
        ),
    ])
    def test_any_failed_fallback_returns_normal_done_error_path(
            self, monkeypatch, fallback_error_factory):
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback
        from lib.tasks_pkg.orchestrator._completion_receipt import build_done_event
        from lib.tasks_pkg.turn_retry import should_auto_retry_turn

        fallback_error = fallback_error_factory()
        calls = []

        def _stream(task, body, tag='', on_tool_call_ready=None, **kwargs):
            calls.append((tag, kwargs))
            if len(calls) == 1:
                raise PermissionError_('primary denied')
            raise fallback_error

        _patch_common(monkeypatch, _stream, fallback='glm-5.3')
        _set_gate(monkeypatch, has=False)
        task = _base_task()

        result = _llm_call_with_fallback(
            task, {'model': 'kimi-k3'}, 'kimi-k3', 0, 512,
            False, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])

        assert len(calls) == 2
        assert calls[1][1].get('max_429_attempts') == 3
        assert result['_loop_action'] == 'break'
        assert result['finish_reason'] == 'error'
        assert result['model'] == 'glm-5.3'
        assert task['error']['autoRetryExhausted'] is True
        assert task['error']['fallbackFailed'] is True
        assert task['error']['fallbackFrom'] == 'kimi-k3'
        assert task['error']['fallbackModel'] == 'glm-5.3'
        assert should_auto_retry_turn(task['error'], 0, {}) == (False, 0.0)

        done = build_done_event(
            task,
            cfg={},
            api_rounds=[],
            last_finish_reason=result['finish_reason'],
            last_stream_result=None,
            accumulated_usage={},
            last_usage=None,
            model=result['model'],
            thinking_depth=None,
        )
        assert done['type'] == 'done'
        assert done['finishReason'] == 'error'
        assert done['error'] is task['error']

        if hasattr(fallback_error, 'attempts'):
            assert task['error']['attempts'] == 3
            assert task['error']['limit'] == 3

    def test_vlm_to_text_fallback_marks_projection_source(
            self, monkeypatch):
        from lib.llm import PermissionError_
        import lib.tasks_pkg.llm_fallback._call as fallback

        calls = {'streams': 0, 'build_kwargs': None}

        def _stream(task, body, tag='', on_tool_call_ready=None, **kwargs):
            calls['streams'] += 1
            if calls['streams'] == 1:
                raise PermissionError_('primary denied')
            return ({'role': 'assistant', 'content': 'projected'}, 'stop', {})

        def _build(model, messages, **kwargs):
            calls['build_kwargs'] = kwargs
            return {'model': model, 'messages': list(messages)}

        _patch_common(monkeypatch, _stream, fallback='text-fallback')
        monkeypatch.setattr(_fallback_llm, 'build_body', _build)
        monkeypatch.setattr(
            _fallback_llm, 'model_supports_vision',
            lambda model: model == 'vision-primary')
        task = _base_task()

        result = fallback._llm_call_with_fallback(
            task, {'model': 'vision-primary'}, 'vision-primary', 0, 512,
            False, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, [])

        assert result['assistant_msg']['content'] == 'projected'
        assert calls['build_kwargs']['vision_fallback_from'] == \
            'vision-primary'

    def test_fallback_429_budget_config_is_clamped(self):
        from lib.tasks_pkg.llm_fallback._retry import (
            _fallback_max_429_attempts,
        )

        assert _fallback_max_429_attempts({}) == 3
        assert _fallback_max_429_attempts(
            {'config': {'fallbackMax429Attempts': '7'}}) == 7
        assert _fallback_max_429_attempts(
            {'config': {'fallbackMax429Attempts': 0}}) == 1
        assert _fallback_max_429_attempts(
            {'config': {'fallbackMax429Attempts': 999}}) == 16
        assert _fallback_max_429_attempts(
            {'config': {'fallbackMax429Attempts': True}}) == 3


@pytest.mark.unit
class TestStreamPoolWideSeam:
    """manager._stream.stream_llm_response forwards pool_wide correctly."""

    def _task(self):
        return {'id': 't-seam-001', 'convId': 'c-seam', 'config': {},
                '_userId': 1,
                'content': '', 'thinking': '',
                'content_lock': threading.Lock(),
                'events': [], 'events_lock': threading.Lock()}

    def _record_dispatch(self, monkeypatch):
        import lib.tasks_pkg.manager._stream as stream
        rec = {}

        def _ds(body, **kw):
            rec.update(kw)
            return ({'role': 'assistant', 'content': 'ok'}, 'stop', {})

        monkeypatch.setattr(stream, 'dispatch_stream', _ds)
        monkeypatch.setattr(
            stream, 'append_event',
            lambda task, event: task['events'].append(event),
        )
        return rec

    def test_pool_wide_dispatches_non_strict(self, monkeypatch):
        rec = self._record_dispatch(monkeypatch)
        from lib.tasks_pkg.manager._stream import stream_llm_response
        stream_llm_response(
            self._task(),
            {'model': 'kimi-k3',
             'messages': [{'role': 'user', 'content': 'hi'}]},
            pool_wide=True, pool_prefer_model='kimi-k3',
            exclude_models={'glm-5.3'})
        assert rec.get('prefer_model') == 'kimi-k3'
        assert rec.get('strict_model') is False
        assert rec.get('exclude_models') == {'glm-5.3'}

    def test_rescue_default_is_soft_and_skips_failed_models(self, monkeypatch):
        import lib
        from lib.tasks_pkg.llm_fallback._retry import _get_pool_rescue_model

        monkeypatch.setattr(lib, 'LLM_MODEL', 'kimi-k3')
        assert _get_pool_rescue_model({'gpt-5.6-sol', 'glm-5.3'}) == 'kimi-k3'
        assert _get_pool_rescue_model({'kimi-k3'}) == ''

    def test_default_stays_strict_on_body_model(self, monkeypatch):
        rec = self._record_dispatch(monkeypatch)
        from lib.tasks_pkg.manager._stream import stream_llm_response
        stream_llm_response(
            self._task(),
            {'model': 'kimi-k3',
             'messages': [{'role': 'user', 'content': 'hi'}]})
        assert rec.get('prefer_model') == 'kimi-k3'
        assert rec.get('strict_model') is True, (
            'the default user-facing path must stay model-pinned')

    def test_explicit_429_budget_is_forwarded(self, monkeypatch):
        rec = self._record_dispatch(monkeypatch)
        from lib.tasks_pkg.manager._stream import stream_llm_response
        stream_llm_response(
            self._task(),
            {'model': 'glm-5.3',
             'messages': [{'role': 'user', 'content': 'hi'}]},
            max_429_attempts=3)
        assert rec.get('max_429_attempts') == 3


@pytest.mark.unit
def test_rescue_round_is_labelled_and_priced_by_logical_model(monkeypatch):
    """A gateway wire spelling has no price row; the rescued round must carry
    the slot's logical model so settlement prices it from the model table."""
    from lib.llm import PermissionError_
    from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

    calls = []

    def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
        calls.append(tag)
        if len(calls) < 3:
            raise PermissionError_('API HTTP 401: denied')
        return ({'role': 'assistant', 'content': 'rescued'}, 'stop',
                {'prompt_tokens': 5, 'completion_tokens': 3,
                 '_dispatch': {'model': 'kunlunbedrock.kimi-k3-m17',
                               'logical_model': 'kimi-k3', 'key': 'k9'}})

    _patch_common(monkeypatch, _stream, fallback='glm-5.3', rescue='kimi-k3')
    _set_gate(monkeypatch, has=True)
    task = _base_task()
    api_rounds = []
    res = _llm_call_with_fallback(
        task, {'model': 'claude-opus-5',
               'messages': [{'role': 'user', 'content': 'hi'}]},
        'claude-opus-5', 0, 512, False, None,
        [{'role': 'user', 'content': 'hi'}],
        'low', False, {}, api_rounds)

    assert res['model'] == 'kimi-k3'
    assert task['_fallback_model'] == 'kimi-k3'
    assert [row['model'] for row in api_rounds
            if row.get('tag') == 'R1-RESCUE'] == ['kimi-k3']


@pytest.mark.unit
class TestRefusalOutsidePrimaryAndFallback:
    """A refusal on a rescue/reactive attempt is a content decision, not success.

    Observed 2026-11-09 in production: a pool rescue (``dfc3f386``, R239) and a
    reactive context-overflow retry (``5067a6b4``, R1) each finished
    ``content_filter``. Neither path classified it, so the empty answer was
    delivered as an ordinary round, no further fallback ran, and the refusal's
    ``stop_details`` category was stamped against the REQUESTED model by the
    finalizer backstop instead of the model that actually refused.
    """

    @staticmethod
    def _refusal_result(*, category='frontier_llm'):
        from lib.llm.stream_result import ProviderStreamResult
        return ProviderStreamResult.from_legacy(
            {'role': 'assistant', 'content': ''}, 'content_filter',
            {'prompt_tokens': 11, 'completion_tokens': 3,
             # The transport stamps the slot that actually answered; the
             # refusal must be attributed to it, not to the requested model.
             '_dispatch': {'model': 'kimi-k3', 'logical_model': 'kimi-k3',
                           'key': 'k9'},
             '_model_refusal': {'category': category,
                                'explanation': 'The request was declined.'}})

    def test_pool_rescue_refusal_settles_typed_without_adopting_empty_answer(
            self, monkeypatch):
        from lib.llm import PermissionError_
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback
        from lib.turn_verdict import CONTENT_FILTER_SETTLEMENT_KEY

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            if not kw.get('pool_wide'):
                raise PermissionError_('401: primary and fallback unavailable')
            return self._refusal_result()

        _patch_common(
            monkeypatch, _stream, fallback='glm-5.3', rescue='kimi-k3')
        _set_gate(monkeypatch, has=True)
        task = _base_task()
        api_rounds = []

        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 0, 512,
            True, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, api_rounds)

        assert res['_loop_action'] == 'break', (
            'a refused rescue attempt must not be adopted as the answer')
        assert res['finish_reason'] == 'content_filter'
        assert res['model'] == 'kimi-k3', (
            'settlement must name the model that refused, not the request model')
        assert 'error' not in task, (
            'a content_filter finish settles truncated, never task.error')
        stamped = task[CONTENT_FILTER_SETTLEMENT_KEY]
        assert stamped['cause'] == 'model_refusal'
        assert stamped['error']['model'] == 'kimi-k3'
        assert 'category: frontier_llm' in stamped['error']['detail']
        # The refused attempt is billed as non-authoring, its output retired.
        assert [row['tag'] for row in api_rounds] == ['R1-RESCUE-REFUSED']
        assert api_rounds[0]['responseAuthoring'] is False
        # A refused attempt produced nothing: no availability badge is left.
        assert '_fallback_model' not in task

    def test_reactive_retry_refusal_uses_configured_fallback_not_same_model(
            self, monkeypatch):
        from lib.llm.llm_errors import PromptTooLongError
        from lib.llm.stream_result import ProviderStreamResult
        from lib.tasks_pkg.llm_fallback import _recovery, _state
        from lib.tasks_pkg.llm_fallback._call import _llm_call_with_fallback

        calls = []
        state = {'phase': 'primary'}

        def _stream(task, body, tag='', on_tool_call_ready=None, **kw):
            calls.append(tag)
            if tag.endswith('-REACTIVE'):
                return self._refusal_result(category='cyber')
            if state['phase'] == 'primary':
                state['phase'] = 'after-primary'
                raise PromptTooLongError('prompt is too long')
            return ProviderStreamResult.from_legacy(
                {'role': 'assistant', 'content': 'Fallback answered.'}, 'stop',
                {'prompt_tokens': 7, 'completion_tokens': 2})

        _patch_common(monkeypatch, _stream, fallback='glm-5.3')
        monkeypatch.setattr(
            _recovery, '_prepare_reactive_retry_body',
            lambda task, body, *args, **kwargs: dict(body))
        monkeypatch.setattr(_state, '_reactive_compact_attempts', {})
        _set_gate(monkeypatch, has=True)
        task = _base_task()
        api_rounds = []

        res = _llm_call_with_fallback(
            task, {'model': 'claude-opus-5'}, 'claude-opus-5', 0, 512,
            True, None, [{'role': 'user', 'content': 'hi'}],
            'low', False, {}, api_rounds)

        assert res['_loop_action'] is None
        assert res['assistant_msg']['content'] == 'Fallback answered.'
        assert res['model'] == 'glm-5.3'
        assert 'R1-FALLBACK' in calls, (
            f'a reactive refusal must not resend the same model: {calls}')
        assert [row['tag'] for row in api_rounds] == [
            'R1-REACTIVE-REFUSED', 'R1-FALLBACK']


if __name__ == '__main__':
    pytest.main([__file__, '-v'])

#!/usr/bin/env python3
"""tests/llm_errors/test_classifier_vendor_transient.py — classifier-level guards for the
2026-07-26 yuju claude-opus-5 vendor-4xx storm (pt_48f29db9).

Companion to tests/providers/test_vendor_transient_dispatch.py (which pins the dispatch
-layer behaviour with hand-raised exceptions). This suite pins the SOURCE of
those exception types — ``_classify_http_error`` branch ORDER and the
transient-pattern boundary:

  1. Transient-worded 4xx ("请求失败,请稍后再尝试" / "try again later" /
     "temporarily unavailable" / "overloaded") → RateLimitError(is_gateway=
     True) carrying the REAL status — never PermissionError_ (auth) and
     never BadRequestError (deterministic).
  2. Deterministic residual 400 (vendor invalid_request — e.g. "signature:
     Field required") → BadRequestError, so dispatch releases the slot
     instead of feeding the 300s consecutive-error lockout.
  3. The transient pattern list stays CONSERVATIVE: bare "try again" (no
     "later") must NOT match — a deterministic "invalid …, try again" body
     is still BadRequestError.
  4. The pre-existing specific 400 shapes (token-limit / image / prompt-
     too-long / stream-only) and 429/402 quota classification are unchanged.
  5. The retry-HUD reasonKeys the dispatcher emits ('Upstream error' /
     'Waiting for model (retry backoff)') have i18n strings — otherwise the
     missing-translation tripwire fires in production.

Run:  PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 pytest tests/llm_errors/test_classifier_vendor_transient.py -m unit
"""
from __future__ import annotations

import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))

pytestmark = [pytest.mark.auth_mode('open'), pytest.mark.unit]

_VENDOR_TRANSIENT_ZH = '{"error":{"message":"请求失败,请稍后再尝试"},' \
                       '"ext":{"error":{"source":"UPSTREAM_VENDOR"}}}'


@pytest.mark.unit
class TestTransient4xxReclassification:

    def test_transient_400_becomes_gateway_ratelimit(self):
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(400, _VENDOR_TRANSIENT_ZH, 'm', '[t]')
        assert ei.value.is_gateway is True
        assert ei.value.status_code == 400, 'the REAL status must ride along'

    def test_transient_403_is_not_auth(self):
        """The incident shape: vendor outage wrapped as 403 — must NOT be
        treated as PermissionError_ (pair exclusion as auth failure)."""
        from lib.llm.llm_errors import PermissionError_, RateLimitError, _classify_http_error
        try:
            _classify_http_error(403, _VENDOR_TRANSIENT_ZH, 'm', '[t]')
        except PermissionError_:
            pytest.fail('a vendor-transient 403 was misclassified as an auth failure')
        except RateLimitError as e:
            assert e.is_gateway is True and e.status_code == 403

    @pytest.mark.parametrize('phrase', ['try again later',
                                        'temporarily unavailable',
                                        'overloaded'])
    def test_transient_english_phrases(self, phrase):
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(400, f'{{"error":{{"message":"{phrase}"}}}}', 'm', '[t]')
        assert ei.value.is_gateway is True

    def test_gateway_heap_exhaustion_400_rotates(self):
        """2026-10-31 task d9a651dc round 28: the AIGC gateway's own servlet
        ran out of heap while validating a body it accepted on every other
        attempt. As BadRequestError it excluded healthy pairs and forced the
        request off the Deployment that held its encrypted state."""
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        body = ('{"status":400,"message":"Handler dispatch failed; nested '
                'exception is java.lang.OutOfMemoryError: Java heap space",'
                '"data":null,"ext":{"error":{"source":"AIGC",'
                '"service":"aigc","stage":"validation"}}}')
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(400, body, 'kunlunbedrock.gpt-6.1-sol-m17', '[t]')
        assert ei.value.is_gateway is True
        assert ei.value.status_code == 400


@pytest.mark.unit
class TestDeterministic400Boundary:

    def test_signature_400_is_bad_request(self):
        """The epic's original poison: deterministic vendor rejection."""
        from lib.llm.llm_errors import BadRequestError, RateLimitError, _classify_http_error
        try:
            _classify_http_error(
                400, '{"error":{"type":"invalid_request_error",'
                     '"message":"messages.1.content.0.signature: Field required"}}',
                'm', '[t]')
        except RateLimitError:
            pytest.fail('a deterministic 400 was misclassified as transient — '
                        'it would rotate keys forever with a poisoned payload')
        except BadRequestError:
            pass  # the release-the-slot branch

    def test_echoed_stack_trace_stays_a_payload_rejection(self):
        """Only the servlet wrapper's phrasing marks a gateway heap fault; a
        rejection that merely quotes a user's Java stack trace is not one."""
        from lib.llm.llm_errors import BadRequestError, _classify_http_error
        with pytest.raises(BadRequestError):
            _classify_http_error(
                400, '{"error":{"type":"invalid_request_error","message":'
                     '"Invalid input[2].content: Exception in thread main '
                     'java.lang.OutOfMemoryError: Java heap space"}}',
                'm', '[t]')

    def test_bare_try_again_does_not_match_transient(self):
        """Pattern conservatism: 'try again' WITHOUT 'later' is not proof of
        a transient — deterministic invalid bodies stay BadRequestError."""
        from lib.llm.llm_errors import BadRequestError, _classify_http_error
        with pytest.raises(BadRequestError):
            _classify_http_error(400, 'invalid request shape, please try again',
                                 'm', '[t]')

    def test_specific_400_shapes_unchanged(self):
        from lib.llm.llm_errors import (InvalidImageError, PromptTooLongError,
                                    StreamOnlyError, _classify_http_error)
        with pytest.raises(PromptTooLongError):
            _classify_http_error(400, 'prompt is too long', 'm', '[t]')
        with pytest.raises(InvalidImageError):
            _classify_http_error(400, 'invalid image content', 'm', '[t]')
        with pytest.raises(StreamOnlyError):
            _classify_http_error(400, 'this model only support stream mode', 'm', '[t]')

    def test_unknown_status_still_generic(self):
        from lib.llm.llm_errors import BadRequestError, _classify_http_error
        with pytest.raises(Exception) as ei:
            _classify_http_error(418, 'teapot', 'm', '[t]')
        assert not isinstance(ei.value, BadRequestError)


@pytest.mark.unit
class TestStatusCodeStamps:

    def test_429_stamps_429(self):
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(429, 'rate limit exceeded', 'm', '[t]')
        assert ei.value.status_code == 429
        assert ei.value.is_gateway is False

    def test_credential_billing_400_still_rotates_credentials(self):
        """A dead balance is not a request-shape rejection, whatever the status."""
        from lib.llm.llm_errors import BadRequestError, RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(
                400, '{"error":{"code":"insufficient_quota","message":"x"}}',
                'm', '[t]')
        assert not isinstance(ei.value, BadRequestError)
        assert ei.value.is_quota is True
        assert ei.value.status_code == 400
        assert ei.value.is_gateway is False

    def test_quota_429_still_quota(self):
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(429, 'insufficient_quota', 'm', '[t]')
        assert ei.value.is_quota is True
        assert ei.value.is_gateway is False

    @pytest.mark.parametrize('code', [502, 503, 504])
    def test_gateway_throttle_stamps_real_code(self, code):
        from lib.llm.llm_errors import RateLimitError, _classify_http_error
        with pytest.raises(RateLimitError) as ei:
            _classify_http_error(code, 'upstream down', 'm', '[t]')
        assert ei.value.is_gateway is True
        assert ei.value.status_code == code


@pytest.mark.unit
class TestRetryLabelI18nCoverage:
    """The two reasonKeys the dispatcher emits must have i18n strings, or the
    missing-translation tripwire (_reportMissingTranslation) fires in prod."""

    def test_reasonkey_mapping_exists(self):
        from lib.llm_dispatch.retry_i18n import RETRY_REASON_KEYS
        assert RETRY_REASON_KEYS.get('Upstream error') == 'stream.retryReason.upstreamError'
        assert RETRY_REASON_KEYS.get('Waiting for model (retry backoff)') == \
            'stream.retryReason.waitingBackoff'

    def test_i18n_strings_exist(self):
        import json
        import pathlib
        locale_root = (pathlib.Path(__file__).resolve().parent.parent.parent
                       / 'frontend' / 'src' / 'i18n' / 'locales')
        for path in locale_root.glob('*.json'):
            catalog = json.loads(path.read_text(encoding='utf-8'))
            assert 'stream.retryReason.upstreamError' in catalog, path.name
            assert 'stream.retryReason.waitingBackoff' in catalog, path.name
            # strict-mode gateway HUD keys (owner directive 2026-08-18)
            assert 'stream.phase.retryGateway' in catalog, path.name
            assert 'stream.phase.gatewayOutageFinal' in catalog, path.name

    def test_retry_phase_fields_maps_labels(self):
        from lib.llm_dispatch.retry_i18n import retry_phase_fields
        # Gateway/outage token → dedicated key (owner directive 2026-08-18:
        # strict mode waits out gateway 5xx on the PINNED model — the HUD
        # must say "backend gateway issue, no model switch", not the generic
        # retry shape).
        f = retry_phase_fields(model='m', attempt=1, reason='Upstream error',
                               status_code=403)
        assert f['detailKey'] == 'stream.phase.retryGateway'
        assert f['detailArgs']['status'] == 403
        f = retry_phase_fields(model='m', attempt=1,
                               reason='Waiting for model (retry backoff)',
                               status_code=0)
        assert f['detailKey'] == 'stream.phase.retryCooldownWait'
        assert f['detailArgs']['reasonKey'] == 'stream.retryReason.waitingBackoff'
        assert 'attempt' not in f['detailArgs']
        # regression pin: a real 429 status still wins the rate-limited branch
        f = retry_phase_fields(model='m', attempt=1, reason='x', status_code=429)
        assert f['detailKey'] == 'stream.phase.retryRateLimited'


# ══════════════════════════════════════════════════════════
#  Provider media-fetch timeout — 2026-11-25 Alibaba Model Studio
# ══════════════════════════════════════════════════════════

# The exact production body (logs/app.log, 2026-11-25 14:52:24, task
# 79ba205e round 74). The request carried three inline base64 images and no
# URL; the gateway's own media staging/inspection download timed out and it
# reported that temporary condition as invalid_parameter_error HTTP 400. As a
# deterministic BadRequestError it killed a 74-round Turn with no retry.
_MULTIMODAL_FETCH_TIMEOUT_400 = (
    'API HTTP 400: {"error":{"code":"invalid_parameter_error","param":null,'
    '"message":"An error occurred in model serving, error message is: '
    '[Temporary multimodal download failure: timeout]",'
    '"type":"invalid_request_error"},'
    '"id":"chatcmpl-f04b7ddc-b1c9-985d-a722-9b6b56390eda"}')


@pytest.mark.unit
class TestMultimodalFetchTimeoutIsRetryable:

    def test_temporary_multimodal_fetch_timeout_retries_same_request(self):
        """THE 2026-11-25 14:52 production body must use the same-key retry
        budget, never die as a deterministic payload rejection."""
        from lib.llm.llm_errors import RetryableAPIError, _classify_http_error
        with pytest.raises(RetryableAPIError) as ei:
            _classify_http_error(400, _MULTIMODAL_FETCH_TIMEOUT_400,
                                 'deepseek-v4.1-flash-1017', '[t]')
        assert ei.value.status_code == 400
        assert 'Temporary multimodal download failure' in str(ei.value)
        assert '{"error"' not in str(ei.value)

    def test_data_inspection_timeout_retries_same_request(self):
        """The vendor's documented sibling wording classifies identically."""
        from lib.llm.llm_errors import RetryableAPIError, _classify_http_error
        raw = ('API HTTP 400: {"error":{"message":"Download the media '
               'resource timed out during the data inspection process."}}')
        with pytest.raises(RetryableAPIError):
            _classify_http_error(400, raw, 'm', '[t]')

    def test_predicate_is_conservative(self):
        from lib.llm.llm_errors import _is_multimodal_fetch_transient
        assert _is_multimodal_fetch_transient(
            'Temporary multimodal download failure: timeout')
        assert _is_multimodal_fetch_transient(
            'download the media resource timed out during the data inspection')
        assert not _is_multimodal_fetch_transient('invalid image: too large')
        assert not _is_multimodal_fetch_transient('signature: Field required')
        assert not _is_multimodal_fetch_transient('')
        assert not _is_multimodal_fetch_transient(None)

    def test_real_image_and_payload_rejections_are_unchanged(self):
        from lib.llm.llm_errors import (
            BadRequestError, InvalidImageError, _classify_http_error)
        with pytest.raises(InvalidImageError):
            _classify_http_error(
                400, 'API HTTP 400: could not process image', 'm', '[t]')
        with pytest.raises(BadRequestError):
            _classify_http_error(
                400, 'API HTTP 400: invalid request: signature: Field required',
                'm', '[t]')

    def test_transport_retries_the_classified_body_then_succeeds(self, monkeypatch):
        """The classified 400 must reach stream_chat's same-key retry loop and
        the identical body must be able to succeed on the next attempt — the
        behaviour the 2026-11-25 74-round Turn lacked."""
        import lib.llm.stream as _stream_mod
        from lib.llm.llm_errors import _classify_http_error

        monkeypatch.setattr(_stream_mod, 'abortable_sleep', lambda *a, **k: None)
        calls = {'n': 0}
        bodies = []

        def _fake_once(body, **kwargs):
            calls['n'] += 1
            bodies.append(dict(body))
            if calls['n'] == 1:
                _classify_http_error(
                    400, _MULTIMODAL_FETCH_TIMEOUT_400,
                    'deepseek-v4.1-flash-1017', '[t]')
            return ({'role': 'assistant', 'content': 'ANSWER',
                     'reasoning_content': ''}, 'stop',
                    {'prompt_tokens': 10})

        monkeypatch.setattr(_stream_mod, '_stream_chat_once', _fake_once)
        body = {'model': 'deepseek-v4.1-flash-1017', 'messages': []}
        message, finish, _usage = _stream_mod.stream_chat(body)

        assert calls['n'] == 2, 'the temporary fetch timeout must be retried'
        assert bodies[0] == bodies[1], 'a same-key retry resends the same body'
        assert message['content'] == 'ANSWER'
        assert finish == 'stop'


if __name__ == '__main__':
    sys.exit(pytest.main([__file__, '-v']))

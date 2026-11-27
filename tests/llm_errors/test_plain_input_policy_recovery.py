"""A narrowly identified, synthetic plain-text provider refusal is not a bad payload.

The provider body below is a synthetic example of the exact operator-reported
wording, not a recording of a real request or provider wire response.
"""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from tests.support.provider_refusal import PLAIN_INPUT_POLICY_BODY as POLICY_BODY

from lib.llm.llm_errors import (
    AbortedError,
    BadRequestError,
    PermissionError_,
    ProviderInputPolicyError,
    RateLimitError,
    _classify_http_error,
)

pytestmark = pytest.mark.unit

@pytest.mark.parametrize('body', [POLICY_BODY, POLICY_BODY + '.', 'API HTTP 400: ' + POLICY_BODY])
def test_exact_plain_http_400_is_typed_provider_input_policy(body):
    with pytest.raises(ProviderInputPolicyError) as caught:
        _classify_http_error(400, body, 'fixture-model', '[synthetic]')
    assert caught.value.model == 'fixture-model'
    assert caught.value.status_code == 400
    assert POLICY_BODY in str(caught.value)


def test_stream_http_response_uses_the_same_typing():
    from lib.llm._sse_core import classify_status_error
    with pytest.raises(ProviderInputPolicyError) as caught:
        classify_status_error(400, POLICY_BODY, body={'model': 'fixture-model'},
                              log_prefix='[synthetic]', raw_dumper=SimpleNamespace(enabled=False))
    assert POLICY_BODY in str(caught.value)


@pytest.mark.parametrize('body', [
    'invalid_prompt: invalid request body',
    'invalid_prompt: Invalid prompt: your prompt was flagged as potentially violating a rule',
    'example supplied by user: ' + POLICY_BODY,
    POLICY_BODY + ' and additional malformed payload details',
    '{"error":{"message":"' + POLICY_BODY + '"}}',
    '{"error":{"code":"other","message":"' + POLICY_BODY + '"}}',
])
def test_ambiguous_or_quoted_bodies_remain_bad_requests(body):
    with pytest.raises(BadRequestError):
        _classify_http_error(400, body, 'fixture-model', '[synthetic]')


@pytest.mark.parametrize('status, body, expected, quota', [
    (429, POLICY_BODY, RateLimitError, False),
    (429, '{"error":{"code":"insufficient_quota","message":"credit exhausted"}}',
     RateLimitError, True),
    (401, POLICY_BODY, PermissionError_, None),
    (403, POLICY_BODY, PermissionError_, None),
    (402, POLICY_BODY, RateLimitError, True),
])
def test_status_priority_keeps_rate_quota_and_auth_separate(status, body, expected, quota):
    with pytest.raises(expected) as caught:
        _classify_http_error(status, body, 'fixture-model', '[synthetic]')
    if quota is not None:
        assert caught.value.is_quota is quota


def test_user_abort_is_a_distinct_exception():
    assert not isinstance(AbortedError('synthetic cancellation'), ProviderInputPolicyError)

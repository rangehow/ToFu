"""OpenCode Go provider usage: documented meters, auth and explicit absence.

The Settings card shows the plan's own usage only when the provider answered;
a missing key, an uncovered key or an unreachable endpoint stays an explicit
``unavailable`` and is never replaced by a local estimate.
"""

from __future__ import annotations

import copy
import types
from unittest import mock

import pytest

pytestmark = pytest.mark.unit

from lib.provider import opencode_go_usage as usage


DOCUMENTED_PAYLOAD = {
    'usage': {
        'rolling': {'status': 'ok', 'percent': 30,
                    'resetsAt': '2026-11-21T15:00:00.000Z'},
        'weekly': {'status': 'rate-limited', 'percent': 100,
                   'resetsAt': '2026-11-23T00:00:00.000Z'},
        'monthly': {'status': 'ok', 'percent': 50,
                    'resetsAt': '2026-12-01T00:00:00.000Z'},
    },
}

_DOCUMENT = {
    'providers': [{'provider_id': 'opencode_go', 'brand': 'opencode'}],
    'provider_accesses': [
        {'provider_access_id': 'pa_go', 'provider_id': 'opencode_go'},
        {'provider_access_id': 'pa_other', 'provider_id': 'other_plan'},
    ],
    'credentials': [
        {'credential_id': 'cred_other', 'provider_access_id': 'pa_other',
         'enabled': True, 'kind': 'api_key', 'secret_reference': 'other'},
        {'credential_id': 'cred_go', 'provider_access_id': 'pa_go',
         'enabled': True, 'kind': 'api_key', 'secret_reference': 'go-key'},
    ],
}


class FakeRepository:
    def __init__(self, document=None, secret='sk-opencode-go'):
        self.document = document if document is not None else _DOCUMENT
        self.secret = secret
        self.resolved = []

    def get(self, boundary):
        return types.SimpleNamespace(document=self.document)

    def resolve_secret(self, boundary, secret_reference,
                       subscription_account=False):
        self.resolved.append(secret_reference)
        if isinstance(self.secret, BaseException):
            raise self.secret
        return self.secret


def _response(payload, status=200):
    return types.SimpleNamespace(
        status_code=status, content=b'{}', json=lambda: payload)


def test_documented_payload_projects_the_three_go_meters():
    snapshot = usage.parse_opencode_go_usage(DOCUMENTED_PAYLOAD, now=1000)

    assert snapshot['source'] == 'provider_api'
    assert snapshot['captured_at'] == 1000
    assert [window['name'] for window in snapshot['windows']] == [
        'rolling', 'weekly', 'monthly']
    rolling, weekly, monthly = snapshot['windows']
    assert rolling['used_percent'] == 30.0
    assert rolling['remaining_percent'] == 70.0
    assert rolling['resets_at'] == 1795273200
    assert rolling['status'] == 'ok'
    assert weekly['status'] == 'rate-limited'
    assert monthly['remaining_percent'] == 50.0


def test_shape_drift_never_manufactures_a_meter():
    assert usage.parse_opencode_go_usage(None) is None
    assert usage.parse_opencode_go_usage({}) is None
    assert usage.parse_opencode_go_usage({'usage': []}) is None
    assert usage.parse_opencode_go_usage({'usage': {'rolling': {}}}) is None
    assert usage.parse_opencode_go_usage(
        {'usage': {'rolling': {'percent': True}}}) is None
    assert usage.parse_opencode_go_usage(
        {'usage': {'unknown': {'percent': 10}}}) is None


def test_percent_is_clamped_and_unknown_reset_is_omitted():
    snapshot = usage.parse_opencode_go_usage(
        {'usage': {'rolling': {'percent': 250},
                   'weekly': {'percent': 12, 'resetsAt': 'not-a-time'}}},
        now=5)

    assert snapshot['windows'] == [
        {'name': 'rolling', 'used_percent': 100.0,
         'remaining_percent': 0.0},
        {'name': 'weekly', 'used_percent': 12.0,
         'remaining_percent': 88.0},
    ]


def test_reader_uses_the_connected_key_and_reports_live_meters():
    repository = FakeRepository()
    seen = {}

    def fake_get(url, **options):
        seen['url'] = url
        seen['headers'] = dict(options.get('headers') or {})
        return types.SimpleNamespace(
            status_code=200, content=b'{}',
            json=lambda: DOCUMENTED_PAYLOAD)

    with mock.patch('lib.http_transport.client.http_get', fake_get):
        result = usage.read_opencode_go_usage(repository, boundary='owner')

    assert seen['url'] == 'https://opencode.ai/inference/go/v1/usage'
    assert seen['headers']['Authorization'] == 'Bearer sk-opencode-go'
    assert repository.resolved == ['go-key']
    assert result['status'] == 'ok'
    assert result['source'] == 'provider_api'
    assert len(result['windows']) == 3


def test_reader_without_a_connected_plan_reports_not_connected():
    repository = FakeRepository(document={'providers': []})

    with mock.patch('lib.http_transport.client.http_get') as get:
        result = usage.read_opencode_go_usage(repository, boundary='owner')

    assert result == {'source': 'provider_api', 'status': 'unavailable',
                      'reason': 'not_connected'}
    get.assert_not_called()


def test_provider_auth_and_transport_failures_stay_explicit():
    cases = [(401, 'unauthorized'), (403, 'entitlement'),
             (500, 'http_500')]
    for status, reason in cases:
        with mock.patch('lib.http_transport.client.http_get',
                        return_value=_response({}, status=status)):
            result = usage.read_opencode_go_usage(FakeRepository(),
                                                  boundary='owner')
        assert result['status'] == 'unavailable'
        assert result['reason'] == reason

    with mock.patch('lib.http_transport.client.http_get',
                    side_effect=RuntimeError('tls failed')):
        result = usage.read_opencode_go_usage(FakeRepository(),
                                              boundary='owner')
    assert result['reason'] == 'network_failed'


def test_unreadable_credential_is_unavailable_not_a_zero_reading():
    repository = FakeRepository(secret=RuntimeError('vault down'))

    with mock.patch('lib.http_transport.client.http_get') as get:
        result = usage.read_opencode_go_usage(repository, boundary='owner')

    assert result == {'source': 'provider_api', 'status': 'unavailable',
                      'reason': 'credential_unavailable'}
    get.assert_not_called()


def test_malformed_provider_body_is_shape_drift():
    with mock.patch('lib.http_transport.client.http_get',
                    return_value=_response({'usage': 'nope'})):
        result = usage.read_opencode_go_usage(FakeRepository(),
                                              boundary='owner')

    assert result == {'source': 'provider_api', 'status': 'unavailable',
                      'reason': 'shape_drift'}


def test_each_plan_key_account_has_its_own_reading():
    from lib.oauth.plan_accounts import account_id_for_credential
    from lib.subscription_quota import (
        _reset_subscription_quota_cache_for_tests, account_quota_cache_key,
        latest_subscription_quota)

    document = {
        **copy.deepcopy(_DOCUMENT),
        'credentials': [
            {**_DOCUMENT['credentials'][1], 'credential_id': 'cred_a',
             'secret_reference': 'key-a', 'key_hint': '****a', 'enabled': True},
            {**_DOCUMENT['credentials'][1], 'credential_id': 'cred_b',
             'secret_reference': 'key-b', 'key_hint': '****b', 'enabled': True},
        ],
        'subscription_accounts': [
            {'provider': 'opencode_go',
             'account_id': account_id_for_credential('opencode_go', 'cred_a'),
             'subject_fingerprint': 'a' * 64, 'secret_reference': '', 'alias': '',
             'is_default': True, 'expires_at': 0, 'method': 'api_key',
             'credential_id': 'cred_a'},
        ],
    }

    def fake_get(_url, **options):
        key = options['headers']['Authorization'].split(' ', 1)[1]
        percent = 10 if key == 'key-a' else 90
        return _response({'usage': {'rolling': {'percent': percent}}})

    repository = FakeRepository(document=document)
    repository.resolve_secret = lambda _boundary, reference, **_kwargs: {
        'key-a': 'key-a', 'key-b': 'key-b'}[reference]
    _reset_subscription_quota_cache_for_tests()
    with mock.patch('lib.http_transport.client.http_get', fake_get):
        result = usage.read_opencode_go_usage(repository, boundary='owner')

    a = account_id_for_credential('opencode_go', 'cred_a')
    b = account_id_for_credential('opencode_go', 'cred_b')
    assert result['default_account_id'] == a
    assert result['accounts'][a]['windows'][0]['used_percent'] == 10.0
    assert result['accounts'][b]['windows'][0]['used_percent'] == 90.0
    cached = latest_subscription_quota(
        cache_key=account_quota_cache_key('opencode_go', b))
    assert cached['windows'][0]['used_percent'] == 90.0


def test_only_plans_with_a_published_api_are_read():
    repository = FakeRepository()
    with mock.patch.object(usage, 'PLAN_READERS',
                           {'opencode_go': mock.Mock(
                               return_value={'status': 'unavailable',
                                             'source': 'provider_api'})}) as readers:
        quotas = usage.load_plan_quotas(
            repository, 'owner', ['other_plan', 'opencode_go'])

    assert set(quotas) == {'opencode_go'}
    readers['opencode_go'].assert_called_once_with(repository, 'owner')
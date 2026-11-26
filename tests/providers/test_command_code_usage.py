"""Command Code provider usage: documented window meters, auth and absence.

The Settings card shows the plan's own rolling 5-hour and weekly meters only
when the provider answered; a rejected key, an uncovered account, an
unreachable endpoint or a drifted body stays an explicit ``unavailable`` and is
never replaced by a zero or a local estimate.
"""

from __future__ import annotations

import copy
import types
from unittest import mock

import pytest

pytestmark = pytest.mark.unit

from lib.provider import command_code_usage as usage


DOCUMENTED_PAYLOAD = {
    'credits': {
        'credits': {
            'monthlyCredits': 42.5,
            'purchasedCredits': 5.0,
            'freeCredits': 0.0,
        },
        'windowLimits': {
            'limited': True,
            'fiveHour': {'used': 4.0, 'cap': 20.0,
                         'resetAt': 1795273200000},
            'weekly': {'used': 50.0, 'cap': 50.0,
                       'resetAt': 1795878000000},
        },
    },
}

_DOCUMENT = {
    'providers': [{'provider_id': 'command_code', 'brand': 'commandcode'}],
    'provider_accesses': [
        {'provider_access_id': 'pa_cc', 'provider_id': 'command_code'},
        {'provider_access_id': 'pa_other', 'provider_id': 'other_plan'},
    ],
    'credentials': [
        {'credential_id': 'cred_other', 'provider_access_id': 'pa_other',
         'enabled': True, 'kind': 'api_key', 'secret_reference': 'other'},
        {'credential_id': 'cred_cc', 'provider_access_id': 'pa_cc',
         'enabled': True, 'kind': 'api_key', 'secret_reference': 'cc-key'},
    ],
}


class FakeRepository:
    def __init__(self, document=None, secret='sk-command-code'):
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


def _router(*, whoami=None, credits=None):
    whoami = {'org': {'id': 'org_1'}} if whoami is None else whoami
    credits = DOCUMENTED_PAYLOAD if credits is None else credits

    def fake_get(url, **_options):
        if '/alpha/whoami' in url:
            return whoami if isinstance(whoami, types.SimpleNamespace) else _response(whoami)
        return credits if isinstance(credits, types.SimpleNamespace) else _response(credits)
    return fake_get


def test_documented_payload_projects_the_two_window_meters():
    snapshot = usage.parse_command_code_usage(DOCUMENTED_PAYLOAD, now=1000)

    assert snapshot['source'] == 'provider_api'
    assert snapshot['captured_at'] == 1000
    assert [window['name'] for window in snapshot['windows']] == [
        'rolling', 'weekly']
    rolling, weekly = snapshot['windows']
    assert rolling['used_percent'] == 20.0
    assert rolling['remaining_percent'] == 80.0
    assert rolling['resets_at'] == 1795273200
    assert weekly['used_percent'] == 100.0
    assert weekly['remaining_percent'] == 0.0
    assert weekly['resets_at'] == 1795878000


def test_shape_drift_never_manufactures_a_meter():
    assert usage.parse_command_code_usage(None) is None
    assert usage.parse_command_code_usage({}) is None
    assert usage.parse_command_code_usage({'credits': []}) is None
    assert usage.parse_command_code_usage(
        {'credits': {'windowLimits': {}}}) is None
    assert usage.parse_command_code_usage(
        {'credits': {'windowLimits': {'fiveHour': {}}}}) is None
    assert usage.parse_command_code_usage(
        {'credits': {'windowLimits': {'fiveHour': {'used': True, 'cap': 1}}}}) is None
    assert usage.parse_command_code_usage(
        {'credits': {'windowLimits': {'fiveHour': {'used': 1, 'cap': 0}}}}) is None


def test_percent_is_clamped_and_unknown_reset_is_omitted():
    snapshot = usage.parse_command_code_usage(
        {'credits': {'windowLimits': {
            'fiveHour': {'used': 250, 'cap': 100},
            'weekly': {'used': 12, 'cap': 100, 'resetAt': 'not-a-time'},
        }}}, now=5)

    assert snapshot['windows'] == [
        {'name': 'rolling', 'used_percent': 100.0,
         'remaining_percent': 0.0},
        {'name': 'weekly', 'used_percent': 12.0,
         'remaining_percent': 88.0},
    ]


def test_reader_uses_the_connected_key_and_reports_live_meters():
    repository = FakeRepository()
    seen = []

    def fake_get(url, **options):
        seen.append((url, dict(options.get('headers') or {})))
        if '/alpha/whoami' in url:
            return _response({'org': {'id': 'org_1'}})
        return _response(DOCUMENTED_PAYLOAD)

    with mock.patch('lib.http_transport.client.http_get', fake_get):
        result = usage.read_command_code_usage(repository, boundary='owner')

    assert [url for url, _headers in seen] == [
        usage.WHOAMI_URL + '?limits=1',
        usage.CREDITS_URL + '?orgId=org_1',
    ]
    assert all(headers['Authorization'] == 'Bearer sk-command-code'
               for _url, headers in seen)
    assert repository.resolved == ['cc-key']
    assert result['status'] == 'ok'
    assert result['source'] == 'provider_api'
    assert len(result['windows']) == 2


def test_reader_without_a_connected_plan_reports_not_connected():
    repository = FakeRepository(document={'providers': []})

    with mock.patch('lib.http_transport.client.http_get') as get:
        result = usage.read_command_code_usage(repository, boundary='owner')

    assert result == {'source': 'provider_api', 'status': 'unavailable',
                      'reason': 'not_connected'}
    get.assert_not_called()


def test_provider_auth_and_transport_failures_stay_explicit():
    cases = [(401, 'unauthorized'), (403, 'entitlement'),
             (500, 'http_500')]
    for status, reason in cases:
        with mock.patch(
                'lib.http_transport.client.http_get',
                return_value=_response({}, status=status)):
            result = usage.read_command_code_usage(FakeRepository(),
                                                   boundary='owner')
        assert result['status'] == 'unavailable'
        assert result['reason'] == reason

    with mock.patch('lib.http_transport.client.http_get',
                    side_effect=RuntimeError('tls failed')):
        result = usage.read_command_code_usage(FakeRepository(),
                                              boundary='owner')
    assert result['reason'] == 'network_failed'


def test_unreadable_credential_is_unavailable_not_a_zero_reading():
    repository = FakeRepository(secret=RuntimeError('vault down'))

    with mock.patch('lib.http_transport.client.http_get') as get:
        result = usage.read_command_code_usage(repository, boundary='owner')

    assert result == {'source': 'provider_api', 'status': 'unavailable',
                      'reason': 'credential_unavailable'}
    get.assert_not_called()


def test_malformed_provider_body_is_shape_drift():
    with mock.patch('lib.http_transport.client.http_get',
                    side_effect=_router(credits={'credits': 'nope'})):
        result = usage.read_command_code_usage(FakeRepository(),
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
            {'provider': 'command_code',
             'account_id': account_id_for_credential('command_code', 'cred_a'),
             'subject_fingerprint': 'a' * 64, 'secret_reference': '', 'alias': '',
             'is_default': True, 'expires_at': 0, 'method': 'api_key',
             'credential_id': 'cred_a'},
        ],
    }

    def fake_get(url, **options):
        key = options['headers']['Authorization'].split(' ', 1)[1]
        used = 10 if key == 'key-a' else 90
        if '/alpha/whoami' in url:
            return _response({'org': {'id': 'org_1'}})
        return _response({'credits': {'windowLimits': {
            'fiveHour': {'used': used, 'cap': 100}}}})

    repository = FakeRepository(document=document)
    repository.resolve_secret = lambda _boundary, reference, **_kwargs: {
        'key-a': 'key-a', 'key-b': 'key-b'}[reference]
    _reset_subscription_quota_cache_for_tests()
    with mock.patch('lib.http_transport.client.http_get', fake_get):
        result = usage.read_command_code_usage(repository, boundary='owner')

    a = account_id_for_credential('command_code', 'cred_a')
    b = account_id_for_credential('command_code', 'cred_b')
    assert result['default_account_id'] == a
    assert result['accounts'][a]['windows'][0]['used_percent'] == 10.0
    assert result['accounts'][b]['windows'][0]['used_percent'] == 90.0
    cached = latest_subscription_quota(
        cache_key=account_quota_cache_key('command_code', b))
    assert cached['windows'][0]['used_percent'] == 90.0


def test_probe_refuses_to_trust_a_public_listing_without_key_proof(monkeypatch):
    from lib.model_routing.domain import ModelRoutingError
    from lib.oauth import plan_accounts
    from lib.provider import plan_key_verification

    def reject(_key):
        raise ModelRoutingError('rejected',
                                kind='subscription_account_key_rejected')

    monkeypatch.setattr(plan_key_verification, 'PLAN_KEY_VERIFIERS',
                        {'command_code': reject})
    with mock.patch('lib.llm_dispatch.discovery.discover_models') as discover:
        with pytest.raises(ModelRoutingError) as caught:
            plan_accounts.probe_plan_catalog('command_code', 'sk-bad')
    assert caught.value.kind == 'subscription_account_key_rejected'
    discover.assert_not_called()


def test_key_verification_proves_possession_not_just_a_listing():
    from lib.model_routing.domain import ModelRoutingError

    with mock.patch('lib.http_transport.client.http_get',
                    return_value=_response({'org': {'id': 'org_1'}})):
        usage.verify_command_code_plan_key('sk-valid')

    for status in (401, 403):
        with mock.patch('lib.http_transport.client.http_get',
                        return_value=_response({}, status=status)):
            with pytest.raises(ModelRoutingError) as caught:
                usage.verify_command_code_plan_key('sk-bad')
        assert caught.value.kind == 'subscription_account_key_rejected'

    with mock.patch('lib.http_transport.client.http_get',
                    return_value=_response({}, status=503)):
        with pytest.raises(ModelRoutingError) as caught:
            usage.verify_command_code_plan_key('sk-unknown')
    assert caught.value.kind == 'subscription_account_unavailable'

    with mock.patch('lib.http_transport.client.http_get',
                    side_effect=RuntimeError('offline')):
        with pytest.raises(ModelRoutingError) as caught:
            usage.verify_command_code_plan_key('sk-unknown')
    assert caught.value.kind == 'subscription_account_unavailable'

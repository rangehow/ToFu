"""Plan quota registry: connected plans answer, readable or explicitly not.

A plan key can only read what its vendor publishes to that key. These tests pin
the two answers that must never collapse into an empty card: the provider's own
meters when a reader exists, and a named reason (never ``0``, never a local
estimate) when it does not.
"""

from __future__ import annotations

import types
from unittest import mock

import pytest

pytestmark = pytest.mark.unit

from lib.oauth.plan_accounts import account_id_for_credential
from lib.provider import plan_quota


def _document(provider='bailian_token_plan', *, enabled=True, is_default=True,
              credential_id='cred_bailian'):
    return {
        'provider_accesses': [
            {'provider_access_id': 'pa_plan', 'provider_id': provider}],
        'credentials': [
            {'credential_id': credential_id, 'provider_access_id': 'pa_plan',
             'enabled': enabled, 'kind': 'api_key',
             'secret_reference': 'plan-key'},
        ],
        'subscription_accounts': [
            {'provider': provider,
             'account_id': account_id_for_credential(provider, credential_id),
             'credential_id': credential_id, 'is_default': is_default,
             'method': 'api_key', 'secret_reference': '', 'expires_at': 0},
        ],
    }


class FakeRepository:
    def __init__(self, document=None, error=None):
        self._document = document
        self._error = error

    def get(self, boundary):
        if self._error is not None:
            raise self._error
        return types.SimpleNamespace(document=self._document)


def test_a_registered_reader_answers_for_its_plan():
    reader = mock.Mock(return_value={'source': 'provider_api', 'status': 'ok'})
    repository = FakeRepository(_document('opencode_go'))
    with mock.patch.object(plan_quota, 'PLAN_READERS', {'opencode_go': reader}):
        quotas = plan_quota.load_plan_quotas(repository, 'owner', ['opencode_go'])

    assert quotas == {'opencode_go': reader.return_value}
    reader.assert_called_once_with(repository, 'owner')


def test_a_connected_plan_without_a_reader_states_the_missing_credential():
    """The Bailian console percentage needs an Aliyun AccessKey, not this key."""
    account_id = account_id_for_credential('bailian_token_plan', 'cred_bailian')
    repository = FakeRepository(_document())

    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['bailian_token_plan'])

    entry = quotas['bailian_token_plan']
    assert entry['source'] == 'provider_api'
    assert entry['status'] == 'unavailable'
    assert entry['reason'] == 'account_credential_required'
    assert entry['default_account_id'] == account_id
    assert entry['accounts'] == {
        account_id: {'source': 'provider_api', 'status': 'unavailable',
                     'reason': 'account_credential_required'}}


def test_opendesign_states_the_console_credential_it_needs():
    """The link plan key authenticates inference; the wallet is control-plane."""
    account_id = account_id_for_credential('opendesign', 'cred_opendesign')
    repository = FakeRepository(_document('opendesign', credential_id='cred_opendesign'))

    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['opendesign'])

    entry = quotas['opendesign']
    assert entry['status'] == 'unavailable'
    assert entry['reason'] == 'account_credential_required'
    assert entry['accounts'][account_id]['reason'] == 'account_credential_required'


def test_command_code_registers_its_provider_meter_reader():
    assert (plan_quota.PLAN_READERS['command_code']
            is plan_quota.read_command_code_usage)
    reader = mock.Mock(return_value={'source': 'provider_api', 'status': 'ok'})
    repository = FakeRepository(_document('command_code', credential_id='cred_cc'))

    with mock.patch.object(plan_quota, 'PLAN_READERS', {'command_code': reader}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['command_code'])

    assert quotas == {'command_code': reader.return_value}
    reader.assert_called_once_with(repository, 'owner')


def test_an_unintegrated_plan_says_so_instead_of_zero():
    repository = FakeRepository(_document('tencent_coding_plan'))
    account_id = account_id_for_credential('tencent_coding_plan', 'cred_bailian')

    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['tencent_coding_plan'])

    entry = quotas['tencent_coding_plan']
    assert entry['reason'] == 'usage_not_integrated'
    assert set(entry['accounts']) == {account_id}


def test_a_plan_without_an_account_is_not_connected():
    repository = FakeRepository(_document(enabled=False))

    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['bailian_token_plan'])

    assert quotas['bailian_token_plan'] == {
        'source': 'provider_api', 'status': 'unavailable',
        'reason': 'not_connected'}


def test_an_unreadable_authority_is_not_reported_as_not_connected():
    repository = FakeRepository(error=RuntimeError('storage down'))

    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['bailian_token_plan'])

    assert quotas['bailian_token_plan']['reason'] == 'credential_unavailable'


def test_every_requested_plan_gets_an_entry():
    repository = FakeRepository(_document('opencode_go'))
    with mock.patch.object(plan_quota, 'PLAN_READERS', {}):
        quotas = plan_quota.load_plan_quotas(
            repository, 'owner', ['bailian_token_plan', 'opencode_go'])

    assert set(quotas) == {'bailian_token_plan', 'opencode_go'}
    assert all(entry['status'] in {'ok', 'unavailable'} for entry in quotas.values())

"""Selected SQL transaction fences for private account secret generations."""
import pytest

from lib.storage.errors import StorageError
from tests.storage_authority_sql.test_model_routing_secret_fences import (
    OWNER, command, secret_payload, sql_backend,
)
__all__ = ['sql_backend']

pytestmark = pytest.mark.unit


def test_plan_key_account_links_the_credential_without_a_token_generation(sql_backend):
    account = {'provider': 'opencode_go', 'account_id': 'oa_' + 'b' * 32,
               'subject_fingerprint': 'c' * 64, 'secret_reference': '',
               'alias': '', 'is_default': True, 'expires_at': 0,
               'method': 'api_key', 'credential_id': 'cred-a'}
    document = {'contract_version': 'tofu.model-routing/v2', 'revision': 1,
                'credentials': [{'credential_id': 'cred-a'}],
                'subscription_accounts': [account]}
    payload = {**OWNER, 'expected_revision': 0, 'document': document, 'updated_at': 2.0}
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 1

    missing = {**document, 'revision': 2, 'credentials': []}
    payload.update(expected_revision=1, document=missing)
    with pytest.raises(StorageError, match='Plan-key subscription credential unavailable'):
        command(sql_backend, 'model_routing.commit', payload)

    leaked = {**document, 'revision': 2,
              'subscription_accounts': [{**account, 'secret_reference': 'oauth_' + 'd' * 32}]}
    payload.update(document=leaked)
    with pytest.raises(StorageError, match='must not carry a secret reference'):
        command(sql_backend, 'model_routing.commit', payload)


def test_local_cli_account_commits_without_secret_or_credential(sql_backend):
    account = {'provider': 'antigravity', 'account_id': 'oa_' + 'e' * 32,
               'subject_fingerprint': 'f' * 64, 'secret_reference': '',
               'alias': '', 'is_default': True, 'expires_at': 1_800_000_000,
               'method': 'local_cli', 'credential_id': ''}
    document = {'contract_version': 'tofu.model-routing/v2', 'revision': 1,
                'credentials': [], 'subscription_accounts': [account]}
    payload = {**OWNER, 'expected_revision': 0, 'document': document, 'updated_at': 2.0}
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 1

    leaked_secret = {
        **document, 'revision': 2,
        'subscription_accounts': [{**account, 'secret_reference': 'oauth_' + 'd' * 32}],
    }
    payload.update(expected_revision=1, document=leaked_secret)
    with pytest.raises(StorageError, match='must not carry a secret reference'):
        command(sql_backend, 'model_routing.commit', payload)

    leaked_credential = {
        **document, 'revision': 2, 'credentials': [{'credential_id': 'cred-a'}],
        'subscription_accounts': [{**account, 'credential_id': 'cred-a'}],
    }
    payload.update(document=leaked_credential)
    with pytest.raises(StorageError, match='must not carry a credential id'):
        command(sql_backend, 'model_routing.commit', payload)

    cleared = {**document, 'revision': 2, 'subscription_accounts': []}
    payload.update(document=cleared)
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 2


def test_api_credit_account_and_unknown_method_fence(sql_backend):
    account = {'provider': 'antigravity', 'account_id': 'oa_' + '1' * 32,
               'subject_fingerprint': '2' * 64, 'secret_reference': '',
               'alias': 'Gemini API', 'is_default': True, 'expires_at': 0,
               'method': 'api_credit', 'credential_id': 'cred-credit-1'}
    document = {'contract_version': 'tofu.model-routing/v2', 'revision': 1,
                'credentials': [{'credential_id': 'cred-credit-1'}],
                'subscription_accounts': [account]}
    payload = {**OWNER, 'expected_revision': 0, 'document': document, 'updated_at': 2.0}
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 1

    missing = {**document, 'revision': 2, 'credentials': []}
    payload.update(expected_revision=1, document=missing)
    with pytest.raises(StorageError, match='API-credit subscription credential unavailable'):
        command(sql_backend, 'model_routing.commit', payload)

    leaked = {**document, 'revision': 2,
              'subscription_accounts': [{**account, 'secret_reference': 'oauth_' + 'd' * 32}]}
    payload.update(document=leaked)
    with pytest.raises(StorageError, match='must not carry a secret reference'):
        command(sql_backend, 'model_routing.commit', payload)

    unknown = {**document, 'revision': 2,
               'subscription_accounts': [{**account, 'method': 'bogus'}]}
    payload.update(document=unknown)
    with pytest.raises(StorageError, match='Invalid subscription account method'):
        command(sql_backend, 'model_routing.commit', payload)


def test_private_account_reference_is_required_and_retained(sql_backend):
    ref = 'oauth_' + 'a' * 32
    document = {'contract_version': 'tofu.model-routing/v2', 'revision': 1,
                'subscription_accounts': [{'secret_reference': ref}]}
    payload = {**OWNER, 'expected_revision': 0, 'document': document, 'updated_at': 2.0}
    with pytest.raises(StorageError, match='Subscription account secret unavailable'):
        command(sql_backend, 'model_routing.commit', payload)
    command(sql_backend, 'model_routing.secret.put', {**secret_payload(reference=ref), 'owner_user_id': 8})
    with pytest.raises(StorageError, match='Subscription account secret unavailable'):
        command(sql_backend, 'model_routing.commit', payload)
    command(sql_backend, 'model_routing.secret.put', secret_payload(reference=ref))
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 1
    assert not command(sql_backend, 'model_routing.secret.delete', {**OWNER, 'secret_reference': ref})['deleted']
    assert command(sql_backend, 'model_routing.secret.prune', {
        **OWNER, 'active_secret_references': [], 'updated_before': 100.0})['count'] == 0
    document.update(revision=2, subscription_accounts=[])
    payload['expected_revision'] = 1
    assert command(sql_backend, 'model_routing.commit', payload)['revision'] == 2
    assert command(sql_backend, 'model_routing.secret.delete', {**OWNER, 'secret_reference': ref})['deleted']

"""Native credential authorization matches the candidate-compiler oracle."""
from __future__ import annotations

import pytest

from lib.model_routing import candidate_compiler as compiler
from lib.model_routing.domain import ModelRef

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(compiler._native is None,
                       reason='native model-routing extension absent'),
]

REF = ModelRef('creator', 'model')


def _credential(**overrides):
    authorization = {
        'connection_ids': ['conn'],
        'models': [{'creator_id': 'creator', 'model_id': 'model'}],
    }
    authorization.update(overrides.pop('authorization', {}))
    credential = {
        'credential_id': 'cred',
        'kind': 'api_key',
        'authorization': authorization,
    }
    credential.update(overrides)
    return credential


def _compare(credential, *, connection_id='conn', model_ref=REF,
             wire='wire-1', revoked=None):
    native = compiler._credential_authorization(
        credential, connection_id=connection_id, model_ref=model_ref,
        wire_model_id=wire, revoked_grants=revoked or {})
    oracle = compiler._python_credential_authorization(
        credential, connection_id=connection_id, model_ref=model_ref,
        wire_model_id=wire, revoked_grants=revoked or {})
    assert native == oracle
    assert type(native[1]) is type(oracle[1])
    return native


def test_connection_scope_is_checked_first():
    assert _compare(_credential(), connection_id='other') == (
        'credential_connection_denied', ())


def test_legacy_pending_selection_depends_on_automatic_grants():
    assert _compare(_credential(), model_ref=None) == (None, ())
    credential = _credential(authorization={'codex_account_grants': {
        'acct': [{'creator_id': 'creator', 'model_id': 'model',
                  'wire_model_id': 'wire-1'}],
    }})
    assert _compare(credential, model_ref=None) == ('credential_model_denied', ())


def test_direct_model_grant_allows_or_excludes_one_wire():
    assert _compare(_credential()) == (None, ())
    excluded = _credential(authorization={'models': [{
        'creator_id': 'creator', 'model_id': 'model',
        'excluded_wire_model_ids': ['wire-1', 'wire-2'],
    }]})
    assert _compare(excluded) == ('credential_wire_denied', ())
    assert _compare(excluded, wire='wire-3') == (None, ())


def test_missing_direct_grant_requires_an_oauth_account_grant():
    credential = _credential(authorization={'models': [
        {'creator_id': 'creator', 'model_id': 'other'}]})
    assert _compare(credential) == ('credential_model_denied', ())
    credential['kind'] = 'oauth'
    credential['authorization']['codex_account_grants'] = {
        'acct-b': [{'creator_id': 'creator', 'model_id': 'model',
                    'wire_model_id': 'wire-1'}],
        'acct-a': [{'creator_id': 'creator', 'model_id': 'model',
                    'wire_model_id': 'wire-1'}],
        'other': [{'creator_id': 'creator', 'model_id': 'model',
                   'wire_model_id': 'different'}],
    }
    assert _compare(credential) == (None, ('acct-a', 'acct-b'))


def test_non_oauth_or_wire_mismatch_is_denied():
    credential = _credential(authorization={
        'models': [],
        'codex_account_grants': {
            'acct': [{'creator_id': 'creator', 'model_id': 'model',
                      'wire_model_id': 'other-wire'}],
        },
    })
    assert _compare(credential) == ('credential_model_denied', ())
    credential['kind'] = 'oauth'
    assert _compare(credential) == ('credential_model_denied', ())
    assert _compare(credential, wire='other-wire') == (None, ('acct',))


def test_revoked_grants_deny_model_or_wire_before_account_rotation():
    credential = _credential(
        kind='oauth',
        authorization={'models': [], 'codex_account_grants': {
            'acct': [{'creator_id': 'creator', 'model_id': 'model',
                      'wire_model_id': 'wire-1'}],
        }})
    key = ('cred', 'creator', 'model')
    assert _compare(credential, revoked={key: {
        'model_revoked': True, 'excluded_wire_model_ids': []}}) == (
            'credential_model_denied', ())
    assert _compare(credential, revoked={key: {
        'model_revoked': False, 'excluded_wire_model_ids': ['wire-1']}}) == (
            'credential_wire_denied', ())
    assert _compare(credential, revoked={key: {
        'model_revoked': False, 'excluded_wire_model_ids': ['wire-2']}}) == (
            None, ('acct',))
    assert _compare(credential, revoked={('other', 'creator', 'model'): {
        'model_revoked': True, 'excluded_wire_model_ids': []}}) == (
            None, ('acct',))


def test_randomized_grants_match_python():
    import random
    rng = random.Random(31)
    wires = ['wire-1', 'wire-2', '']
    for _ in range(500):
        matching = rng.choice([True, False])
        direct = []
        for _ in range(rng.randrange(0, 3)):
            grant = {
                'creator_id': 'creator' if matching else 'other',
                'model_id': 'model' if matching else 'other',
            }
            if rng.randrange(0, 2):
                grant['excluded_wire_model_ids'] = [
                    rng.choice(wires) for _ in range(rng.randrange(0, 3))]
            direct.append(grant)
        accounts = {}
        for index in range(rng.randrange(0, 4)):
            grants = []
            for _ in range(rng.randrange(0, 3)):
                grants.append({
                    'creator_id': 'creator' if matching else 'other',
                    'model_id': 'model' if matching else 'other',
                    'wire_model_id': rng.choice(wires),
                })
            accounts[f'acct-{index}'] = grants
        authorization = {
            'connection_ids': ['conn'] if rng.randrange(0, 5) else [],
            'models': direct,
        }
        if rng.randrange(0, 3) == 0:
            authorization['codex_account_grants'] = accounts
        credential = {
            'credential_id': 'cred',
            'kind': rng.choice(['api_key', 'oauth']),
            'authorization': authorization,
        }
        revoked = {}
        if rng.randrange(0, 2):
            revoked[('cred', 'creator', 'model')] = {
                'model_revoked': rng.choice([True, False]),
                'excluded_wire_model_ids': [
                    rng.choice(wires) for _ in range(rng.randrange(0, 3))],
            }
        _compare(credential, model_ref=rng.choice([REF, None]),
                 wire=rng.choice(wires), revoked=revoked)


def test_direct_grant_wins_over_account_rotation():
    credential = _credential(
        kind='oauth',
        authorization={
            'models': [{'creator_id': 'creator', 'model_id': 'model',
                        'excluded_wire_model_ids': ['wire-1']}],
            'codex_account_grants': {
                'acct': [{'creator_id': 'creator', 'model_id': 'model',
                          'wire_model_id': 'wire-1'}],
            },
        })
    assert _compare(credential) == ('credential_wire_denied', ())

"""Native authorization-diff cells match their Python oracles exactly."""
from __future__ import annotations

import pytest

from lib.model_routing import authorization_diff as diff

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(diff._native is None,
                       reason='native model-routing extension absent'),
]

MODEL_REF = {'creator_id': 'creator', 'model_id': 'alpha'}


def _credential(excluded=()):
    return {
        'credential_id': 'cred',
        'authorization': {'models': [
            {'creator_id': 'creator', 'model_id': 'alpha',
             'excluded_wire_model_ids': list(excluded)},
            {'creator_id': 'other', 'model_id': 'alpha'},
        ]},
    }


@pytest.mark.parametrize('wire', ['alpha-1', 'alpha-2', ''])
@pytest.mark.parametrize('evidence', [
    None,
    {},
    {'state': 'ok'},
    {'state': 'stale-ok'},
    {'state': 'recommend-disable'},
    {'state': 'confirmed-disabled'},
    {'state': 'unknown'},
    {'state': None},
])
@pytest.mark.parametrize('excluded', [(), ('alpha-1',)])
def test_derive_cell_state_matches_python(wire, evidence, excluded):
    credential = _credential(excluded)
    native = diff.derive_cell_state(
        credential=credential, wire_model_id=wire,
        model_ref=MODEL_REF, evidence=evidence)
    oracle = diff._python_derive_cell_state(
        credential=credential, wire_model_id=wire,
        model_ref=MODEL_REF, evidence=evidence)
    assert native == oracle
    assert list(native) == list(oracle)
    assert native['model_ref'] is not MODEL_REF


def test_derive_without_a_grant_or_credential_id_matches_python():
    credential = {'authorization': None}
    for evidence in (None, {'state': 'ok'}):
        assert (diff.derive_cell_state(
                    credential=credential, wire_model_id='alpha-1',
                    model_ref=MODEL_REF, evidence=evidence)
                == diff._python_derive_cell_state(
                    credential=credential, wire_model_id='alpha-1',
                    model_ref=MODEL_REF, evidence=evidence))


def test_build_cell_states_matches_python_and_skips_empty_wires():
    credentials = [
        _credential(),
        {'credential_id': 'cred-2', 'authorization': {'models': []}},
        {'credential_id': 'cred-3'},
    ]
    deployments = {
        ('creator', 'alpha'): [
            {'wire_model_id': 'alpha-1'},
            {'wire_model_id': ''},
            {'wire_model_id': 'alpha-2'},
        ],
        ('other', 'beta'): [{'wire_model_id': 'beta-1'}],
    }
    evidence = {'alpha-1': {'state': 'ok'},
                'alpha-2': {'state': 'recommend-disable'},
                'beta-1': {'state': 'stale-ok'}}
    native = diff.build_cell_states(
        credentials=credentials, deployments_by_model=deployments,
        evidence_by_wire=evidence)
    oracle = diff._python_build_cell_states(
        credentials=credentials, deployments_by_model=deployments,
        evidence_by_wire=evidence)
    assert native == oracle
    assert [cell['wire_model_id'] for cell in native] == (
        ['alpha-1', 'alpha-2', 'beta-1'] * 3)


def test_proposed_authorization_fold_accepts_native_cells():
    credentials = [_credential(('alpha-2',))]
    deployments = {('creator', 'alpha'): [
        {'wire_model_id': 'alpha-1'}, {'wire_model_id': 'alpha-2'}]}
    cells = diff.build_cell_states(
        credentials=credentials, deployments_by_model=deployments,
        evidence_by_wire={'alpha-2': {'state': 'ok'}})
    proposals = diff.derive_proposed_authorizations(
        cells=cells,
        current_grants_by_credential={'cred': credentials[0]['authorization']['models']})
    assert proposals['cred'].changed is True
    assert proposals['cred'].models == [
        {'creator_id': 'creator', 'model_id': 'alpha'},
        {'creator_id': 'other', 'model_id': 'alpha'},
    ]
    assert diff.project_count(proposals) == 1
    updated = diff.apply_proposed_authorizations(
        credentials=credentials, proposals=proposals)
    assert updated[0]['authorization']['models'] == proposals['cred'].models

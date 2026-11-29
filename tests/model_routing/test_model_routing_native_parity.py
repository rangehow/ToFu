"""Native model-routing leaves match their Python oracles exactly."""
from __future__ import annotations

import copy

import pytest

from lib.model_routing import offering_metadata, wire_grants

pytestmark = pytest.mark.unit


def _native_or_skip(module):
    if module._native is None:
        pytest.skip('native model-routing extension absent')


GRANTS = [
    {'creator_id': 'creator', 'model_id': 'alpha'},
    {'creator_id': 'creator', 'model_id': 'alpha',
     'excluded_wire_model_ids': ['alpha-1', 'alpha-2']},
    {'creator_id': 'creator', 'model_id': 'beta',
     'excluded_wire_model_ids': []},
    {'creator_id': 'other', 'model_id': 'alpha'},
    {'creator_id': '', 'model_id': 'gamma'},
]


def test_grant_for_matches_python_and_returns_the_same_row():
    _native_or_skip(wire_grants)
    for ref in ({'creator_id': 'creator', 'model_id': 'alpha'},
                {'creator_id': 'creator', 'model_id': 'beta'},
                {'creator_id': 'creator', 'model_id': 'missing'},
                {'creator_id': '', 'model_id': 'gamma'},
                {'model_id': 'alpha'}):
        native = wire_grants.grant_for(GRANTS, ref)
        oracle = wire_grants._python_grant_for(GRANTS, ref)
        assert native == oracle
        if oracle is not None:
            assert native is oracle


def test_grant_allows_wire_matches_python():
    _native_or_skip(wire_grants)
    grants = [None, {}, {'excluded_wire_model_ids': None},
              {'excluded_wire_model_ids': ['alpha-1']},
              {'excluded_wire_model_ids': ['1', 1, True]}]
    for grant in grants:
        for wire in ('alpha-1', 'alpha-2', '1', 'True', ''):
            assert (wire_grants.grant_allows_wire(grant, wire)
                    == wire_grants._python_grant_allows_wire(grant, wire))


def test_grant_exclusions_by_model_matches_python():
    _native_or_skip(wire_grants)
    credentials = [
        {'credential_id': 'c1', 'authorization': {'models': GRANTS}},
        {'credential_id': 'c2'},
        {'credential_id': 'c3', 'authorization': None},
        {'credential_id': 'c4', 'authorization': {'models': [
            {'creator_id': 'creator', 'model_id': 'alpha',
             'excluded_wire_model_ids': ['alpha-3', 'alpha-1']},
            {'creator_id': 'creator', 'model_id': 'beta'},
        ]}},
    ]
    assert (wire_grants.grant_exclusions_by_model(credentials)
            == wire_grants._python_grant_exclusions_by_model(credentials))


@pytest.mark.parametrize('row', [
    {},
    {'context_window': 32768},
    {'context_window': 0, 'context_length': 16384},
    {'context_window': True, 'context_length': 16384},
    {'context_window': '32000', 'context_length': None},
    {'context_window': -1, 'context_length': 2},
    {'context_window': 2**80},
    {'context_length': 1},
])
def test_declared_context_window_matches_python(row):
    _native_or_skip(offering_metadata)
    assert (offering_metadata.declared_context_window(row)
            == offering_metadata._python_declared_context_window(row))


@pytest.mark.parametrize('offering', [
    {},
    {'inherited_model_fields': []},
    {'inherited_model_fields': ['context_window', 'capabilities']},
    {'inherited_model_fields': ['capabilities']},
    {'inherited_model_fields': None},
    {'inherited_model_fields': 'capabilities'},
    {'inherited_model_fields': ['capabilities', 'capabilities']},
    {'inherited_model_fields': ['pricing']},
    {'inherited_model_fields': ['capabilities', 'context_window', 'pricing']},
    {'inherited_model_fields': [1]},
])
def test_inherited_model_fields_matches_python(offering):
    _native_or_skip(offering_metadata)
    try:
        expected = offering_metadata._python_inherited_model_fields(offering)
    except Exception as error:  # noqa: BLE001 - oracle exception class is the assertion
        with pytest.raises(type(error)):
            offering_metadata.inherited_model_fields(offering)
    else:
        assert offering_metadata.inherited_model_fields(offering) == expected


def test_apply_inherited_fields_deep_copies_and_keeps_overrides():
    _native_or_skip(offering_metadata)
    model = {'capabilities': ['text'], 'context_window': 500000}
    offering = {'inherited_model_fields': ['context_window', 'capabilities'],
                'context_window': 32768}
    before = copy.deepcopy(offering)
    offering_metadata.apply_inherited_model_fields(offering, model)
    assert offering['context_window'] == 500000
    assert offering['capabilities'] == ['text']
    assert offering['inherited_model_fields'] == ['capabilities', 'context_window']
    offering['capabilities'].append('vision')
    assert model['capabilities'] == ['text']
    assert before['context_window'] == 32768

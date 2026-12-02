"""Rust scheduler authority row/grant helpers (single-path via tofu-scheduler-cli)."""
from __future__ import annotations

import json

import pytest

from lib.scheduler import _rust_bridge, authority

pytestmark = [pytest.mark.unit]

PROJECT = '/work/project'
OTHER_PROJECT = '/work/other'
COORDINATOR = 'coordinator-project'


def _creator(role='worker', **overrides):
    creator = {'role': role, 'conversationId': f'{role}-conversation',
               'taskId': f'task-{role}', 'turnId': f'turn-{role}',
               'attemptId': f'attempt-{role}', 'requestAttemptId': None,
               'assignmentId': f'assignment-{role}' if role == 'worker' else None}
    creator.update(overrides)
    return creator


def _grant(role='worker', **overrides):
    grant = {'version': 1, 'scope': 'project', 'projectPath': PROJECT,
             'coordinatorId': COORDINATOR, 'bindingRevision': 1,
             'creator': _creator(role),
             'reason': 'Job 42 should have finished; read its log.'}
    grant.update(overrides)
    return grant


def _canonical(grant):
    return json.dumps(grant, sort_keys=True, separators=(',', ':'), ensure_ascii=False)


def _wake_row(grant, **overrides):
    row = {'id': 'wake-1', 'task_type': 'project_wake', 'command': _canonical(grant)}
    row.update(overrides)
    return row


def _prompt_row(grant, *, text=False, task_type='prompt'):
    config = {'creatorGrant': grant}
    return {'id': 'agent-1', 'task_type': task_type,
            'tools_config': json.dumps(config) if text else config}


def _malformed_grants():
    cases = []
    for overrides in (
        {'version': 2}, {'version': '1'}, {'version': None}, {'version': False},
        {'scope': 'owner'}, {'scope': None}, {'scope': 'system'},
        {'creator': 'worker'}, {'creator': None}, {'creator': ['worker']},
        {'projectPath': ''}, {'projectPath': None}, {'projectPath': 5},
        {'coordinatorId': ''}, {'coordinatorId': None},
        {'reason': None}, {'reason': 5},
    ):
        cases.append(_grant(**overrides))
    for creator in (
        _creator(role='owner'),
        _creator(role=''),
        _creator(role=None),
        _creator('worker', assignmentId=''),
        _creator('worker', assignmentId=None),
        _creator('worker', assignmentId=0),
    ):
        cases.append(_grant(creator=creator))
    return cases


# ── row_scope ─────────────────────────────────────────────────────────────────

@pytest.mark.parametrize('row,expected', [
    (_wake_row(_grant()), 'project'),
    (_wake_row(_grant('coordinator')), 'project'),
    ({'id': 'wake-bad', 'task_type': 'project_wake', 'command': 'not json'}, 'project'),
    ({'id': 'wake-empty', 'task_type': 'project_wake'}, 'project'),
    ({'id': 'review', 'task_type': 'router_watchdog_review'}, 'service'),
    ({'id': 'commitment', 'task_type': 'coordinator_commitment_due'}, 'service'),
    (_prompt_row(_grant()), 'project'),
    (_prompt_row(_grant(), text=True, task_type='command'), 'project'),
    (_prompt_row(_grant(), task_type='python'), 'project'),
    (_prompt_row(_grant(), task_type='agent'), 'owner'),
    ({'id': 'owner-prompt', 'task_type': 'prompt'}, 'owner'),
    ({'id': 'owner-agent', 'task_type': 'agent', 'command': 'do work'}, 'owner'),
    ({'id': 'owner-grant-invalid', 'task_type': 'prompt',
      'tools_config': {'creatorGrant': {'version': 2}}}, 'owner'),
    ({'id': 'backup', 'task_type': 'storage_backup'}, 'system'),
    ({'id': 'optimizer', 'task_type': 'optimizer'}, 'system'),
    ({'id': 'unknown', 'task_type': 'unknown_future_type'}, 'system'),
    ({'id': 'missing'}, 'system'),
    ({'id': 'none', 'task_type': None}, 'system'),
    ({'id': 'bad-config', 'task_type': 'prompt', 'tools_config': 'not json'}, 'owner'),
    ({'id': 'list-config', 'task_type': 'prompt', 'tools_config': '[]'}, 'owner'),
    ({'id': 'text-grant', 'task_type': 'prompt',
      'tools_config': {'creatorGrant': 'nope'}}, 'owner'),
])
def test_row_scope_rust_engine(row, expected):
    assert authority.row_scope(row) == expected


def test_unhashable_task_type_keeps_python_membership_error():
    row = {'task_type': ['prompt']}
    with pytest.raises(TypeError):
        authority.row_scope(row)


# ── read_grant ────────────────────────────────────────────────────────────────

@pytest.mark.parametrize('grant', [_grant('worker'), _grant('coordinator'), _grant('router'),
                                   _grant('worker', workspace=PROJECT),
                                   _grant(version=1.0), _grant(version=True)])
def test_valid_grants_read_in_every_row_shape(grant):
    for row in (_wake_row(grant), _prompt_row(grant), _prompt_row(grant, text=True),
                _prompt_row(grant, task_type='command'),
                _prompt_row(grant, task_type='python')):
        assert authority.read_grant(row) == grant


@pytest.mark.parametrize('grant', _malformed_grants())
def test_malformed_grants_are_refused_in_every_row_shape(grant):
    for row in (_wake_row(grant), _prompt_row(grant), _prompt_row(grant, text=True)):
        assert authority.read_grant(row) is None


@pytest.mark.parametrize('row', [
    {'task_type': 'project_wake', 'command': None},
    {'task_type': 'project_wake', 'command': ''},
    {'task_type': 'project_wake', 'command': 'not json'},
    {'task_type': 'project_wake', 'command': '{"version": 1,'},
    {'task_type': 'project_wake', 'command': '[1, 2]'},
    {'task_type': 'project_wake', 'command': '"text"'},
    {'task_type': 'project_wake', 'command': 'null'},
    {'task_type': 'project_wake', 'command': '42'},
    {'task_type': 'project_wake', 'command': 'true'},
    {'task_type': 'project_wake', 'command': 'NaN'},
    {'task_type': 'project_wake', 'command': 42},
    {'task_type': 'project_wake', 'command': {'scope': 'project'}},
    {'task_type': 'project_wake', 'command': ['x']},
    {'task_type': 'project_wake', 'command': 0},
    {'task_type': 'prompt', 'tools_config': None},
    {'task_type': 'prompt', 'tools_config': 'not json'},
    {'task_type': 'prompt', 'tools_config': '[]'},
    {'task_type': 'prompt', 'tools_config': '[1, 2]'},
    {'task_type': 'prompt', 'tools_config': {'creatorGrant': None}},
    {'task_type': 'prompt', 'tools_config': {'creatorGrant': 7}},
    {'task_type': 'prompt', 'tools_config': {'creatorGrant': ['x']}},
    {'task_type': 'prompt', 'tools_config': ['creatorGrant']},
    {'task_type': 'prompt', 'tools_config': 7},
    {'task_type': 'agent', 'tools_config': {'creatorGrant': _grant()}},
    {'task_type': 'router_watchdog_review', 'tools_config': {'creatorGrant': _grant()}},
    {'task_type': 'storage_backup', 'tools_config': {'creatorGrant': _grant()}},
    {'task_type': ['prompt'], 'tools_config': {'creatorGrant': _grant()}},
])
def test_read_grant_refuses_non_project_or_unreadable_rows(row):
    assert authority.read_grant(row) is None


def test_read_grant_accepts_bytes_and_rejects_nan():
    grant = _grant()
    bytes_row = {'task_type': 'project_wake', 'command': _canonical(grant).encode()}
    assert authority.read_grant(bytes_row) == grant

    nan_row = {'task_type': 'project_wake', 'command': '{"version": NaN}'}
    assert authority.read_grant(nan_row) is None


def test_unhashable_creator_role_keeps_python_membership_error():
    grant = _grant(creator=_creator(role=['worker']))
    for row in (_wake_row(grant), _prompt_row(grant)):
        with pytest.raises(TypeError):
            authority.read_grant(row)


@pytest.mark.parametrize('name', ('row_scope', 'read_grant', 'attribution', 'creator_fields',
                                  'owner_paused'))
def test_non_mapping_row_keeps_python_lookup_error(name):
    with pytest.raises(AttributeError):
        getattr(authority, name)('not-a-row')


def test_read_grant_returns_the_embedded_grant_object():
    grant = _grant()
    row = _prompt_row(grant)
    assert authority.read_grant(row) is grant


# ── attribution and creator_fields ───────────────────────────────────────────

@pytest.mark.parametrize('row', [
    None,
    {},
    {'task_type': 'prompt'},
    {'task_type': 'project_wake', 'command': 'not json'},
    {'task_type': 'router_watchdog_review'},
    {'task_type': 'prompt', 'tools_config': {'creatorGrant': _grant(scope='owner')}},
    {'task_type': 'prompt', 'tools_config': 'not json'},
])
def test_attribution_and_creator_fields_refuse_unreadable_rows(row):
    assert authority.attribution(row) is None
    assert authority.creator_fields(row) == {}


def test_attribution_literals():
    row = _wake_row(_grant('worker'))
    assert authority.attribution(row) == {
        'created_by': {'role': 'worker', 'conversationId': 'worker-conversation',
                       'turnId': 'turn-worker', 'attemptId': 'attempt-worker',
                       'assignmentId': 'assignment-worker', 'requestAttemptId': None,
                       'projectPath': PROJECT, 'leadConversationId': COORDINATOR},
        'purpose': 'Job 42 should have finished; read its log.',
    }
    assert authority.creator_fields(row) == {
        'created_by_role': 'worker', 'created_by_conversation': 'worker-conversation',
        'created_by_assignment': 'assignment-worker',
        'purpose': 'Job 42 should have finished; read its log.',
    }


# ── owner_paused ─────────────────────────────────────────────────────────────

@pytest.mark.parametrize('row,expected', [
    ({'tools_config': {'ownerPaused': True}}, True),
    ({'tools_config': {'creatorGrant': _grant(), 'ownerPaused': True}}, True),
    ({'tools_config': json.dumps({'ownerPaused': True})}, True),
    ({'tools_config': '{"ownerPaused": true}'}, True),
    ({'tools_config': {'ownerPaused': 1}}, False),
    ({'tools_config': {'ownerPaused': 'true'}}, False),
    ({'tools_config': {'ownerPaused': [True]}}, False),
    ({'tools_config': {'ownerPaused': False}}, False),
    ({'tools_config': {'ownerPaused': None}}, False),
    ({'tools_config': {}}, False),
    ({'tools_config': 'not json'}, False),
    ({'tools_config': '[]'}, False),
    ({'tools_config': ['ownerPaused']}, False),
    ({}, False),
])
def test_owner_paused_rust_engine(row, expected):
    assert authority.owner_paused(row) is expected


# ── encode_grant ─────────────────────────────────────────────────────────────

ENCODE_CASES = [
    {},
    _grant(),
    _grant('coordinator', workspace=PROJECT),
    {'z': 1, 'a': 2, 'm': [3, 2, 1]},
    {'项目': 'é', 'café': '🚀', 'ascii': 'plain'},
    {'text': 'line\n\ttab\x01quote"back\\slash\x7f'},
    {'nested': {'b': {'d': 4, 'c': 3}, 'a': [{'y': 2, 'x': 1}]}},
    {'none': None, 'bool': True, 'int': 2 ** 80, 'float': 1.5, 'negzero': -0.0},
    {'smallest': 1e-5, 'large': 1e16, 'negative': -1.25e-7},
    {2: 'two', 10: 'ten'},
    {True: 'yes', False: 'no'},
    {1.5: 'x', 2: 'y'},
    ('tuple', 1),
]


@pytest.mark.parametrize('grant', ENCODE_CASES)
def test_encode_grant_matches_python_json(grant):
    expected = json.dumps(grant, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    assert authority.encode_grant(grant) == expected


@pytest.mark.parametrize('grant', [
    {'nan': float('nan'), 'inf': float('inf'), 'ninf': float('-inf')},
    {'smallest': 1e-5, 'large': 1e16},
])
def test_encode_grant_keeps_python_number_literals(grant):
    expected = json.dumps(grant, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    assert authority.encode_grant(grant) == expected


@pytest.mark.parametrize('grant', [
    {('tuple', 'key'): 1},
    {'bad': {1, 2}},
    {1: 'x', 'a': 'y'},
    object(),
])
def test_encode_grant_refuses_what_python_json_refuses(grant):
    with pytest.raises(TypeError):
        authority.encode_grant(grant)


@pytest.mark.parametrize('grant', [
    _grant(),
    _grant('coordinator', workspace=PROJECT),
    _grant(creator=_creator('worker', assignmentId='任务-1'),
           reason='检查 — café 🚀\nsecond line'),
    _grant(projectPath='/work/项目', extra={'nested': [1, None, True]}),
])
def test_encode_and_read_round_trip(grant):
    encoded = authority.encode_grant(grant)
    assert encoded == _canonical(grant)
    assert json.loads(encoded) == grant

    wake = {'id': 'wake-1', 'task_type': 'project_wake', 'command': encoded}
    assert authority.read_grant(wake) == grant
    assert authority.row_scope(wake) == 'project'

    prompt = _prompt_row(grant)
    assert authority.read_grant(prompt) == grant
    assert authority.read_grant(_prompt_row(grant, text=True)) == grant
    assert authority.attribution(prompt)['purpose'] == grant['reason']


def test_rust_row_scope_respects_config_constants():
    row = {'task_type': 'custom_wake', 'command': _canonical(_grant())}
    assert _rust_bridge.call('authority.row_scope', {
        'row': row, 'project_wake_type': 'custom_wake',
    }) == 'project'
    assert _rust_bridge.call('authority.row_scope', {
        'row': row, 'project_wake_type': 'project_wake',
    }) == 'system'

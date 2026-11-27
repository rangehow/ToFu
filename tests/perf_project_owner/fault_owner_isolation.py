"""Synthetic cross-owner/project isolation through the real disposable Sidecar.

No HTTP authentication is simulated: owners are explicit repository arguments.
This checks repository/storage isolation and stale acknowledgements, not login,
network recovery, or isolation of a running deployment.
Run: .venv/bin/python3 -m pytest -q -s -p no:cacheprovider tests/perf_project_owner/fault_owner_isolation.py
"""
import uuid

import pytest

pytest_plugins = ('tests._chat_sidecar',)
pytestmark = pytest.mark.api


def test_same_project_names_cannot_cross_owner_board_and_report(chat_sidecar):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.coordinator_reports import CoordinatorReports
    from lib.conversations.project_coordination import ProjectCoordinationRepository

    path = '/synthetic/fault-owner-' + uuid.uuid4().hex
    other = path + '-other'
    owner_one, owner_two = ProjectCoordinationRepository(1), ProjectCoordinationRepository(2)
    binding_one = owner_one.create(path, folder_id='test', expected_revision=0, command_id='one')
    binding_two = owner_two.create(path, folder_id='test', expected_revision=0, command_id='two')
    binding_other = owner_one.create(other, folder_id='test', expected_revision=0, command_id='other')
    assert len({binding_one['conversationId'], binding_two['conversationId'], binding_other['conversationId']}) == 3

    def scope(owner, project, binding):
        return {'owner': owner, 'projectPath': project, 'coordinatorId': binding['conversationId'],
                'bindingRevision': binding['revision']}

    scope_one = scope(1, path, binding_one)
    scope_two = scope(2, path, binding_two)
    scope_other = scope(1, other, binding_other)
    cases = [(scope_one, 'owner-one'), (scope_two, 'owner-two'), (scope_other, 'other-project')]
    for current, summary in cases:
        board = CoordinatorTaskProgress(current['owner'], current['projectPath'])
        board.publish(current, {'summary': summary, 'tasks': []})
    for current, summary in cases:
        board = CoordinatorTaskProgress(current['owner'], current['projectPath']).read()
        assert board['conversationId'] == current['coordinatorId']
        assert board['board']['summary'] == summary

    first = CoordinatorReports(1, path)
    second = CoordinatorReports(2, path)
    result_one = first.publish(scope_one, {'title': 'One', 'message': 'owner-one report',
                                          'kind': 'delivery', 'idempotency_key': 'same-key'})
    result_two = second.publish(scope_two, {'title': 'Two', 'message': 'owner-two report',
                                           'kind': 'delivery', 'idempotency_key': 'same-key'})
    assert first.publish(scope_one, {'title': 'One', 'message': 'owner-one report',
                                     'kind': 'delivery', 'idempotency_key': 'same-key'}) == result_one
    assert first.read()['latest']['turnId'] == result_one['turnId']
    assert second.read()['latest']['turnId'] == result_two['turnId']
    assert result_one['turnId'] != result_two['turnId']
    ack = {'path': path, 'conversationId': binding_one['conversationId'],
           'bindingRevision': binding_one['revision'], 'turnId': result_one['turnId']}
    with pytest.raises(PermissionError):
        second.mark_read(ack)
    assert second.read()['unread'] is True
    newer = first.publish(scope_one, {'title': 'Newer', 'message': 'new owner-one report',
                                      'kind': 'progress', 'idempotency_key': 'next'})
    after_stale_ack = first.mark_read(ack)
    assert after_stale_ack['unread'] is True
    assert after_stale_ack['latest']['turnId'] == newer['turnId']
    assert first.mark_read({**ack, 'turnId': newer['turnId']})['unread'] is False
    assert second.read()['unread'] is True
    assert CoordinatorReports(1, other).read()['latest'] is None
    assert owner_one.read(path)['conversationId'] == binding_one['conversationId']
    assert owner_two.read(path)['conversationId'] == binding_two['conversationId']
    print('real Sidecar: duplicate report replayed; owners/projects isolated; cross-owner ACK refused; stale ACK kept newer unread')

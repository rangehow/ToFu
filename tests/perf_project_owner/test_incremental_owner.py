"""Synthetic lead deliverable projection against an isolated SQLite Sidecar.

This is a storage/repository integration test, not a browser/SSE latency test.
It exercises the real per-Turn delta (including tombstones), ownership and an
authority stop/start, with a fresh read-model cache after the restart. All
report text and project paths below are fabricated for this test.
"""

import pytest

pytest_plugins = ('tests.support.semantic_authorities',)
pytestmark = pytest.mark.api


@pytest.mark.parametrize('semantic_authority', ['sqlite'], indirect=True)
def test_old_read_model_new_turns_tombstone_and_sqlite_restart(semantic_authority, monkeypatch):
    from lib import storage, turn_lifecycle
    from lib.storage import service as storage_service
    from lib.conversations import lead_deliverables
    from lib.conversations.coordinator_reports import CoordinatorReports
    from lib.conversations.lead_deliverables import DeliverablesPage
    from lib.conversations.lead_turn_facts import LeadTurnFacts
    from lib.conversations.project_coordination import ProjectCoordinationRepository

    factory, owner, _ = semantic_authority
    monkeypatch.setattr(storage, 'get_storage_client', factory)
    # Push is an invalidation hint, not the persisted event or Turn authority;
    # suppress it to keep this integration test self-contained.
    monkeypatch.setattr(lead_deliverables, 'notify', lambda *args: None)
    monkeypatch.setattr(lead_deliverables, 'TURN_FACTS', LeadTurnFacts(lead_deliverables.turn_facts))
    project = '/synthetic-project/owner-delta'
    binding = ProjectCoordinationRepository(owner).create(
        project, folder_id='synthetic-folder', expected_revision=0, command_id='synthetic-create')
    lead = binding['conversationId']
    scope = {'owner': owner, 'projectPath': project, 'coordinatorId': lead,
             'bindingRevision': binding['revision']}
    reports = CoordinatorReports(owner, project, notify=lambda *_: None,
                                 relay=lambda *_args, **_kwargs: None)

    first = reports.publish(scope, {'title': 'Synthetic first', 'message': 'A' * 3900,
                                    'kind': 'delivery', 'idempotency_key': 'synthetic-first'})
    walk_calls, delta_calls = [], []
    walk, delta = turn_lifecycle.lane_turns_newest_first, turn_lifecycle.turns_changed_since

    def counted_walk(conversation_id, *args, **kwargs):
        walk_calls.append(conversation_id)
        return walk(conversation_id, *args, **kwargs)

    def counted_delta(conversation_id, *args, **kwargs):
        delta_calls.append(conversation_id)
        return delta(conversation_id, *args, **kwargs)

    monkeypatch.setattr(turn_lifecycle, 'lane_turns_newest_first', counted_walk)
    monkeypatch.setattr(turn_lifecycle, 'turns_changed_since', counted_delta)

    def page():
        return DeliverablesPage(owner, lead, artifacts=lambda _: []).read(project_path=project)

    def full_walk():
        return DeliverablesPage(owner, lead, artifacts=lambda _: [], turns=lambda conversation: (
            row for row, _ in walk(conversation, user_id=owner))).read(project_path=project)

    old = page()
    assert [item['title'] for item in old['items']] == ['Synthetic first']
    assert old == full_walk()
    assert walk_calls == [lead] and len(delta_calls) == 1

    second = reports.publish(scope, {'title': 'Synthetic second', 'message': 'B' * 3900,
                                     'kind': 'delivery', 'idempotency_key': 'synthetic-second'})
    updated = page()
    assert [item['title'] for item in updated['items']] == ['Synthetic second', 'Synthetic first']
    assert updated == full_walk()
    assert walk_calls == [lead] and len(delta_calls) == 2

    turn_lifecycle.delete_turns(lead, [first['turnId']], user_id=owner)
    after_delete = page()
    assert [item['title'] for item in after_delete['items']] == ['Synthetic second']
    assert after_delete == full_walk()
    assert walk_calls == [lead] and len(delta_calls) == 3
    with pytest.raises(PermissionError):
        DeliverablesPage(owner + 1, lead, artifacts=lambda _: []).read(project_path=project)

    # A real SQLite Sidecar process restart, not a Coordinator/Worker restart.
    # Dropping the reconstructible cache mimics a fresh application reader.
    runtime = storage_service.storage_runtime()
    runtime.stop()
    runtime.start()
    monkeypatch.setattr(lead_deliverables, 'TURN_FACTS', LeadTurnFacts(lead_deliverables.turn_facts))
    restarted = page()
    assert restarted == after_delete == full_walk()
    assert walk_calls == [lead, lead] and len(delta_calls) == 4
    assert restarted['items'][0]['source']['turnId'] == second['turnId']

"""Synthetic recipient-identity contract for the daily digest.

The digest may target only the owner's current command chat or the owner's
current Global Router binding. A command-chat rebind that commits between the
digest's lookup and the outbox admission must never queue the summary to the
superseded thread (docs/ROUTER.md R10).

Everything here is synthetic: an in-memory record authority, a fake executor
wake, and no network or real storage.
"""
from copy import deepcopy
from datetime import datetime

import pytest

from lib.channels.model import ThreadKey
from lib.channels.store import ChannelStore
from lib.agent_core.storage_errors import StorageError

pytestmark = pytest.mark.unit

OWNER = 1101
OTHER = 2202
BODY = 'Synthetic digest body'
DAY_1 = datetime(2031, 2, 3, 21, 0)
DAY_2 = datetime(2031, 2, 4, 21, 0)
OLD = 'dx:gid:111'
NEW = 'dx:gid:222'
FOREIGN = 'dx:gid:333'


class SyntheticAuthority:
    """Owner-prefixed in-memory record authority with a scripted account view."""

    def __init__(self):
        self.rows = {}
        self.script = {}
        self.calls = []

    def __call__(self, **kwargs):
        return self

    def query(self, operation, payload, **kwargs):
        self.calls.append(operation)
        if operation == 'record.get':
            key = (payload['namespace'], payload['key'])
            scripted = self.script.get(key)
            if scripted:
                return deepcopy(scripted.pop(0))
            return deepcopy(self.rows.get(key))
        if operation == 'record.list':
            prefix, after = payload['prefix'], payload.get('after_key', '')
            keys = sorted(key for (namespace, key) in self.rows
                          if namespace == payload['namespace']
                          and key.startswith(prefix) and key > after)
            return [{'key': key, **deepcopy(self.rows[(payload['namespace'], key)])}
                    for key in keys[:payload.get('limit', 1000)]]
        raise AssertionError(operation)

    def command(self, operation, payload, command_id):
        self.calls.append(operation)
        key = (payload['namespace'], payload['key'])
        old = self.rows.get(key)
        version = old['version'] if old else 0
        if payload['expected_version'] != version:
            raise StorageError('database_conflict', 'synthetic CAS conflict')
        if operation == 'record.delete':
            self.rows.pop(key, None)
            return {'deleted': True}
        assert operation == 'record.put'
        self.rows[key] = {'value': deepcopy(payload['value']), 'version': version + 1}
        return {'version': version + 1}


def _enable(store, chat):
    store.update_account('dx', lambda row: {
        **row, 'enabled': True, 'identity': {'uid': '1'}, 'commandChat': chat})


def _rebind(store, chat):
    store.update_account('dx', lambda row: {**row, 'commandChat': chat})


class _Reports:
    """Records the scope a digest fallback would publish into."""

    calls = []

    def __init__(self, owner, path, *, client=None):
        self.owner = owner
        self.path = path

    def publish(self, scope, payload):
        self.calls.append((deepcopy(scope), deepcopy(payload)))
        return {'conversationId': scope['coordinatorId'], 'published': True}


def _native_available():
    from lib.router.proactive import digest
    return digest._native is not None


def _run(monkeypatch, authority, now, *, router=None):
    import lib.channels.outbox as outbox
    import lib.router.proactive.digest as digest

    wakes = []
    monkeypatch.setattr('lib.storage.get_storage_client', authority)
    monkeypatch.setattr(outbox, 'kick', lambda owner, channel=None: wakes.append((owner, channel)))
    monkeypatch.setattr(digest, '_native', None)
    monkeypatch.setattr(digest, 'assemble_digest',
                        lambda *args, **kwargs: (BODY, {'language': 'en'}))
    monkeypatch.setattr('lib.router.binding.global_router',
                        lambda *args, **kwargs: dict(router or {'availability': 'unavailable'}))
    result = digest.run_digest({'user_id': OWNER}, client=authority, now=now)
    return result, wakes


def _item(store, thread, day):
    return store.outbox_item(store.outbox_item_id(
        store.owner, thread, f'digest:{store.owner}:{day}:dx'))[0]


def _outbox_rows(authority, owner):
    prefix = f'u{owner}/outbox/'
    return [key for (namespace, key) in authority.rows
            if namespace == 'channels.v1' and key.startswith(prefix)]


def test_rebind_moves_the_digest_and_leaves_the_old_thread_untouched(monkeypatch):
    authority = SyntheticAuthority()
    store = ChannelStore(OWNER, client=authority)
    _enable(store, OLD)
    other = ChannelStore(OTHER, client=authority)
    _enable(other, FOREIGN)

    (ok_1, _), wakes_1 = _run(monkeypatch, authority, DAY_1)
    assert ok_1 and wakes_1 == [(OWNER, 'dx')]
    assert _item(store, OLD, '2031-02-03') is not None

    _rebind(store, NEW)
    (ok_2, _), wakes_2 = _run(monkeypatch, authority, DAY_2)
    assert ok_2 and wakes_2 == [(OWNER, 'dx')]

    # The new run follows the owner's current command chat; the superseded
    # thread gets no second item, and the other owner is never a target.
    assert _item(store, OLD, '2031-02-04') is None
    assert _item(store, NEW, '2031-02-04') is not None
    assert _item(other, FOREIGN, '2031-02-04') is None
    assert len(_outbox_rows(authority, OTHER)) == 0


def test_rebind_between_lookup_and_admission_never_queues_to_the_old_thread(monkeypatch):
    authority = SyntheticAuthority()
    store = ChannelStore(OWNER, client=authority)
    _enable(store, OLD)
    # A non-command thread with replyPolicy=auto would otherwise let the
    # digest's owner authority pass _admission as an owner_request.
    store.update_thread(ThreadKey.parse(OLD),
                        lambda row: {**row, 'replyPolicy': 'auto'})

    # First dx account read is the digest's target lookup (OLD); the read
    # inside enqueue's admission sees the committed rebind (NEW).
    account_key = ('channels.v1', f'u{OWNER}/account/dx')
    snapshot = deepcopy(authority.rows[account_key])
    rebounded = deepcopy(snapshot)
    rebounded['value']['commandChat'] = NEW
    authority.script[account_key] = [deepcopy(snapshot), rebounded]

    (ok, result), wakes = _run(monkeypatch, authority, DAY_1)

    # The stale target is refused before any outbox record exists, so neither
    # the superseded thread nor the thread that replaced it receives this run.
    assert _item(store, OLD, '2031-02-03') is None
    assert _item(store, NEW, '2031-02-03') is None
    assert wakes == []
    assert ok is False
    assert 'enqueue failed' in result and 'Global Router unavailable' in result

    # An executor pass over the owner's channel finds nothing to send: the old
    # thread's zero delivery is not merely an unrun wake.
    import lib.channels.outbox as outbox

    class Sender:
        def __init__(self):
            self.calls = []

        def send(self, *args, **kwargs):
            self.calls.append((args, kwargs))
            raise AssertionError('no channel send is expected')

    sender = Sender()
    assert outbox.execute(OWNER, sender, channel='dx', store=store) == 0
    assert sender.calls == []


def test_native_enqueue_dependency_keeps_owner_store_and_command_chat_precondition(monkeypatch):
    import lib.channels.outbox as outbox
    from lib.router.proactive import digest

    authority = SyntheticAuthority()
    _enable(ChannelStore(OWNER, client=authority), OLD)
    _enable(ChannelStore(OTHER, client=authority), FOREIGN)
    called = {}

    def fake_enqueue(owner, thread, text, **kwargs):
        called.update(owner=owner, thread=thread, **kwargs)
        raise RuntimeError('synthetic stop after recording the call')

    monkeypatch.setattr(outbox, 'enqueue', fake_enqueue)
    deps = digest._digest_dependencies({'user_id': OWNER}, client=authority, now=DAY_1)
    # The lookup and the enqueue dependency see only the task owner's account.
    assert deps['command_chats'](OWNER) == [('dx', '大象', OLD)]
    with pytest.raises(RuntimeError):
        deps['enqueue'](OWNER, OLD, BODY, 'synthetic-key',
                        {'initiator': 'system', 'kind': 'digest'}, 'owner')
    assert called['owner'] == OWNER and called['thread'] == OLD
    assert called['store'].owner == OWNER
    assert called['require_command_chat'] is True


class _Bindings:
    def __init__(self, view):
        self.view = view

    def read(self, path):
        return dict(self.view)


@pytest.mark.skipif(not _native_available(), reason='native scheduler extension absent')
def test_native_digest_refuses_the_superseded_thread(monkeypatch):
    import lib.channels.outbox as outbox
    from lib.router.proactive import digest

    authority = SyntheticAuthority()
    store = ChannelStore(OWNER, client=authority)
    _enable(store, OLD)
    store.update_thread(ThreadKey.parse(OLD),
                        lambda row: {**row, 'replyPolicy': 'auto'})
    account_key = ('channels.v1', f'u{OWNER}/account/dx')
    snapshot = deepcopy(authority.rows[account_key])
    rebounded = deepcopy(snapshot)
    rebounded['value']['commandChat'] = NEW
    authority.script[account_key] = [deepcopy(snapshot), rebounded]

    monkeypatch.setattr('lib.storage.get_storage_client', authority)
    monkeypatch.setattr(outbox, 'kick', lambda *args, **kwargs: None)
    monkeypatch.setattr(digest, 'assemble_digest',
                        lambda *args, **kwargs: (BODY, {'language': 'en'}))
    monkeypatch.setattr('lib.router.binding.global_router',
                        lambda *args, **kwargs: {'availability': 'unavailable'})

    deps = digest._digest_dependencies({'user_id': OWNER}, client=authority, now=DAY_1)
    ok, result = digest._native.run_digest_task({'user_id': OWNER}, deps)

    assert _item(store, OLD, '2031-02-03') is None
    assert _item(store, NEW, '2031-02-03') is None
    assert ok is False
    assert 'Global Router unavailable' in result


def test_report_fallback_revalidates_the_current_binding(monkeypatch):
    from lib.conversations.coordinator_reports import CoordinatorReports

    monkeypatch.setattr('lib.conversations.lead_deliverables.notify',
                        lambda *args, **kwargs: None)
    authority = SyntheticAuthority()
    appended = []

    def append_turn(conversation, **kwargs):
        appended.append((conversation, kwargs))
        return {'turn': {'conversationId': conversation,
                         'turnId': f'turn-{len(appended)}', 'ordinal': len(appended),
                         'createdAt': 1, 'actor': kwargs['actor'],
                         'kind': kwargs['kind'], 'projection': kwargs['projection']}}

    binding = {'projectPath': '/synthetic/router', 'conversationId': 'router-1',
               'revision': 1, 'availability': 'available'}
    reports = CoordinatorReports(
        OWNER, '/synthetic/router', client=authority, bindings=_Bindings(binding),
        append_turn=append_turn, notify=lambda *args, **kwargs: None,
        relay=lambda *args, **kwargs: None)
    request = {'kind': 'progress', 'title': 'Digest 1', 'message': BODY,
               'idempotency_key': 'digest-1'}
    reports.publish({'owner': OWNER, 'projectPath': '/synthetic/router',
                     'coordinatorId': 'router-1', 'bindingRevision': 1}, request)
    assert appended[-1][0] == 'router-1'

    binding.update(conversationId='router-2', revision=2)
    # A scope captured before the rebind is refused before any Turn is appended.
    with pytest.raises(PermissionError):
        reports.publish({'owner': OWNER, 'projectPath': '/synthetic/router',
                         'coordinatorId': 'router-1', 'bindingRevision': 1},
                        {**request, 'idempotency_key': 'digest-2'})
    assert [conversation for conversation, _ in appended] == ['router-1']

    reports.publish({'owner': OWNER, 'projectPath': '/synthetic/router',
                     'coordinatorId': 'router-2', 'bindingRevision': 2},
                    {**request, 'idempotency_key': 'digest-3'})
    assert appended[-1][0] == 'router-2'


def test_no_command_chat_and_no_router_binding_sends_nothing(monkeypatch):
    authority = SyntheticAuthority()
    store = ChannelStore(OWNER, client=authority)
    _enable(store, None)

    (ok, result), wakes = _run(monkeypatch, authority, DAY_1,
                               router={'availability': 'unavailable'})

    assert ok is False
    assert 'No available command chat' in result
    assert wakes == []
    assert _outbox_rows(authority, OWNER) == []


def test_no_command_chat_publishes_only_the_current_router_binding(monkeypatch):
    authority = SyntheticAuthority()
    store = ChannelStore(OWNER, client=authority)
    _enable(store, None)
    monkeypatch.setattr('lib.conversations.coordinator_reports.CoordinatorReports', _Reports)
    monkeypatch.setattr('lib.router.home.router_home_path', lambda owner: '/synthetic/router')
    _Reports.calls = []

    router = {'availability': 'available', 'conversationId': 'router-old', 'revision': 4}
    (ok_1, _), _ = _run(monkeypatch, authority, DAY_1, router=router)
    assert ok_1
    assert (_Reports.calls[-1][0]['coordinatorId'],
            _Reports.calls[-1][0]['bindingRevision']) == ('router-old', 4)

    router.update(conversationId='router-new', revision=5)
    (ok_2, _), _ = _run(monkeypatch, authority, DAY_2, router=router)
    assert ok_2
    day_2_calls = [call for call in _Reports.calls
                   if call[1]['idempotency_key'] == f'digest:{OWNER}:2031-02-04']
    assert len(day_2_calls) == 1
    assert day_2_calls[0][0]['coordinatorId'] == 'router-new'
    assert day_2_calls[0][0]['bindingRevision'] == 5
    # The superseded binding is not a fallback target for the new run.
    assert all(call[0]['coordinatorId'] != 'router-old'
               for call in day_2_calls)

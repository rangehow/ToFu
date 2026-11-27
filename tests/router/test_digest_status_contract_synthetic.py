"""Synthetic digest status and caller-compatibility contracts; no real transport."""
from copy import deepcopy
from datetime import datetime
from types import SimpleNamespace

import pytest


OWNER = 1101
WHEN = datetime(2031, 2, 3, 21, 0)
BODY = 'Synthetic text · 你好\nSecond line remains intact.'


class SyntheticFailure(Exception):
    def __init__(self, code='synthetic_failure'):
        super().__init__('synthetic')
        self.code = code


@pytest.fixture
def boundary(monkeypatch):
    """Exercise caller control flow with fake targets, no store and no transport."""
    import lib.channels.outbox as outbox
    import lib.conversations.coordinator_reports as reports
    import lib.router.proactive.digest as digest

    world = SimpleNamespace(events=[], text=BODY, chats=[], enqueue_results={}, router='available',
                            lookup_error=None, publish_error=None, router_error=None, published=[])

    def assemble(owner, **kwargs):
        world.events.append('assemble')
        return world.text, {'questions': 1}

    def chats(owner, client):
        world.events.append('lookup')
        if world.lookup_error:
            raise world.lookup_error
        return list(world.chats)

    def enqueue(owner, thread, text, **kwargs):
        world.events.append('enqueue:' + thread)
        assert text == BODY
        result = world.enqueue_results[thread]
        if isinstance(result, Exception):
            raise result
        if not isinstance(result, str):
            return result
        from lib.channels.model import OutboxItem
        return OutboxItem(id='fake-item', thread=thread, text=text, idempotency_key='fake-key',
                          state=result, origin={}, created_at_ms=0, updated_at_ms=0)

    def router(owner, **kwargs):
        world.events.append('router')
        if world.router_error:
            raise world.router_error
        return {'availability': world.router, 'conversationId': 'fake-router', 'revision': 1}

    def home(owner):
        world.events.append('home')
        return '/synthetic-home'

    class Reports:
        def __init__(self, owner, path, *, client=None):
            world.events.append('reports')

        def publish(self, scope, report):
            world.events.append('publish')
            if world.publish_error:
                raise world.publish_error
            world.published.append(report['message'])

    monkeypatch.setattr(digest, 'assemble_digest', assemble)
    monkeypatch.setattr(digest, '_push_command_chats', chats)
    monkeypatch.setattr(outbox, 'enqueue', enqueue)
    monkeypatch.setattr('lib.router.binding.global_router', router)
    monkeypatch.setattr('lib.router.home.router_home_path', home)
    monkeypatch.setattr(reports, 'CoordinatorReports', Reports)
    world.run = lambda: digest.run_digest({'user_id': OWNER}, now=WHEN)
    return world


def _two_chats(world, first, second):
    world.chats = [('dx', 'A', 'dx:gid:111'), ('wecom', 'B', 'wecom:uid:aa')]
    world.enqueue_results = {'dx:gid:111': first, 'wecom:uid:aa': second}


# These six public-behavior scenarios are run against both the parent source
# and the candidate. The expected control-flow/exception contract is the same.
def test_compat_empty_skips_every_effect(boundary):
    boundary.text = None
    assert boundary.run() == (True, 'Nothing to digest; skipped.')
    assert boundary.events == ['assemble']


def test_compat_account_lookup_exception_propagates(boundary):
    failure = boundary.lookup_error = SyntheticFailure()
    with pytest.raises(SyntheticFailure) as raised:
        boundary.run()
    assert raised.value is failure
    assert boundary.events == ['assemble', 'lookup']


def test_compat_no_chat_router_unavailable(boundary):
    boundary.router = 'unavailable'
    assert boundary.run()[0] is False
    assert boundary.events == ['assemble', 'lookup', 'router']


def test_compat_router_lookup_exception_propagates(boundary):
    failure = boundary.router_error = SyntheticFailure()
    with pytest.raises(SyntheticFailure) as raised:
        boundary.run()
    assert raised.value is failure
    assert boundary.events == ['assemble', 'lookup', 'router']


def test_compat_no_chat_publishes_fallback(boundary):
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'router', 'home', 'reports', 'publish']
    assert boundary.published == [BODY]


def test_compat_fallback_exception_propagates(boundary):
    failure = boundary.publish_error = SyntheticFailure()
    with pytest.raises(SyntheticFailure) as raised:
        boundary.run()
    assert raised.value is failure
    assert boundary.events == ['assemble', 'lookup', 'router', 'home', 'reports', 'publish']


def test_compat_partial_and_all_enqueue_errors_keep_order_and_fallback(boundary):
    _two_chats(boundary, 'queued', SyntheticFailure())
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa']
    boundary.events.clear()
    _two_chats(boundary, SyntheticFailure(), SyntheticFailure())
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa',
                               'router', 'home', 'reports', 'publish']
    assert boundary.published == [BODY]


def test_compat_unexpected_return_state_property_is_not_evaluated(boundary):
    class UnexpectedItem:
        @property
        def state(self):
            raise AssertionError('status inspection must not execute arbitrary properties')
    _two_chats(boundary, UnexpectedItem(), 'queued')
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa']
    boundary.events.clear()
    _two_chats(boundary, None, 'queued')
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa']


def test_compat_exception_code_property_is_not_evaluated(boundary):
    class UnexpectedError(Exception):
        @property
        def code(self):
            raise AssertionError('error inspection must not execute arbitrary properties')
    _two_chats(boundary, UnexpectedError(), 'queued')
    assert boundary.run()[0] is True
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa']


@pytest.mark.parametrize('state', ['draft', 'queued', 'sending', 'unknown', 'sent', 'failed', 'discarded'])
def test_returned_state_is_described_without_claiming_delivery(boundary, state):
    boundary.chats = [('dx', 'A', 'dx:gid:111')]
    boundary.enqueue_results = {'dx:gid:111': state}
    ok, result = boundary.run()
    assert ok
    assert state in result.lower()
    assert 'digest sent to' not in result.lower()
    if state == 'sent':
        assert 'marked sent' in result.lower()
    if state in ('failed', 'discarded'):
        assert result.startswith('FAILED:')
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111']


@pytest.mark.parametrize('failure', ['failed', 'discarded', 'exception'])
def test_partial_failure_is_visible_without_changing_boolean_or_fallback(boundary, failure):
    from lib.channels.model import ChannelError
    _two_chats(boundary, 'queued', ChannelError('idempotency_conflict', 'synthetic') if failure == 'exception' else failure)
    ok, result = boundary.run()
    assert ok and result.startswith('FAILED:')
    assert 'queued' in result.lower()
    assert ('idempotency_conflict' if failure == 'exception' else failure) in result
    if failure == 'exception':
        assert 'unknown' in result.lower()
    assert boundary.events == ['assemble', 'lookup', 'enqueue:dx:gid:111', 'enqueue:wecom:uid:aa']


def test_enqueue_failures_are_not_called_no_command_chat(boundary):
    from lib.channels.model import ChannelError
    _two_chats(boundary, SyntheticFailure(), ChannelError('idempotency_conflict', 'synthetic'))
    boundary.router = 'unavailable'
    ok, result = boundary.run()
    assert not ok and 'enqueue' in result.lower() and 'unknown' in result.lower()
    assert 'idempotency_conflict' in result and 'no available command chat' not in result.lower()


def test_no_command_chat_and_unavailable_router_are_distinguished(boundary):
    boundary.router = 'unavailable'
    ok, result = boundary.run()
    assert not ok and 'no available command chat' in result.lower()
    assert 'global router unavailable' in result.lower()


class FakeAuthority:
    """Independent in-memory record port for an entirely synthetic account."""
    def __init__(self):
        self.rows = {}
        self.calls = []

    def __call__(self, **kwargs):
        return self

    def query(self, operation, payload, **kwargs):
        self.calls.append(operation)
        if operation == 'record.get':
            return deepcopy(self.rows.get((payload['namespace'], payload['key'])))
        if operation == 'record.list':
            prefix, after = payload['prefix'], payload.get('after_key', '')
            keys = sorted(key for namespace, key in self.rows
                          if namespace == payload['namespace'] and key.startswith(prefix) and key > after)
            return [{'key': key, **deepcopy(self.rows[(payload['namespace'], key)])}
                    for key in keys[:payload.get('limit', 1000)]]
        raise AssertionError(operation)

    def command(self, operation, payload, command_id):
        from lib.agent_core.storage_errors import StorageError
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


class FakeSender:
    def __init__(self):
        self.calls = []

    def send(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        raise AssertionError('no sender is run in these tests')


def test_default_path_uses_fake_authority_and_fake_wake(monkeypatch):
    import lib.channels.outbox as outbox
    import lib.router.proactive.digest as digest
    import lib.storage as storage
    from lib.channels.store import ChannelStore

    default, separate = FakeAuthority(), FakeAuthority()
    for client, chat in ((default, 'dx:gid:111'), (separate, 'dx:gid:222')):
        store = ChannelStore(OWNER, client=client)
        store.update_account('dx', lambda row: {
            **row, 'enabled': True, 'identity': {'uid': '1'}, 'commandChat': chat})
        client.calls.clear()
    wakes = []
    sender = FakeSender()
    monkeypatch.setattr(storage, 'get_storage_client', default)
    monkeypatch.setattr(outbox, 'kick', lambda owner, channel=None: wakes.append((owner, channel)))
    monkeypatch.setattr(digest, 'assemble_digest', lambda *args, **kwargs: (BODY, {}))
    ok, result = digest.run_digest({'user_id': OWNER}, now=WHEN)
    assert ok and 'queued' in result.lower()
    store = ChannelStore(OWNER, client=default)
    item_id = store.outbox_item_id(OWNER, 'dx:gid:111', f'digest:{OWNER}:2031-02-03:dx')
    item, version = store.outbox_item(item_id)
    assert item is not None and item.text == BODY and item.extra['authoredText'] == BODY
    assert item.extra['authority'] == 'owner' and item.state == 'queued'
    assert wakes == [(OWNER, 'dx')] and not sender.calls and not separate.calls
    item.state = 'unknown'
    store.save_outbox_item(item, version)
    wakes.clear()
    ok, result = digest.run_digest({'user_id': OWNER}, now=WHEN)
    assert ok and 'unknown' in result.lower() and not wakes and not sender.calls
    assert store.outbox_item(item_id)[0].text == BODY
    from lib.channels.model import DISCLOSURE_LABEL
    ordinary = outbox.enqueue(OWNER, 'dx:gid:333', BODY, idempotency_key='synthetic-chat',
                              origin={'kind': 'tool'}, authority='owner', store=store)
    assert ordinary.state == 'draft' and ordinary.text == f'{DISCLOSURE_LABEL} {BODY}'
    assert not sender.calls
    assert digest._push_command_chats(OWNER, separate) == [('dx', '大象', 'dx:gid:222')]


def test_fake_wake_exception_does_not_imply_record_absence(monkeypatch):
    import lib.channels.outbox as outbox
    import lib.router.proactive.digest as digest
    import lib.storage as storage
    from lib.channels.store import ChannelStore

    authority = FakeAuthority()
    store = ChannelStore(OWNER, client=authority)
    store.update_account('dx', lambda row: {
        **row, 'enabled': True, 'identity': {'uid': '1'}, 'commandChat': 'dx:gid:111'})
    monkeypatch.setattr(storage, 'get_storage_client', authority)
    monkeypatch.setattr(digest, 'assemble_digest', lambda *args, **kwargs: (BODY, {}))
    monkeypatch.setattr('lib.router.binding.global_router', lambda *args, **kwargs: {'availability': 'unavailable'})
    def fail_wake(*args, **kwargs):
        raise SyntheticFailure()
    monkeypatch.setattr(outbox, 'kick', fail_wake)
    ok, result = digest.run_digest({'user_id': OWNER}, now=WHEN)
    assert not ok and 'enqueue failed' in result.lower() and 'unknown' in result.lower()
    item_id = store.outbox_item_id(OWNER, 'dx:gid:111', f'digest:{OWNER}:2031-02-03:dx')
    item, _ = store.outbox_item(item_id)
    assert item is not None and item.text == BODY and item.extra['authoredText'] == BODY

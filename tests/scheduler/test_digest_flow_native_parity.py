"""Native digest assembly/delivery flow matches the Python handler oracle."""
from __future__ import annotations

from datetime import datetime

import pytest

from lib.router.proactive import digest

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(digest._native is None,
                       reason='native scheduler extension absent'),
]


class Recorder:
    def __init__(self, *, text='body', counts=None, chats=(), state='sent',
                 enqueue_error=None, detail='error', router=None):
        self.text = text
        self.counts = counts if counts is not None else {'language': 'en'}
        self.chats = list(chats)
        self.state = state
        self.enqueue_error = enqueue_error
        self.detail = detail
        self.router = router or {'availability': 'missing'}
        self.enqueues = []
        self.publishes = []
        self.logs = []

    def deps(self):
        def enqueue(owner, command_chat, text, key, origin, authority):
            self.enqueues.append((owner, command_chat, text, key, origin,
                                  authority))
            if self.enqueue_error is not None:
                raise self.enqueue_error
            return object()

        def publish(scope, payload):
            self.publishes.append((scope, payload))
            return {'ok': 1}

        return {
            'owner': lambda: 7,
            'assemble': lambda owner: (self.text, self.counts),
            'day': lambda: '2026-11-30',
            'command_chats': lambda owner: self.chats,
            'enqueue': enqueue,
            'outbox_state': lambda item: self.state,
            'enqueue_error_detail': lambda error: self.detail,
            'log_enqueue_failure': lambda channel, exc_info: self.logs.append(
                (channel, exc_info)),
            'global_router': lambda owner: self.router,
            'router_home': lambda owner: '/router/home',
            'publish': publish,
            'title_for_language': lambda language: 'Daily digest',
        }


def _run(**kwargs):
    recorder = Recorder(**kwargs)
    return (digest._native.run_digest_task({}, recorder.deps()),
            recorder)


def test_nothing_to_digest_short_circuits():
    result, recorder = _run(text=None)
    assert result == (True, 'Nothing to digest; skipped.')
    assert recorder.enqueues == [] and recorder.publishes == []


@pytest.mark.parametrize('state,display,failed', [
    ('sent', 'marked sent', False),
    ('queued', 'queued', False),
    ('failed', 'failed', True),
    ('discarded', 'discarded', True),
    ('other', 'status unavailable', False),
])
def test_outbox_results_and_failure_prefix(state, display, failed):
    result, recorder = _run(
        chats=[('wechat', 'WeChat', 'chat-1')], state=state)
    prefix = 'FAILED: ' if failed else ''
    assert result == (
        True,
        f'{prefix}Digest outbox results: WeChat={display}; these states do '
        f"not prove recipient delivery: {{'language': 'en'}}")
    assert len(recorder.enqueues) == 1
    assert recorder.enqueues[0][3] == 'digest:7:2026-11-30:wechat'
    assert recorder.publishes == []


def test_enqueue_failure_uses_detail_and_falls_back():
    result, recorder = _run(
        chats=[('wechat', 'WeChat', 'chat-1')],
        enqueue_error=RuntimeError('down'),
        router={'availability': 'available', 'conversationId': 'router',
                'revision': 3})
    assert result == (
        True,
        'FAILED: Digest enqueue results: WeChat=enqueue failed '
        '(error; commit/delivery unknown); in-app report publish returned: '
        "{'language': 'en'}")
    assert recorder.logs[0][0] == 'wechat'
    assert recorder.publishes[0][0] == {
        'owner': 7, 'projectPath': '/router/home',
        'coordinatorId': 'router', 'bindingRevision': 3}
    assert recorder.publishes[0][1]['title'] == 'Daily digest 2026-11-30'
    assert recorder.publishes[0][1]['idempotency_key'] == (
        'digest:7:2026-11-30')


def test_no_chat_without_router_is_a_failure():
    result, recorder = _run(router={'availability': 'missing'})
    assert result == (
        False,
        'No available command chat; in-app fallback unavailable '
        '(Global Router unavailable).')
    assert recorder.publishes == []


def test_returned_item_prevents_in_app_fallback_even_when_failed():
    result, recorder = _run(
        chats=[('wechat', 'WeChat', 'chat-1')], state='failed',
        router={'availability': 'available', 'conversationId': 'router',
                'revision': 3})
    assert result[0] is True
    assert result[1].startswith('FAILED: Digest outbox results:')
    assert recorder.publishes == []


def test_digest_select_deliveries():
    projects = [
        {'project_path': '/a', 'last_report': {
            'kind': 'delivery', 'title': 'Ship', 'unread': True}},
        {'project_path': '/b', 'last_report': {
            'kind': 'delivery', 'title': 'Read', 'unread': False}},
        {'project_path': '/c', 'last_report': {
            'kind': 'progress', 'title': 'Progress', 'unread': True}},
        {'project_path': '/d'},
    ]
    assert digest._native.digest_select_deliveries(projects) == [
        {'title': 'Ship', 'project': '/a'}]


def test_digest_select_silent():
    projects = [
        {'project_path': '/a', 'active_workers': 2},
        {'project_path': '/b', 'active_workers': 1,
         'last_report': {'kind': 'progress'}},
        {'project_path': '/c', 'active_workers': 0},
        {'project_path': '/d'},
    ]
    assert digest._native.digest_select_silent(projects) == ['a']


def test_native_wrapper_matches_python_delivery(monkeypatch):
    from lib.channels import model, outbox

    class Item:
        def __init__(self):
            self.state = 'sent'

    monkeypatch.setattr(digest, 'assemble_digest',
                        lambda owner, **kw: ('body', {'language': 'en'}))
    monkeypatch.setattr(digest, '_push_command_chats',
                        lambda owner, client: [('wechat', 'WeChat', 'chat-1')])
    monkeypatch.setattr(model, 'OutboxItem', Item)
    monkeypatch.setattr(outbox, 'enqueue', lambda *args, **kwargs: Item())
    fixed = datetime(2026, 11, 30, 9, 0)
    task = {'user_id': 7}
    native = digest.run_digest(task, client=object(), now=fixed)
    oracle = digest._python_run_digest(task, client=object(), now=fixed)
    assert native == oracle
    assert native == (
        True,
        "Digest outbox results: WeChat=marked sent; these states do not "
        "prove recipient delivery: {'language': 'en'}")

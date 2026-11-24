"""Settled Global Router replies wake the resident channel executor (C5)."""
from __future__ import annotations

import importlib.util
from pathlib import Path
from types import SimpleNamespace

import pytest

from lib.channels import autoreply
from lib.channels import outbox as local_outbox
from lib.channels.bots import ids
from tests.channels.conftest import OWNER, ROUTER

pytestmark = pytest.mark.unit

COMMAND_WECHAT = ids.thread_key('wechat', 'uid', 'fixture-owner')
COMMAND_DX = 'dx:gid:900'
GROUP_DX = 'dx:gid:500'
TURN_ID = 'settled-hello'
CHANNEL = {'channel': 'wechat', 'thread': str(COMMAND_WECHAT), 'eventIds': []}


class Sender:
    def __init__(self):
        self.sent = []

    def send(self, thread, text, *, marker, reply_to_external_id):
        self.sent.append((str(thread), text, marker, reply_to_external_id))
        return {'ok': True, 'externalId': str(7100000000000000000 + len(self.sent)),
                'clientId': f'uuid-{len(self.sent)}'}

    def history_since(self, thread, since_ms):
        return []


def _isolated_outbox_module():
    """Load a second copy of the outbox module to model a separate process."""
    spec = importlib.util.spec_from_file_location(
        'isolated_channel_outbox', Path(local_outbox.__file__).resolve())
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _enable_wechat(store):
    store.update_account('wechat', lambda account: {
        **account, 'enabled': True, 'appId': 'fixture-bot',
        'commandChat': str(COMMAND_WECHAT),
        'identity': {'uid': 'fixture-owner', 'name': ''}})


def _settle_reply():
    autoreply.on_task_terminal({'_userId': OWNER, 'convId': ROUTER,
                               '_turnId': TURN_ID, 'content': '你好', 'status': 'done'})


@pytest.fixture
def split_process(monkeypatch, store, tmp_path):
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: str(tmp_path))
    monkeypatch.setattr('lib.router.watchdog.signals.report_outbox_fault', lambda *args: None)
    _enable_wechat(store)
    remote = _isolated_outbox_module()
    sender = Sender()
    scheduler_ticks = []
    remote_wakes = []

    def run_resident_outbox():
        remote.execute(OWNER, sender, channel='wechat', store=store)

    def scheduler_tick():
        scheduler_ticks.append('tick')
        assert remote.wake_local_executors(OWNER, 'wechat') is True

    def resident_control_wake(owner):
        remote_wakes.append(owner)
        assert remote.wake_local_executors(owner, 'wechat') is True

    remote.register_executor(OWNER, run_resident_outbox, channel='wechat')
    monkeypatch.setattr(local_outbox, '_EXECUTORS', {})
    monkeypatch.setattr(local_outbox, '_hosts_channel_executors', lambda: False, raising=False)
    monkeypatch.setattr(local_outbox, '_wake_resident_executors', resident_control_wake, raising=False)
    monkeypatch.setattr(local_outbox, '_delivery_text', lambda store, item: item.text)
    monkeypatch.setattr(remote, '_delivery_text', lambda store, item: item.text)
    monkeypatch.setattr(autoreply, '_command_chat_enabled', lambda store: True)
    monkeypatch.setattr(autoreply, '_channel', lambda store, owner, conversation_id, turn_id: CHANNEL)
    monkeypatch.setattr(autoreply, '_terminal_outcome', lambda task: 'done')
    monkeypatch.setattr(autoreply, '_final_answer_attachments',
                        lambda task, owner, conversation_id, channel, text: (text, []))
    monkeypatch.setattr('lib.tasks_pkg.stream_handler._router_silence.silent_turn_declared',
                        lambda task: False)
    return SimpleNamespace(local=local_outbox, remote=remote, store=store, sender=sender,
                           scheduler_ticks=scheduler_ticks, remote_wakes=remote_wakes,
                           scheduler_tick=scheduler_tick, settle=_settle_reply)


def _reply_sent(store):
    reply_id = store.outbox_item_id(OWNER, str(COMMAND_WECHAT), TURN_ID)
    return store.outbox_item(reply_id)[0].state == 'sent'


def test_historical_local_only_kick_waited_for_the_scheduler_tick(split_process, monkeypatch):
    # Historical reproduction: a process-local kick crossed no process boundary,
    # so only the supervisor's next tick woke the resident WeChat executor.
    monkeypatch.setattr(split_process.local, '_wake_resident_executors',
                        lambda owner: None, raising=False)
    split_process.settle()
    assert split_process.sender.sent == []
    assert split_process.scheduler_ticks == []

    split_process.scheduler_tick()
    texts = [text for _, text, _, _ in split_process.sender.sent]
    assert texts == ['你好', '总负责人处理完成。']
    assert _reply_sent(split_process.store)
    assert split_process.scheduler_ticks == ['tick']


def test_settled_reply_reaches_wechat_without_a_scheduler_tick(split_process):
    split_process.settle()

    texts = [text for _, text, _, _ in split_process.sender.sent]
    assert texts == ['你好', '总负责人处理完成。']
    assert split_process.scheduler_ticks == []
    assert split_process.remote_wakes == [OWNER, OWNER]
    assert _reply_sent(split_process.store)


def test_scheduled_jobs_host_keeps_its_local_executor_wake(monkeypatch, store, tmp_path):
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: str(tmp_path))
    _enable_wechat(store)
    sender = Sender()
    control_calls = []

    def run_local_outbox():
        local_outbox.execute(OWNER, sender, channel='wechat', store=store)

    monkeypatch.setattr(local_outbox, '_EXECUTORS', {})
    monkeypatch.setattr(local_outbox, '_hosts_channel_executors', lambda: True, raising=False)
    monkeypatch.setattr(local_outbox, '_wake_resident_executors',
                        lambda owner: control_calls.append(owner), raising=False)
    monkeypatch.setattr(local_outbox, '_delivery_text', lambda store, item: item.text)
    local_outbox.register_executor(OWNER, run_local_outbox, channel='wechat')
    item = local_outbox.enqueue(OWNER, str(COMMAND_WECHAT), '你好',
                                idempotency_key=TURN_ID,
                                origin={'kind': 'router_reply', 'conversationId': ROUTER,
                                        'turnId': TURN_ID},
                                store=store)
    assert [text for _, text, _, _ in sender.sent] == ['你好']
    assert store.outbox_item(item.id)[0].state == 'sent'
    assert control_calls == []


def test_other_provider_drafts_still_need_owner_approval(monkeypatch, store, enabled):
    enabled(command_chat=COMMAND_DX)
    sender = Sender()
    monkeypatch.setattr(local_outbox, '_EXECUTORS', {})
    monkeypatch.setattr(local_outbox, '_hosts_channel_executors', lambda: False, raising=False)
    monkeypatch.setattr(local_outbox, '_wake_resident_executors', lambda owner: None, raising=False)
    monkeypatch.setattr(local_outbox, '_delivery_text', lambda store, item: item.text)
    item = local_outbox.enqueue(OWNER, GROUP_DX, '待批准', idempotency_key='approval-flow',
                                origin={'kind': 'router_reply', 'conversationId': ROUTER,
                                        'turnId': 'draft-turn'},
                                store=store)
    assert item.state == 'draft'
    local_outbox.execute(OWNER, sender, channel='dx', store=store)
    assert store.outbox_item(item.id)[0].state == 'draft'
    assert all(thread != GROUP_DX for thread, _, _, _ in sender.sent)

    approved = local_outbox.approve(OWNER, item.id, by='owner_settings', store=store)
    assert approved.state == 'queued'
    local_outbox.execute(OWNER, sender, channel='dx', store=store)
    assert any(thread == GROUP_DX and '待批准' in text
               for thread, text, _, _ in sender.sent)

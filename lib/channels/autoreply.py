"""Return Global Router command-chat receipts and visible progress (C5, single-path Rust cutover)."""
from __future__ import annotations

import threading
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.log import get_logger

logger = get_logger(__name__)
_INSTALLED = False
_INSTALL_LOCK = threading.Lock()
_NOTICE_RECOVERY_LOCK = threading.Lock()
_NOTICE_RECOVERY_PENDING: dict[tuple[int, str, str, str], dict | None] = {}
_NOTICE_RECOVERY_WORKER: threading.Thread | None = None


def _labels() -> dict[str, dict[str, str]]:
    return _rust('channels.autoreply.labels', {})


def install() -> bool:
    global _INSTALLED
    with _INSTALL_LOCK:
        if _INSTALLED:
            return False
        from lib.agent_core.push import hub
        from lib.tasks_pkg.manager._terminal import register_terminal_listener
        register_terminal_listener(on_task_terminal)
        hub.add_listener(on_task_event)
        _INSTALLED = True
        return True


def _channel(store, owner: int, conversation_id: str, turn_id: str) -> dict[str, Any] | None:
    from lib.channels.delivery import is_global_router
    return reply_origin(owner, conversation_id, turn_id) if is_global_router(owner, conversation_id) else None


def _command_chat_enabled(store) -> bool:
    from lib.channels.policy import has_command_chat
    return any(a.get('enabled') and has_command_chat(str(a.get('channel') or '')) for a in store.accounts())


def _enqueue(store, owner: int, channel: dict[str, Any], conversation_id: str, turn_id: str,
             kind: str, text: str, key: str, *, reply_to: str | None = None,
             attachments: list[dict[str, Any]] | None = None) -> None:
    text = str(text or '').strip()
    if not text:
        return
    from lib.channels import outbox
    from lib.channels.model import CHANNEL_TRAITS, ChannelError, ThreadKey
    if reply_to and not CHANNEL_TRAITS[ThreadKey.parse(channel['thread']).channel]['quoteReply']:
        reply_to = None
    try:
        outbox.enqueue(owner, channel['thread'], text, idempotency_key=key, reply_to=reply_to,
                       origin={'kind': kind, 'conversationId': conversation_id, 'turnId': turn_id},
                       attachments=attachments, store=store)
    except ChannelError as error:
        logger.warning('[Channels] %s not enqueued turn=%s: %s', kind, turn_id, error.code)


def acknowledge_command(owner: int, conversation_id: str, event, disposition: str) -> None:
    label = _labels()['receipt'].get(disposition)
    if label is None:
        return
    from lib.channels.store import ChannelStore
    channel = {'channel': event.channel, 'thread': str(event.thread), 'eventIds': [event.event_id]}
    _enqueue(ChannelStore(int(owner)), int(owner), channel, str(conversation_id), '',
             'router_receipt', label, 'receipt:' + event.event_id, reply_to=event.event_id)


def reply_origin(owner: int, conversation_id: str, turn_id: str) -> dict[str, Any] | None:
    from lib.turn_initiation import require_human_turn, steered_input_turn
    from lib.turn_lifecycle import get_turn
    output = get_turn(conversation_id, turn_id, user_id=owner)
    parent = (output or {}).get('parentTurnId')
    if not parent:
        return None
    human = get_turn(conversation_id, parent, user_id=owner)
    try:
        require_human_turn(human)
    except ValueError:
        human = None
    ch = (((human or {}).get('projection') or {}).get('origin') or {}).get('channel')
    if isinstance(ch, dict) and ch.get('thread'):
        return ch
    for rec in (output.get('projection') or {}).get('_userSteerInjects') or []:
        if not isinstance(rec, dict) or not rec.get('author'):
            continue
        try:
            source = steered_input_turn(output, str(rec.get('commandId') or ''))
            require_human_turn(source, user_id=owner)
        except ValueError:
            continue
        ch = ((source.get('projection') or {}).get('origin') or {}).get('channel')
        if isinstance(ch, dict) and ch.get('thread'):
            return ch
    return None


def _command_receipt_pending(task: dict[str, Any], store, channel: dict[str, Any]) -> bool:
    from lib.turn_lifecycle import get_attempt
    attempt_id = str(task.get('_attemptId') or '')
    if not attempt_id:
        return False
    attempt = get_attempt(attempt_id, user_id=int(task['_userId']))
    if not str((attempt or {}).get('commandId') or '').startswith('channel-owner-'):
        return False
    queued_label = _labels()['receipt']['queued']
    for event_id in channel.get('eventIds') or []:
        item, _ = store.outbox_item(store.outbox_item_id(int(task['_userId']), channel['thread'], 'receipt:' + str(event_id)))
        return item is not None and item.extra.get('authoredText') == queued_label
    return False


def _publish_segments(task: dict[str, Any], store, channel: dict[str, Any], conversation_id: str, turn_id: str) -> None:
    segments = task.get('segments')
    if not isinstance(segments, list):
        from lib.tasks_pkg.segments import assemble_segments
        segments = assemble_segments(task)
    from lib.tasks_pkg.stream_handler._intent_stall import strip_end_turn_marker, strip_silent_turn_marker
    from lib.tool_results.tool_round_replay import SUPERSEDED_PROVIDER_ATTEMPT_FIELD
    for seg in segments:
        if seg.get('type') != 'text' or seg.get('deliverable') is not False or seg.get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD):
            continue
        text = strip_silent_turn_marker(strip_end_turn_marker(str(seg.get('text') or '')))
        block_id = str(seg.get('blockId') or '').strip()
        if text and block_id:
            rev = _rust('channels.autoreply.segment_revision', {'text': text})['revision']
            _enqueue(store, int(task['_userId']), channel, conversation_id, turn_id,
                     'router_content', text, f'{turn_id}:content:{block_id}:{rev}')


def _publish_progress(task: dict[str, Any], store, channel: dict[str, Any],
                      conversation_id: str, turn_id: str, payload: dict[str, Any]) -> None:
    rev = _rust('channels.autoreply.parse_progress', {
        'tool_name': payload.get('toolName'), 'status': payload.get('status'), 'tool_content': payload.get('toolContent'),
    })['revision']
    if rev is None:
        return
    from lib.channels.delivery import global_router_binding
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.project_identity import normalize_project_path
    binding = global_router_binding(int(task['_userId']), create=False)
    board = CoordinatorTaskProgress(int(task['_userId']), normalize_project_path(binding['projectPath'])).read().get('board') or {}
    summary = str(board.get('summary') or '').strip()
    if board.get('revision') == rev and summary:
        _enqueue(store, int(task['_userId']), channel, conversation_id, turn_id,
                 'router_progress', '进度：' + summary, f'{turn_id}:progress:{rev}')


def on_task_event(stream: str, task_id: str, payload: dict[str, Any]) -> None:
    if stream != 'chat' or payload.get('type') not in ('tool_start', 'tool_complete', 'round_committed'):
        return
    try:
        owner = int(payload.get('_ownerUserId') or 0)
        conv_id, turn_id = str(payload.get('conversationId') or ''), str(payload.get('turnId') or '')
        if not owner or not conv_id or not turn_id:
            return
        from lib.channels.store import ChannelStore
        store = ChannelStore(owner)
        if not _command_chat_enabled(store) or (channel := _channel(store, owner, conv_id, turn_id)) is None:
            return
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        task = chat_task_runtime.get_owned(task_id, user_id=owner)
        if task is None or task.get('_parentTaskId') or task.get('_transientRuntime'):
            return
        if _command_receipt_pending(task, store, channel):
            _enqueue(store, owner, channel, conv_id, turn_id, 'router_receipt',
                     _labels()['receipt']['started'], f'{turn_id}:started')
        _publish_progress(task, store, channel, conv_id, turn_id, payload)
        if payload.get('type') != 'tool_complete' or payload.get('toolName') == 'update_task_progress':
            _publish_segments(task, store, channel, conv_id, turn_id)
    except Exception:
        logger.warning('[Channels] router progress observer failed task=%s', task_id, exc_info=True)


def _notice_recovery_attempt(owner: int, conv_id: str, turn_id: str, attempt_id: str) -> None:
    from lib.conversations.restart_resume import resume_failed_notice_turn
    try:
        result = resume_failed_notice_turn(owner, conv_id, turn_id)
    except Exception:
        logger.warning('[Channels] notice recovery failed turn=%s', turn_id, exc_info=True)
        result = {'outcome': 'not_resumed', 'reason': 'resume command failed'}
    if result.get('outcome') != 'resumed':
        logger.info('[Channels] notice not resumed turn=%s: %s', turn_id, result.get('reason'))
    with _NOTICE_RECOVERY_LOCK:
        _NOTICE_RECOVERY_PENDING[(owner, conv_id, turn_id, attempt_id)] = result


def _schedule_notice_recovery(owner: int, conv_id: str, turn_id: str, attempt_id: str) -> dict:
    global _NOTICE_RECOVERY_WORKER
    entry = (owner, conv_id, turn_id, attempt_id)
    with _NOTICE_RECOVERY_LOCK:
        if (known := _NOTICE_RECOVERY_PENDING.get(entry, ...)) is not ...:
            return known
        _NOTICE_RECOVERY_PENDING[entry], worker = None, _NOTICE_RECOVERY_WORKER
    if worker is None or not worker.is_alive():
        _notice_recovery_attempt(owner, conv_id, turn_id, attempt_id)
    else:
        worker = threading.Thread(target=_notice_recovery_attempt, args=entry, name='notice-review-recovery', daemon=True)
        with _NOTICE_RECOVERY_LOCK:
            _NOTICE_RECOVERY_WORKER = worker
        worker.start()
    with _NOTICE_RECOVERY_LOCK:
        return _NOTICE_RECOVERY_PENDING.get(entry) or {}


def flush_notice_recovery_for_test() -> None:
    with _NOTICE_RECOVERY_LOCK:
        worker = _NOTICE_RECOVERY_WORKER
    if worker is not None and worker.is_alive():
        worker.join(timeout=30)


def _notify_notice_failure(task: dict[str, Any], owner: int, conv_id: str, turn_id: str,
                           outcome: str, empty_stop: bool, store) -> None:
    from lib.channels.delivery import is_global_router
    from lib.turn_initiation import is_nonhuman_notice_turn
    from lib.turn_lifecycle import get_turn
    if outcome not in {'error', 'interrupted'} or not is_global_router(owner, conv_id):
        return
    output = get_turn(conv_id, turn_id, user_id=owner)
    source = (get_turn(conv_id, output['parentTurnId'], user_id=owner)
              if isinstance(output, dict) and output.get('actor') == 'assistant'
              and output.get('conversationId') == conv_id and output.get('turnId') == turn_id
              and output.get('parentTurnId') else None)
    if source is None or not is_nonhuman_notice_turn(source):
        logger.warning('[Channels] cannot verify failed notice Turn %s; no automatic message', turn_id)
        return
    recovering = False
    if empty_stop:
        from lib.conversations.restart_resume import failed_notice_resume_option
        option, _ = failed_notice_resume_option({
            **output, '_noticeSourceTurn': source,
            'settlement': {**(output.get('settlement') or {}), 'error': task.get('error'),
                           'resumeOptions': (output.get('settlement') or {}).get('resumeOptions')},
        })
        if option is not None:
            recovering = _schedule_notice_recovery(int(owner), conv_id, turn_id, str(task.get('_attemptId') or '')).get('outcome') == 'resumed'
    name = _rust('channels.autoreply.notice_failure_plan', {'source': source, 'stage': 'channel_name'})['channel']
    plan = _rust('channels.autoreply.notice_failure_plan', {
        'source': source, 'command_chat': str((store.account(name) or {}).get('commandChat') or ''),
        'task': {'_executionLimitReason': task.get('_executionLimitReason'),
                 '_invocationStopReason': task.get('_invocationStopReason'),
                 'error': task.get('error') if isinstance(task.get('error'), dict) else None},
        'outcome': outcome, 'recovering': recovering,
    })
    if plan['enqueue']:
        _enqueue(store, owner, {'channel': plan['channel'], 'thread': plan['command_chat'], 'eventIds': []},
                 conv_id, turn_id, 'router_status', plan['text'], f'{turn_id}:notice-review:{outcome}',
                 reply_to=plan['reply_to'])


def on_task_terminal(task: dict[str, Any]) -> None:
    if task.get('_parentTaskId') or task.get('_transientRuntime'):
        return
    owner = task.get('_userId')
    conv_id = str(task.get('convId') or '')
    turn_id = str(task.get('_turnId') or (task.get('config') or {}).get('_turnId') or '')
    if not owner or not conv_id or not turn_id:
        return
    from lib.channels.store import ChannelStore
    store = ChannelStore(int(owner))
    if not _command_chat_enabled(store):
        return
    from lib.turn_verdict import derive_turn_verdict, task_terminal_evidence
    verdict = derive_turn_verdict(task_terminal_evidence(task))
    term = _rust('channels.autoreply.classify_terminal', {
        'cause': verdict.cause, 'status': verdict.status.value,
        'exec_limit': task.get('_executionLimitReason'),
        'error': task.get('error') if isinstance(task.get('error'), dict) else None,
    })
    outcome = term['outcome']
    try:
        channel = _channel(store, int(owner), conv_id, turn_id)
    except Exception:
        channel = None
        logger.warning('[Channels] terminal origin unavailable turn=%s', turn_id, exc_info=True)
    if channel is None:
        _notify_notice_failure(task, int(owner), conv_id, turn_id, outcome, term['empty_stop'], store)
        return
    from lib.tasks_pkg.stream_handler._router_silence import silent_turn_declared
    if outcome == 'done' and silent_turn_declared(task):
        return
    if outcome == 'done':
        from lib.channels.model import CHANNEL_TRAITS, ThreadKey
        from lib.tasks_pkg.stream_handler._intent_stall import strip_end_turn_marker, strip_silent_turn_marker
        text = strip_silent_turn_marker(strip_end_turn_marker(str(task.get('content') or '')))
        files: list[dict[str, Any]] = []
        try:
            platform = ThreadKey.parse(channel['thread']).channel
            if CHANNEL_TRAITS[platform].get('attachments'):
                from lib.channels.attachments import for_final_answer
                files, notes = for_final_answer(task, int(owner), conv_id, text, generic_file=platform == 'wechat')
                if notes:
                    text = text.rstrip() + '\n\n' + '\n'.join(f'（未附上：{n}）' for n in notes)
        except Exception:
            logger.warning('[Channels] final-answer attachments skipped conv=%s', conv_id, exc_info=True)
        _enqueue(store, int(owner), channel, conv_id, turn_id, 'router_reply', text, turn_id, attachments=files)
    _enqueue(store, int(owner), channel, conv_id, turn_id, 'router_status', term['label'], f'{turn_id}:terminal:{outcome}')


__all__ = ['acknowledge_command', 'install', 'on_task_event', 'on_task_terminal', 'reply_origin']

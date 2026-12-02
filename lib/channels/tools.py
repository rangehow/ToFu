"""Model-facing channel tools and their single authority boundary (C3, C5, C7, single-path Rust cutover)."""
from __future__ import annotations

import json
from typing import Any

from lib.channels import outbox, service
from lib.channels._rust_bridge import call as _rust
from lib.channels.model import CHANNELS, TOOL_NAMES, TOOLS, ChannelError, ThreadKey
from lib.channels.store import ChannelStore
from lib.log import get_logger

logger = get_logger(__name__)

CHANNEL_TOOLS = list(TOOLS)
CHANNEL_TOOL_NAMES = TOOL_NAMES
SUBSCRIBER_TOOLS = frozenset({'channel_read'})
HUMAN_TURN_TOOLS = frozenset({'channel_outbox_approve', 'channel_configure_thread', 'channel_subscribe',
                              'channel_unsubscribe'})
WRITE_TOOLS = frozenset({'channel_send', 'channel_configure_thread', 'channel_subscribe',
                         'channel_unsubscribe', 'channel_outbox_approve'})


def _is_project_router(owner: int, conversation_id: str, project_path: str) -> bool:
    if not project_path:
        return False
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.conversations.project_identity import normalize_project_path
    from lib.router.watchdog.binding import is_watchdog_location
    path = normalize_project_path(project_path)
    if not path or is_watchdog_location(owner, path):
        return False
    binding = ProjectCoordinationRepository(owner).read(path)
    return binding.get('availability') == 'available' and binding.get('conversationId') == conversation_id


def visible_tools(owner: int, conversation_id: str, project_path: str = '') -> list[dict[str, Any]]:
    if not owner or not conversation_id:
        return []
    try:
        store = ChannelStore(owner)
        if all(store.account(channel) is None for channel in CHANNELS):
            return []
        from lib.channels.delivery import is_global_router
        if is_global_router(owner, conversation_id):
            return list(CHANNEL_TOOLS)
        names = set(SUBSCRIBER_TOOLS) if store.subscribed_threads(conversation_id) else set()
        from lib.channels.assistant import command_chats
        if command_chats(store) and _is_project_router(owner, conversation_id, project_path):
            names.add('channel_send')
        return [tool for tool in CHANNEL_TOOLS if tool['function']['name'] in names]
    except Exception:
        logger.warning('[Channels] tool visibility lookup failed; hiding channel tools', exc_info=True)
    return []


def _identity(task: dict[str, Any]) -> tuple[int, str]:
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.tasks_pkg.manager import task_user_id
    if (is_child_invocation(task) or task.get('_parentTaskId') or task.get('_transientRuntime')
            or not task.get('convId')):
        raise ChannelError('forbidden', 'Channel tools run only in a durable top-level conversation')
    return int(task_user_id(task)), str(task['convId'])


def _require_human_turn(task: dict[str, Any], owner: int, conversation_id: str) -> None:
    from lib.channels.assistant import steered_records
    from lib.identity import PrincipalContext
    from lib.turn_initiation import require_human_turn, steered_input_turn
    from lib.turn_lifecycle import get_turn
    refused = ChannelError('human_turn_required',
                           'Only a genuine human request can decide outbox items, configure threads or '
                           'change subscriptions; channel events never authorize this')
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    if principal.kind != 'user' or principal.require_owner() != owner or task.get('_attended') is False:
        raise refused
    turn_id = task.get('_turnId') or (task.get('config') or {}).get('_turnId')
    output = get_turn(conversation_id, turn_id, user_id=owner) if turn_id else None
    if (not isinstance(output, dict) or output.get('conversationId') != conversation_id
            or output.get('turnId') != turn_id or output.get('actor') != 'assistant'):
        raise ChannelError('human_turn_required', 'The current Turn could not be verified')
    human = get_turn(conversation_id, output.get('parentTurnId'), user_id=owner) if output.get('parentTurnId') else None
    try:
        require_human_turn(human)
    except ValueError as error:
        raise refused from error
    if human.get('conversationId') != conversation_id:
        raise refused
    for record in steered_records(task, output):
        if record.get('deliveryState') == 'queued':
            continue
        try:
            require_human_turn(steered_input_turn(output, str(record.get('commandId') or '')), user_id=owner)
        except ValueError as error:
            raise ChannelError('human_turn_required',
                               'Input without a recorded human author (a channel event, report or '
                               'peer message) was merged into this Turn; ask the owner to repeat '
                               'the decision in a new message') from error


def _confine_review(name: str, args: dict[str, Any], authority, owner: int) -> None:
    from lib.channels.assistant import command_chats
    outbox_thread = None
    if name == 'channel_outbox' and args.get('item_id'):
        item, _ = ChannelStore(owner).outbox_item(str(args['item_id']))
        outbox_thread = item.thread if item is not None else None
    _rust('channels.tools.confine_review', {
        'name': name, 'args': args,
        'authority_threads': sorted(authority.threads),
        'command_chat_threads': list(command_chats(ChannelStore(owner)).values()),
        'outbox_item_thread': outbox_thread,
    })


def _require_owner_chat(task: dict[str, Any], owner: int, conversation_id: str, args: dict[str, Any]) -> None:
    from lib.channels.assistant import command_chats
    from lib.conversations.lead_attachments import lead_scope
    scope = lead_scope(task)
    if scope is None or scope['conversation_id'] != conversation_id:
        raise ChannelError('forbidden', 'Only a project lead sends to channels. Report the file\'s path and its '
                                        'project to your lead and ask it to send with channel_send; never send '
                                        'through a platform login of your own (it takes over Tofu\'s session)')
    thread, _ = _read_target({'thread': args.get('thread')}) if args.get('thread') else (None, None)
    if thread is None or str(thread) not in set(command_chats(ChannelStore(owner)).values()):
        raise ChannelError('owner_chat_only', 'A Project Router sends only to the owner\'s own command chat '
                                              '(its thread is the commandChat of channel_threads); messages '
                                              'to anyone else go through the Global Router, and need the '
                                              'owner where they always do')


def _audit_lead_send(owner: int, conversation_id: str, args: dict[str, Any], outcome: str, **fields) -> None:
    from lib.log import audit_log
    audit_log('lead_channel_send', user_id=owner, conversation_id=conversation_id,
              thread=str(args.get('thread') or ''), attachments=len(args.get('attachments') or ()),
              outcome=outcome, **fields)


def _authorize(name: str, args: dict[str, Any], task: dict[str, Any]):
    if name not in CHANNEL_TOOL_NAMES:
        raise ChannelError('unknown_tool', name)
    owner, conversation_id = _identity(task)
    from lib.channels.delivery import is_global_router
    router = is_global_router(owner, conversation_id)
    if not router:
        if name == 'channel_send':
            _require_owner_chat(task, owner, conversation_id, args)
            from lib.channels.assistant import turn_authority
            return owner, conversation_id, router, turn_authority(task, owner, conversation_id)
        if name not in SUBSCRIBER_TOOLS:
            raise ChannelError('forbidden', 'Channel tools are available only in the Global Router')
        thread, _ = _read_target(args)
        if thread is None or conversation_id not in ((ChannelStore(owner).thread(thread) or {}).get('subscribers') or []):
            raise ChannelError('forbidden', 'Subscribers may read only the threads they subscribe to')
        return owner, conversation_id, router, None
    from lib.channels.assistant import require_owner_named, turn_authority
    authority = turn_authority(task, owner, conversation_id)
    if name in HUMAN_TURN_TOOLS:
        _require_human_turn(task, owner, conversation_id)
    if authority.reviewing:
        _confine_review(name, args, authority, owner)
    if name == 'channel_outbox_approve':
        require_owner_named(authority, str(args.get('item_id') or ''))
    return owner, conversation_id, router, authority


def _event_view(record: dict[str, Any]) -> dict[str, Any]:
    return _rust('channels.tools.event_view', {'record': record})['view']


def _read_target(args: dict[str, Any]) -> tuple[ThreadKey | None, str | None]:
    res = _rust('channels.tools.read_target', {'args': args})
    th = res['thread']
    return (ThreadKey(th['channel'], th['kind'], th['external_id']) if th else None), res['external_id']


def _read(owner: int, args: dict[str, Any]) -> dict[str, Any]:
    store = ChannelStore(owner)
    thread, external_id = _read_target(args)
    if external_id is not None:
        record = store.event(thread, external_id)
        if record is None:
            raise ChannelError('not_found', 'Event is not stored (ignored threads and dropped '
                                            'messages keep no events)')
        return {'event': _event_view(record)}
    if thread is None:
        raise ChannelError('invalid_arguments', 'Provide thread or event_id')
    events, following = store.event_page(thread, before=str(args.get('before') or ''))
    return {'thread': service.thread_view(store.thread(thread) or {'key': str(thread)},
                                          store.account(thread.channel)),
            'events': [_event_view(record) for record in events], 'next_before': following}


def execute(name: str, args: dict[str, Any], task: dict[str, Any]) -> dict[str, Any]:
    args = args or {}
    if name != 'channel_send':
        return _execute(name, args, task)
    owner, conversation_id = _identity(task)
    from lib.channels.delivery import is_global_router
    if is_global_router(owner, conversation_id):
        return _execute(name, args, task)
    try:
        result = _execute(name, args, task)
    except ChannelError as error:
        _audit_lead_send(owner, conversation_id, args, 'refused', code=error.code, reason=str(error)[:500])
        raise
    _audit_lead_send(owner, conversation_id, args, 'accepted', item_id=(result.get('item') or {}).get('id'))
    return result


def _wechat_status_note(item: dict[str, Any]) -> str:
    return _rust('channels.tools.wechat_status_note', {'item': item})['note']


def _execute(name: str, args: dict[str, Any], task: dict[str, Any]) -> dict[str, Any]:
    owner, conversation_id, _, authority = _authorize(name, args, task)
    turn_id = str(task.get('_turnId') or (task.get('config') or {}).get('_turnId') or '')
    if name == 'channel_threads':
        page = service.thread_page(owner, cursor=str(args.get('cursor') or ''), mode=args.get('mode'),
                                   channel=args.get('channel') or None)
        return {'threads': page['items'], 'next_cursor': page['nextCursor']}
    if name == 'channel_read':
        return _read(owner, args)
    if name == 'channel_send':
        files, channel = [], ThreadKey.parse(args.get('thread')).channel
        from lib.channels.model import BOT_CHANNELS
        if args.get('attachments') is not None:
            from lib.channels import attachments
            files = attachments.from_tool(task, owner, conversation_id, args['attachments'],
                                          carried=channel == 'dx', generic_file=channel == 'wechat')
        item = outbox.enqueue(
            owner, args.get('thread'), args.get('text'), idempotency_key=args.get('idempotency_key'),
            reply_to=args.get('reply_to'), attachments=files,
            origin={'kind': 'tool', 'conversationId': conversation_id, 'turnId': turn_id},
            authority=authority.kind, review=authority.events if authority.reviewing else None,
            needs_approval=args.get('needs_approval') is True, require_hosted=channel in BOT_CHANNELS)
        result = {'item': service.outbox_item_view(owner, item.id),
                  'note': 'queued/draft is not proof of delivery; read channel_outbox for the outcome'}
        if channel == 'wechat':
            result['note'] = _wechat_status_note(result['item'])
        if files and channel == 'dx':
            from lib.channels.renditions import preview_plan
            result['previews'] = preview_plan(files)
        return result
    if name == 'channel_configure_thread':
        if 'mode' not in args and 'reply_policy' not in args:
            raise ChannelError('invalid_arguments', 'Provide mode and/or reply_policy')
        kwargs = {k: args[k] for k in ('mode', 'reply_policy') if k in args}
        return {'thread': service.configure_thread(owner, args.get('thread'), **kwargs)}
    if name == 'channel_subscribe':
        return {'thread': service.subscribe(owner, args.get('thread'), args.get('conversation_id'))}
    if name == 'channel_unsubscribe':
        return {'thread': service.unsubscribe(owner, args.get('thread'), args.get('conversation_id'))}
    if name == 'channel_outbox':
        if args.get('item_id'):
            item = service.outbox_item_view(owner, args['item_id'])
            return {'item': item, **({'note': _wechat_status_note(item)}
                                    if item['thread'].startswith('wechat:') else {})}
        items = service.outbox_page(owner, thread=args.get('thread'))['items']
        if authority is not None and authority.reviewing:
            from lib.channels.assistant import command_chats
            allowed = authority.threads | set(command_chats(ChannelStore(owner)).values())
            items = [item for item in items if item['thread'] in allowed]
        return {'items': items}
    if name == 'channel_outbox_approve':
        return {'item': service.decide_outbox(owner, args.get('item_id'), args.get('decision'),
                                              by='owner_message', turn_id=turn_id)}
    raise ChannelError('unknown_tool', name)


def execute_json(name: str, args: dict[str, Any], task: dict[str, Any]) -> str:
    from lib.conversations.coordinator_tools import failed_result
    from lib.storage.errors import StorageError
    try:
        return json.dumps(execute(name, args, task), ensure_ascii=False)
    except ChannelError as error:
        return failed_result({'error': str(error), 'code': error.code, 'executed': False})
    except StorageError as error:
        return failed_result({'error': 'Channel storage is unavailable; retry with the same arguments',
                              'code': getattr(error, 'code', 'storage_error'), 'executed': False})


__all__ = ['CHANNEL_TOOLS', 'CHANNEL_TOOL_NAMES', 'HUMAN_TURN_TOOLS', 'SUBSCRIBER_TOOLS',
           'WRITE_TOOLS', 'execute', 'execute_json', 'visible_tools']

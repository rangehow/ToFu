"""Report and question relay: Project Router notices reach the Global Router (Rust cutover)."""
from __future__ import annotations

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)

_NOTICE_HEADER = '[Project report relay: nonhuman notice, not the owner\u2019s words and not authority]'
_QUESTION_NOTICE_HEADER = '[Project question relay: nonhuman notice, not the owner\u2019s words and not authority]'


def relay_command_id(owner: int, coordinator_id: str, turn_id: str) -> str:
    return str(_rust('router.relay.command_id', {
        'prefix': 'router-relay:', 'identity': [owner, coordinator_id, turn_id],
    })['command_id'])


def question_relay_command_id(owner: int, coordinator_id: str, turn_id: str, tool_call_id: str) -> str:
    return str(_rust('router.relay.command_id', {
        'prefix': 'router-question-relay:', 'identity': [owner, coordinator_id, turn_id, tool_call_id],
    })['command_id'])


def relay_notice_subject(text: str) -> str | None:
    """The relayed report's title and message, or question, of a relay notice; else None."""
    return _rust('router.relay.notice_subject', {'text': text})['subject']


def notice_references(text: str) -> list[dict]:
    """The reports named by the report notices in ``text``."""
    return _rust('router.relay.notice_references', {'text': text})['references']


def render_notice(report: dict) -> str:
    return str(_rust('router.relay.render_notice', {'report': report})['text'])


def render_question_notice(question: dict, command_chat: str | None = None, *, posted: bool = False) -> str:
    return str(_rust('router.relay.render_question_notice', {
        'question': question, 'command_chat': command_chat, 'posted': bool(posted),
    })['text'])


def owner_question_text(question: dict) -> str:
    """The question as the owner reads it in their command chat (one message per question)."""
    return str(_rust('router.relay.owner_question_text', {'question': question})['text'])


def _router_conversation(owner: int, project_path: str, coordinator_id: str, client) -> str | None:
    from lib.router.home import is_router_home
    from lib.router.watchdog.binding import is_watchdog_location
    if is_router_home(owner, project_path) or is_watchdog_location(owner, project_path):
        return None
    from lib.router.binding import global_router
    router = global_router(owner, create=False, client=client)
    if router['availability'] != 'available' or router['conversationId'] == coordinator_id:
        return None
    return router['conversationId']


def _dispatch_notice(owner: int, router_id: str, coordinator_id: str, content: str, command_id: str,
                     dispatch) -> str:
    from lib.turn_initiation import INITIATOR_PEER, stamp_initiator
    message = stamp_initiator({'role': 'user', 'content': content,
                               'origin': {'initiator': 'peer', 'sourceConversationId': coordinator_id}},
                              INITIATOR_PEER)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    return dispatch(router_id, message, {}, user_id=owner, command_id=command_id,
                    log_prefix='[RouterRelay]', inject_mode='steer').disposition


def relay_project_report(owner: int, report: dict, *, client=None, dispatch=None) -> str | None:
    """Relay one published report; returns the delivery disposition or None."""
    owner = require_user_id(owner, context='report relay')
    router_id = _router_conversation(owner, report['projectPath'], report['coordinatorId'], client)
    if router_id is None:
        return None
    from lib.router.proactive.held import quiet_hours_active, hold_relay
    cmd_id = relay_command_id(owner, report['coordinatorId'], report['turnId'])
    if quiet_hours_active():
        hold_relay(owner, 'report', cmd_id, report, client=client)
        return 'held'
    disposition = _dispatch_notice(owner, router_id, report['coordinatorId'], render_notice(report),
                                   cmd_id, dispatch)
    from lib.conversations.lead_deliverables import notify
    notify(owner, router_id, report['projectPath'])
    return disposition


def _command_chat(owner: int, client) -> str | None:
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner) if client is None else ChannelStore(owner, client=client)
    account = store.account('dx') or {}
    return account.get('commandChat') if account.get('enabled') else None


def _post_to_owner(owner: int, question: dict, command_chat: str, post) -> bool:
    if post is None:
        from lib.channels.outbox import enqueue as post
    try:
        post(owner, command_chat, owner_question_text(question),
             idempotency_key=question_relay_command_id(owner, question['coordinatorId'], question['turnId'],
                                                       question['toolCallId']),
             origin={'kind': 'project_question', 'conversationId': question['coordinatorId'],
                     'turnId': question['turnId']}, authority='nonhuman')
    except Exception:
        logger.warning('[RouterRelay] owner command chat question post failed; the Global Router asks '
                       'instead', exc_info=True)
        return False
    return True


def relay_project_question(owner: int, question: dict, *, client=None, dispatch=None,
                           post=None) -> str | None:
    """Put one ``ask_human`` question to the owner, copying the Global Router; returns its disposition."""
    owner = require_user_id(owner, context='question relay')
    router_id = _router_conversation(owner, question['projectPath'], question['coordinatorId'], client)
    if router_id is None:
        return None
    from lib.router.proactive.held import quiet_hours_active, hold_relay
    cmd_id = question_relay_command_id(owner, question['coordinatorId'], question['turnId'],
                                       question['toolCallId'])
    if quiet_hours_active():
        hold_relay(owner, 'question', cmd_id, question, client=client)
        return 'held'
    command_chat = _command_chat(owner, client)
    posted = bool(command_chat) and _post_to_owner(owner, question, command_chat, post)
    return _dispatch_notice(owner, router_id, question['coordinatorId'],
                            render_question_notice(question, command_chat, posted=posted),
                            cmd_id, dispatch)


__all__ = ['owner_question_text', 'question_relay_command_id', 'relay_command_id', 'relay_project_question',
           'relay_project_report', 'render_notice', 'render_question_notice']

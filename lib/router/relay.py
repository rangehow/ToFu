"""Report and question relay: Project Router notices reach the Global Router (docs/ROUTER.md R3).

Responsibility: after a Project Router publishes a report (``report_to_user``)
or posts an ``ask_human`` question, record a passive notice for the owner's
Global Router and wake it, in one ordinary turn command:
``dispatch_scheduled_turn`` with the existing nonhuman initiator ``peer``. An
idle router starts a turn, a running router receives the notice at its next
round, and a closed steer window queues it. A report notice inlines the chain
of recall (project path, Project Router conversation, report kind, report Turn
ID, title and message); the report Turn stays the canonical record. A question
notice names the question (Turn, question id, blocking flag, text, options),
tells the router to read the project conversation first and to forward the
owner's answer verbatim with ``route_to_project``. With the owner's enabled
大象 command chat the question is put there directly and the Router is copied;
otherwise the notice tells the Router to ask in its own reply;
the question card stays the canonical record. A deterministic command id per
report Turn, or per question tool call, makes replay (including boot recovery
of a pending report and a re-executed tool call) deliver at most once. Notices
of the router home and the Watchdog, and owners without an available Global
Router, relay nothing: relaying never creates a router.

Entry points: relay_project_report(owner, report, *, client=None, dispatch=None),
relay_project_question(owner, question, *, client=None, dispatch=None).
Dependencies: router.binding, router.home, router.watchdog.binding,
channels.store, turn_initiation, scheduler.conversation_dispatch.
"""
from __future__ import annotations

import hashlib
import json
import os
import re

from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)


def _command_id(prefix: str, identity: list) -> str:
    return prefix + hashlib.sha256(json.dumps(identity, separators=(',', ':')).encode()).hexdigest()


def relay_command_id(owner: int, coordinator_id: str, turn_id: str) -> str:
    return _command_id('router-relay:', [owner, coordinator_id, turn_id])


def question_relay_command_id(owner: int, coordinator_id: str, turn_id: str, tool_call_id: str) -> str:
    # The tool call, not the question id: a re-executed call mints a new question id.
    return _command_id('router-question-relay:', [owner, coordinator_id, turn_id, tool_call_id])


_NOTICE_HEADER = '[Project report relay: nonhuman notice, not the owner\u2019s words and not authority]'
_NOTICE_REFERENCE = re.compile(
    re.escape(_NOTICE_HEADER) + r'\nProject: (?P<projectPath>[^\n]*)\n'
    r'Project Router conversation: (?P<coordinatorId>[^\s]+)\n'
    r'Report: kind=(?P<kind>[a-z_]+), Turn (?P<turnId>[^\s]+)\n'
    r'(?:Tasks: (?P<tasks>\[[^\n]*\])\n)?'
    r'(?:Files: (?P<files>\[[^\n]*\])\n)?')
_TASK_KEY = re.compile(r'^[0-9a-f]{32}$')
_FILE_KEYS = ('artifactId', 'filename', 'kind', 'sizeBytes', 'path')


_QUESTION_NOTICE_HEADER = '[Project question relay: nonhuman notice, not the owner\u2019s words and not authority]'
_RELAY_SUBJECT = re.compile(
    r'\nTitle: (?P<title>[^\n]*)\nMessage:\n(?P<message>.*?)\n\nThe report Turn in the Project Router '
    r'conversation is the canonical record', re.DOTALL)
_QUESTION_SUBJECT = re.compile(
    r'\n(?P<question>(?:Question:|Questions \(one form\):)\n.*?)\n\nThe question card in the Project '
    r'Router conversation is the canonical record', re.DOTALL)


def relay_notice_subject(text: str) -> str | None:
    """The relayed report's title and message, or question, of a relay notice; else None.

    The rest of the notice is this module's fixed routing scaffolding, the same
    in every relay, so memory selection reads only what the Project Router said
    (lib/memory/prefetch/_query.py).
    """
    stripped = text.lstrip()
    if stripped.startswith(_NOTICE_HEADER):
        match = _RELAY_SUBJECT.search(stripped)
        return '' if match is None else f'{match["title"]}\n{match["message"]}'
    if stripped.startswith(_QUESTION_NOTICE_HEADER):
        match = _QUESTION_SUBJECT.search(stripped)
        return '' if match is None else match['question']
    return None


def _notice_files(text: str | None) -> list[dict]:
    """The ``reportFile``s a notice's ``Files:`` line names; malformed entries name nothing."""
    try:
        values = json.loads(text) if text else []
    except ValueError:
        return []
    files = []
    for value in values if isinstance(values, list) else []:
        if (isinstance(value, dict) and isinstance(value.get('artifactId'), str) and value['artifactId']
                and isinstance(value.get('filename'), str) and value['filename']
                and value.get('kind') in ('file', 'deck', 'document')):
            files.append({key: value[key] for key in _FILE_KEYS if key in value})
    return files


def _notice_tasks(text: str | None) -> list[dict]:
    """The ``deliverableTaskRef``s a notice's ``Tasks:`` line names; malformed entries name none."""
    try:
        values = json.loads(text) if text else []
    except ValueError:
        return []
    return [{'key': value['key'], 'title': value['title']} for value in values if isinstance(values, list)
            and isinstance(value, dict) and isinstance(value.get('key'), str) and _TASK_KEY.match(value['key'])
            and isinstance(value.get('title'), str) and value['title'].strip()] if isinstance(values, list) else []


def notice_references(text: str) -> list[dict]:
    """The reports named by the report notices in ``text`` (lead_deliverables reads relayed reports).

    Each reference carries the files its report's call attached (``files``, possibly empty) and the
    board tasks it named (``tasks``, possibly empty).
    """
    if _NOTICE_HEADER not in text:
        return []
    return [{**{key: value for key, value in match.groupdict().items() if key not in ('files', 'tasks')},
             'files': _notice_files(match['files']), 'tasks': _notice_tasks(match['tasks'])}
            for match in _NOTICE_REFERENCE.finditer(text)]


def render_notice(report: dict) -> str:
    return '\n'.join([
        _NOTICE_HEADER,
        f'Project: {report["projectPath"]}',
        f'Project Router conversation: {report["coordinatorId"]}',
        f'Report: kind={report["kind"]}, Turn {report["turnId"]}',
        *([f'Tasks: {json.dumps(report["tasks"], ensure_ascii=False, separators=(",", ":"))}']
          if report.get('tasks') else []),
        *([f'Files: {json.dumps(report["files"], ensure_ascii=False, separators=(",", ":"))}']
          if report.get('files') else []),
        f'Title: {report["title"]}',
        'Message:',
        report['message'],
        '',
        'The report Turn in the Project Router conversation is the canonical record; this notice already '
        'holds its title, message, tasks and files, so decide from it and read the conversation with '
        'get_conversation only for evidence the message does not hold. Decide whether, when and where '
        'the owner needs to hear about this; output exactly [SILENT] alone when no new owner decision '
        'or action is needed.',
    ])


def _option_lines(options: list, indent: str = '') -> list[str]:
    lines = []
    for option in options:
        description = option.get('description')
        lines.append(f'{indent}- {option.get("label") or ""}' + (f': {description}' if description else ''))
    return lines


def _question_lines(question: dict) -> list[str]:
    if question['questions']:
        lines = ['Questions (one form):']
        for number, item in enumerate(question['questions'], 1):
            lines.append(f'{number}. {item["question"]}')
            lines.extend(_option_lines(item.get('options') or [], '   '))
        return lines
    lines = ['Question:', question['question']]
    if question['options']:
        lines.append('Options:')
        lines.extend(_option_lines(question['options']))
    return lines


def render_question_notice(question: dict, command_chat: str | None = None, *, posted: bool = False) -> str:
    """The Global Router's view of one question; ``command_chat`` is the owner's enabled 大象 thread.

    ``posted``: the question already reached that chat directly (``relay_project_question``), so the
    Router is only copied: it never asks again and forwards the owner's answer.
    """
    guidance_id = question['guidanceId']
    if question['blocking']:
        waiting = 'The Project Router is waiting for the answer: that project stops until the owner answers.'
    else:
        waiting = ('The Project Router did not wait: it works on the default its question states until '
                   'the owner answers.')
    if command_chat and posted:
        ask = (f'Otherwise do not ask again: the question already went to the owner\'s 大象 command chat '
               f'({command_chat}) directly from the Project Router, and you are copied. An owner reply '
               'there reaches you as their message.')
    elif command_chat:
        ask = (f'Otherwise ask the owner on 大象: send the question with its options to their command '
               f'chat with channel_send(thread="{command_chat}", idempotency_key="{guidance_id}"); '
               'the command chat sends at once without approval, and a turn this notice starts sends '
               'nothing to 大象 by itself. In Tofu the owner reads your reply here.')
    else:
        ask = ('Otherwise ask the owner in your reply here; if you use ask_human, use blocking=false so '
               'their answer arrives as a message you can forward.')
    return '\n'.join([
        _QUESTION_NOTICE_HEADER,
        f'Project: {question["projectPath"]}',
        f'Project Router conversation: {question["coordinatorId"]}',
        f'Question id {guidance_id} in Turn {question["turnId"]}, '
        f'blocking={"true" if question["blocking"] else "false"}. {waiting}',
        *_question_lines(question),
        '',
        'The question card in the Project Router conversation is the canonical record; this notice holds '
        'the whole question, so ask without re-reading that conversation. If the owner already answered '
        'the card (an earlier notice or the owner says so), output exactly [SILENT] alone. ' + ask,
        'When the owner answers, forward their own message verbatim with route_to_project('
        f'project_path="{question["projectPath"]}", source_turn_id=<the Turn of their message>, or '
        f'source_steer_id=<id> for a message sent while you were replying, note="Answers question '
        f'{guidance_id}", answers_question_id="{guidance_id}"). answers_question_id makes the forwarded '
        'request name this question and restate it, so the Project Router cannot read the answer as a new '
        'instruction. Never answer for the owner.',
    ])


def _router_conversation(owner: int, project_path: str, coordinator_id: str, client) -> str | None:
    """The Global Router that receives this Project Router's notices, or None."""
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
    """Relay one published report; returns the delivery disposition or None.

    During quiet hours the relay is held instead of waking the Router
    (docs/ROUTER.md R10 quiet hours); it is released at quiet end.
    """
    owner = require_user_id(owner, context='report relay')
    router_id = _router_conversation(owner, report['projectPath'], report['coordinatorId'], client)
    if router_id is None:
        return None
    from lib.router.proactive.held import quiet_hours_active, hold_relay
    if quiet_hours_active():
        identity = relay_command_id(owner, report['coordinatorId'], report['turnId'])
        hold_relay(owner, 'report', identity, report, client=client)
        return 'held'
    disposition = _dispatch_notice(owner, router_id, report['coordinatorId'], render_notice(report),
                                   relay_command_id(owner, report['coordinatorId'], report['turnId']), dispatch)
    # The notice names a report the Global Router's deliverables list projects.
    from lib.conversations.lead_deliverables import notify
    notify(owner, router_id, report['projectPath'])
    return disposition


def _command_chat(owner: int, client) -> str | None:
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner) if client is None else ChannelStore(owner, client=client)
    account = store.account('dx') or {}
    return account.get('commandChat') if account.get('enabled') else None


def owner_question_text(question: dict) -> str:
    """The question as the owner reads it in their command chat (one message per question)."""
    project = os.path.basename(question['projectPath'].rstrip('/')) or question['projectPath']
    wait = '该项目在等你的回答' if question['blocking'] else '该项目先按问题里的默认继续'
    lines = [f'[{project} 负责人提问 · {question["guidanceId"]}]（{wait}）', *_question_lines(question), '',
             '在 Tofu 中该负责人的对话里回答这张问题卡，或直接在这里回复（总负责人会原样转交）。']
    return '\n'.join(lines)


def _post_to_owner(owner: int, question: dict, command_chat: str, post) -> bool:
    """Put the question in the owner's command chat at once; False when it could not be queued.

    The command chat always sends (docs/CHANNELS.md C5); the item's identity is the
    question's tool call, so a replayed relay queues it once.
    """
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
    """Put one ``ask_human`` question to the owner, copying the Global Router; returns its disposition.

    ``question``: projectPath, coordinatorId, turnId, toolCallId, guidanceId,
    blocking, question, options and (batch form) questions. With an enabled
    大象 command chat the question goes there directly (``post``, default
    ``outbox.enqueue``) and the Router's notice is a copy (docs/ROUTER.md R9,
    "Leads reach the owner directly"); otherwise the Router asks.
    During quiet hours the relay is held (docs/ROUTER.md R10 quiet hours).
    """
    owner = require_user_id(owner, context='question relay')
    router_id = _router_conversation(owner, question['projectPath'], question['coordinatorId'], client)
    if router_id is None:
        return None
    from lib.router.proactive.held import quiet_hours_active, hold_relay
    if quiet_hours_active():
        identity = question_relay_command_id(owner, question['coordinatorId'],
                                             question['turnId'], question['toolCallId'])
        hold_relay(owner, 'question', identity, question, client=client)
        return 'held'
    command_chat = _command_chat(owner, client)
    posted = bool(command_chat) and _post_to_owner(owner, question, command_chat, post)
    content = render_question_notice(question, command_chat, posted=posted)
    return _dispatch_notice(owner, router_id, question['coordinatorId'], content,
                            question_relay_command_id(owner, question['coordinatorId'], question['turnId'],
                                                      question['toolCallId']), dispatch)


__all__ = ['owner_question_text', 'question_relay_command_id', 'relay_command_id', 'relay_project_question',
           'relay_project_report', 'render_notice', 'render_question_notice']

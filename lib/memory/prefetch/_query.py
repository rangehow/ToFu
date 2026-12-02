"""Plain-text query helpers shared by memory selection and profile learning (Rust-backed)."""
from __future__ import annotations

from lib.memory import _rust_bridge as _rb
from lib.memory.prefetch._config import _MAX_QUERY_CHARS, PREFETCH_RECENT_TURNS_K


def _is_authored_turn(msg: dict) -> bool:
    from lib.tasks_pkg.message_semantics import is_request_message
    return (is_request_message(msg)
            and msg.get('carrier') not in ('tail_context', 'system_context'))


def _msg_plain_text(msg: dict) -> str:
    """Return a message's user-visible text, stripping tool/image/context/reminder blocks."""
    payload = {k: msg[k] for k in ('_authoredUserText', 'content') if k in msg}
    return _rb.call('prefetch', {'action': 'msg_plain_text', 'msg': payload})


def _selection_text(text: str) -> str:
    """The words of a delegated or forwarded input that select memories."""
    from lib.conversations.coordinator_commitments import due_notice_subject
    from lib.conversations.coordinator_continuation import continuation_context_subject
    from lib.project_dispatch.continuation import continuation_brief_subject
    from lib.project_dispatch.delegation import follow_up_instruction, worker_input_brief
    from lib.router.forwarding import strip_router_evidence
    from lib.router.relay import relay_notice_subject
    from lib.scheduler.project_wake import wake_notice_subject
    from lib.turn_initiation import is_nonhuman_notice
    brief = worker_input_brief(text)
    if brief is not None:
        subject = continuation_brief_subject(brief)
        if subject is None:
            return brief
        context = continuation_context_subject(text)
        return '\n'.join(part for part in (subject, context) if part)
    instruction = follow_up_instruction(text)
    if instruction is not None:
        return instruction
    for notice_subject in (relay_notice_subject, wake_notice_subject, due_notice_subject):
        subject = notice_subject(text)
        if subject is not None:
            return subject
    if is_nonhuman_notice(text):
        return ''
    subject = continuation_brief_subject(text)
    if subject is None:
        return strip_router_evidence(text)
    return '\n'.join(part for part in (subject, continuation_context_subject(text)) if part)


def _extract_current_user_request(messages: list,
                                  cap: int = _MAX_QUERY_CHARS // 2) -> str:
    """Return ONLY the selection text of the last authored user message."""
    for msg in reversed(messages):
        if not isinstance(msg, dict) or not _is_authored_turn(msg):
            continue
        text = _selection_text(_msg_plain_text(msg)).strip()
        if not text:
            return ''
        return text[:cap] + '…' if len(text) > cap else text
    return ''


def _last_authored_provenance_blanked(messages: list) -> bool:
    """True when the latest authored user turn's provenance was blanked by a hook."""
    for msg in reversed(messages):
        if not isinstance(msg, dict) or not _is_authored_turn(msg):
            continue
        if '_authoredUserText' not in msg:
            return False
        return not str(msg.get('_authoredUserText') or '').strip()
    return False


def _build_recent_turns_text(messages: list, k: int = PREFETCH_RECENT_TURNS_K,
                             exclude_last_user: bool = False) -> str:
    """Collect up to K most recent user+assistant turns as compact plain text."""
    entries: list[list[str]] = []
    for msg in messages:
        if not isinstance(msg, dict):
            continue
        role = msg.get('role', '')
        if role not in ('user', 'assistant'):
            continue
        if role == 'user' and not _is_authored_turn(msg):
            continue
        entries.append([role, _msg_plain_text(msg)])
    return _rb.call('prefetch', {
        'action': 'build_recent_turns_text',
        'entries': entries,
        'k': int(k),
        'exclude_last_user': bool(exclude_last_user),
        'max_chars': _MAX_QUERY_CHARS,
    })

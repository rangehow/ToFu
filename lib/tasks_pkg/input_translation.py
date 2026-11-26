"""Translate an accepted human input at worker entry, before its first request.

The turn command persists the authored text and acknowledges immediately: a
slow translator must never hold the browser's send command (2026-11-26
`POST /turns` 40 s SLOW / send-deadline disconnects). The accepted attempt's
worker translates the input before ``run_task`` builds or dispatches any model
request, so the model-visible prefix is still stable and every later Turn reads
the translated projection.

A steer has no attempt entry of its own; its running Turn translates it at the
injection boundary (``lib.tasks_pkg.orchestrator._swarm_inbox``) through the
same send translator.

Failures are durable through the existing input-Turn verdict (``_translateDone``
/ ``_translateFailed``, projected as ``translation``): the model reads the
authored text and the owner sees the cause. No model request reads the input
before the verdict is settled.
"""

from __future__ import annotations

import re
from typing import Any, NamedTuple

from lib.log import get_logger

logger = get_logger(__name__)

# Mirrors the model-view composition in conv_message_builder._transform: the
# authored text has its notranslate tags stripped, quotes/references precede
# it and inline document blocks follow this separator.
_NOTRANSLATE_TAGS = re.compile(r'</?(?:notranslate|nt)>', re.IGNORECASE)
_DOCUMENT_SEPARATOR = '\n\n' + '═' * 50


class SettledInput(NamedTuple):
    """The accepted input Turn revision the worker's model view reflects."""

    turn_id: str | None
    projection_revision: int | None


_UNSETTLED = SettledInput(None, None)


def prepare_accepted_input(task: dict[str, Any]) -> None:
    """Translate the accepted human input, then bind the request account.

    Called at worker entry before ``run_task``. Translation failures stay
    fail-soft and are recorded on the input Turn; request-account binding
    failures still propagate into the worker lifecycle, as before.
    """
    config = task.get('config')
    if not isinstance(config, dict):
        return
    from lib.conversation_sync.dispatch_contract import (
        DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    )

    if not config.get(DEFERRED_INPUT_TRANSLATION_CONFIG_KEY):
        # Only an input this command built from the public send payload owes
        # translation; internal inputTurn projections keep their own policy.
        return
    settled = _UNSETTLED
    try:
        settled = translate_accepted_input(task, config)
    except Exception as exc:
        logger.warning(
            '[Task %s] accepted input translation unavailable: %s',
            task.get('id') or '?', exc, exc_info=True)

    from lib.project_dispatch.request_budget import bind_source_account

    bind_source_account(task, expected_input=settled)


def translate_accepted_input(
    task: dict[str, Any], config: dict[str, Any],
) -> SettledInput:
    """Translate the worker's input Turn and carry it into the model view.

    Returns the input Turn revision the model view now reflects, so the
    request account can pin exactly that revision.
    """
    conversation_id = str(task.get('convId') or '')
    target_turn_id = str(task.get('_turnId') or '')
    user_id = task.get('_userId')
    if not conversation_id or not target_turn_id or user_id in (None, ''):
        return _UNSETTLED

    from lib.turn_lifecycle import get_turn

    target = get_turn(conversation_id, target_turn_id, user_id=user_id) or {}
    input_turn_id = str(target.get('parentTurnId') or '')
    if not input_turn_id:
        return _UNSETTLED
    source = get_turn(conversation_id, input_turn_id, user_id=user_id) or {}
    projection = source.get('projection') or {}
    revision = source.get('projectionRevision')
    settled = SettledInput(input_turn_id, revision)
    if source.get('actor') != 'human':
        return settled

    text = projection.get('content')
    if not isinstance(text, str) or not text.strip():
        return settled

    from lib.translate.commit import (
        input_translation_verdict_recorded,
        record_input_translation_verdict,
    )

    if input_translation_verdict_recorded(projection):
        return settled

    from lib.chat.turn_builder import auto_translate_user

    translated, original, model, failure = auto_translate_user(
        text, config, user_id=user_id, conv_id=conversation_id)
    if original is None and failure is None:
        # Not an owed translation (already English): no verdict to record.
        return settled

    if original is not None:
        recorded = record_input_translation_verdict(
            conversation_id, input_turn_id,
            authored_text=text, translated_text=translated,
            model=model, user_id=user_id)
        recorded_projection = recorded.get('projection') or {}
        if (recorded_projection.get('originalContent') == text
                and isinstance(recorded_projection.get('content'), str)):
            _carry(task, input_turn_id, text, recorded_projection['content'])
        settled = SettledInput(
            input_turn_id, recorded.get('projectionRevision', revision))
    else:
        recorded = record_input_translation_verdict(
            conversation_id, input_turn_id,
            authored_text=text, failure_reason=failure, user_id=user_id)
        settled = SettledInput(
            input_turn_id, recorded.get('projectionRevision', revision))

    _rebind(task, settled)
    return settled


def translate_steer_items(task: dict[str, Any], items: list[dict[str, Any]]) -> None:
    """Translate human steers at the running Turn's injection boundary.

    The send command enqueued the authored text without waiting; the model
    must still read English. A failed translation keeps the authored text and
    stamps the existing send-failure verdict on the item so delivery remains
    visible instead of silent.
    """
    config = task.get('config')
    if not isinstance(config, dict) or not items:
        return
    from lib.tasks_pkg.manager import task_user_id

    user_id = task_user_id(task)
    conversation_id = str(task.get('convId') or '')
    if user_id in (None, ''):
        return

    from lib.chat.turn_builder import translate_input_projection
    from lib.conv_config import resolve_auto_translate
    from lib.conversation_sync.dispatch_contract import (
        DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    )

    for item in items:
        if not isinstance(item, dict):
            continue
        # A same-process steer carries the send command's config (including
        # the translation obligation); a cross-process committed steer has
        # only the executing Turn's config and the shared autoTranslate gate.
        own_config = item.get('config')
        item_config = ({**config, **own_config}
                       if isinstance(own_config, dict) else config)
        if not (item_config.get(DEFERRED_INPUT_TRANSLATION_CONFIG_KEY)
                or resolve_auto_translate(item_config)):
            continue
        text = item.get('value')
        projection = item.get('_user_msg')
        if not isinstance(projection, dict):
            if not isinstance(text, str) or not text.strip():
                continue
            projection = {'role': 'user', 'content': text}
        updated = translate_input_projection(
            projection, item_config, user_id=user_id, conv_id=conversation_id)
        translated = updated.get('content')
        if isinstance(translated, str) and translated.strip():
            item['value'] = translated
        item['_user_msg'] = updated
        if updated.get('_translateFailed'):
            item['_translateFailed'] = updated['_translateFailed']


def _rebind(task: dict[str, Any], settled: SettledInput) -> None:
    try:
        from lib.tasks_pkg.model_replay import rebind_history_proof

        rebind_history_proof(task, settled)
    except Exception as exc:
        logger.warning(
            '[Task %s] model-replay proof rebind unavailable: %s',
            task.get('id') or '?', exc, exc_info=True)


def _model_text(text: str) -> str:
    if '<notranslate>' in text or '<nt>' in text:
        return _NOTRANSLATE_TAGS.sub('', text)
    return text


def _authored_span(text: str, authored: str) -> tuple[int, int] | None:
    """Locate authored text after any quote/reference prefix, before documents."""
    cut = text.find(_DOCUMENT_SEPARATOR)
    end = len(text) if cut < 0 else cut
    start = end - len(authored)
    if (not authored or start < 0 or text[start:end] != authored
            or (start and not text[:start].endswith('\n\n'))):
        return None
    return start, end


def _rewrite(text: str, original: str, translated: str) -> str | None:
    # Checked first: every later request re-applies the substitution, and a
    # translation ending in its own source must not be substituted again.
    if _authored_span(text, translated) is not None:
        # The committed translation was already read into this model view.
        return text
    span = _authored_span(text, original)
    if span is None:
        return None
    return text[:span[0]] + translated + text[span[1]:]


def _rewrite_input(messages, input_turn_id, original, translated) -> str | None:
    """Rewrite the input Turn's model message; return its text for ``lastUserQuery``.

    The message is found by the Turn identity the model-view builder keeps on
    it, so steers and context carriers appended after it are never mistaken
    for the input.
    """
    message = next((item for item in reversed(messages or ())
                    if isinstance(item, dict) and item.get('role') == 'user'
                    and item.get('_turnId') == input_turn_id), None)
    content = None if message is None else message.get('content')
    if isinstance(content, str):
        replaced = _rewrite(content, original, translated)
        if replaced is None:
            return None
        message['content'] = replaced
        return replaced[:500]
    if isinstance(content, list):
        for block in reversed(content):
            if not isinstance(block, dict) or block.get('type') != 'text':
                continue
            replaced = _rewrite(str(block.get('text') or ''), original, translated)
            if replaced is not None:
                block['text'] = replaced
                return ' '.join(
                    str(item.get('text') or '') for item in content
                    if isinstance(item, dict) and item.get('type') == 'text')[:500]
    return None


def _carry(task: dict[str, Any], input_turn_id: str, original: str,
           translated: str) -> None:
    """Substitute the translation into the task's model view."""
    model_original = _model_text(original)
    model_translated = _model_text(translated)
    query = _rewrite_input(
        task.get('messages'), input_turn_id, model_original, model_translated)
    if query is None:
        logger.warning(
            '[Task %s] translated input not found in the model view; '
            'the model sees the authored text', task.get('id') or '?')
        return
    task['lastUserQuery'] = query


def model_view_carries(task: dict[str, Any], text: Any) -> bool:
    """Whether the latest user message of the model view holds ``text``."""
    if not isinstance(text, str) or not text:
        return False
    authored = _model_text(text)
    for message in reversed(task.get('messages') or []):
        if not isinstance(message, dict) or message.get('role') != 'user':
            continue
        content = message.get('content')
        if isinstance(content, str):
            return _authored_span(content, authored) is not None
        if isinstance(content, list):
            return any(
                isinstance(block, dict) and block.get('type') == 'text'
                and _authored_span(str(block.get('text') or ''), authored) is not None
                for block in content)
        return False
    return False


__all__ = [
    'SettledInput', 'model_view_carries', 'prepare_accepted_input',
    'translate_accepted_input', 'translate_steer_items',
]

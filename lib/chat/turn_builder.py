"""Chat turn-building helpers (pure logic Rust-backed)."""

import threading
import time
import uuid

from lib.chat.messages import resolve_conv_refs
from lib.error_envelope import BadRequest
from lib.llm.diagnostic_timing import current_timing, timed_stage, timing_stage
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.tool_results.tool_history_projection import build_tool_history_round
from lib.tool_results.tool_round_identity import tool_round_batches
from lib.tool_results.tool_round_replay import scan_replayable_tool_round_prefix
from lib.translate.observability import translation_operation

logger = get_logger(__name__)

_TRANSLATE_SEND_TIMEOUT = 45
_TRANSLATE_SEND_INNER_MARGIN_SECONDS = 5.0


def _call_chat_op(op: str, payload: dict):
    try:
        return _tail_call(op, payload, sanitize=True, strict=False)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


@timed_stage('language_detection')
def _should_translate_input(text, config):
    gate = _tail_call(
        'chat.should_translate_source_lang',
        {'source_lang': config.get('translateSourceLang')},
        sanitize=True,
        strict=False,
    )
    if gate['decided']:
        return bool(gate['should_translate'])
    from lib.lang_correct import llm_language_corrector, resolve_lang_correction_allowed
    from lib.text_lang import detect_language
    allow_llm = resolve_lang_correction_allowed(config)
    res = detect_language(
        text, allow_llm=allow_llm,
        llm_corrector=llm_language_corrector if allow_llm else None)
    return res.code != 'en'


def auto_translate_user(text, config, *, user_id, conv_id=None):
    from lib.conv_config import resolve_auto_translate
    if not resolve_auto_translate(config) or not text:
        return text, None, None, None
    existing = current_timing()
    with translation_operation('send', conversation_id=conv_id) as timing:
        with timing_stage('input_translation') as phase:
            result = _auto_translate_user_active(text, config, user_id=user_id, conv_id=conv_id)
            phase.annotate(translation_outcome=result[3] or ('completed' if result[1] else 'skipped'))
        if existing is None:
            timing.complete(result[3] or ('completed' if result[1] else 'skipped'))
        return result


def _auto_translate_user_active(text, config, *, user_id, conv_id=None):
    source_lang = (config.get('translateSourceLang') or '').strip()
    if not _should_translate_input(text, config):
        return text, None, None, None

    from concurrent.futures import TimeoutError as FutureTimeoutError
    from lib.translate.execution import cancel_attended_translation, submit_attended_translation

    started_at = time.monotonic()
    deadline_at = started_at + _TRANSLATE_SEND_TIMEOUT
    translate_abort = threading.Event()

    def _do_translate():
        from lib.translate import (
            _build_translate_prompt, _extract_notranslate_blocks,
            _reattach_notranslate_blocks, _strip_notranslate_tags, _translate_freetext,
        )
        system_prompt = _build_translate_prompt('English', source_lang)
        inner_text, nt_blocks = _extract_notranslate_blocks(text)
        if nt_blocks and not inner_text.strip():
            return _strip_notranslate_tags(text), {'model': 'skipped', '_dispatch': {'model': 'skipped'}}
        translate_target = inner_text if nt_blocks else text
        inner_budget = max(0.0, deadline_at - time.monotonic() - _TRANSLATE_SEND_INNER_MARGIN_SECONDS)
        translated, usage = _translate_freetext(
            translate_target, system_prompt, chunk_label=':send',
            source=source_lang, target='English',
            overall_deadline=inner_budget, abort_check=translate_abort.is_set,
        )
        if nt_blocks and translated:
            translated = _reattach_notranslate_blocks(translated, nt_blocks)
        return translated, usage

    job_id = f'send:{conv_id or "detached"}:{uuid.uuid4().hex}'
    future = None
    timed_out = False
    try:
        future = submit_attended_translation(job_id, owner_user_id=user_id, function=_do_translate)
        while True:
            remaining = deadline_at - time.monotonic()
            if remaining <= 0:
                timed_out = True
                break
            try:
                result, usage = future.result(timeout=remaining)
                break
            except FutureTimeoutError:
                if future.done():
                    raise
                timed_out = True
                break

        if timed_out:
            translate_abort.set()
            logger.warning(
                '[Send] Auto-translate timed out after %.1fs, sending original text (conv=%s, %d chars)',
                time.monotonic() - started_at, conv_id or '?', len(text))
            return text, None, None, 'timed_out'
        if result and result.strip():
            model = _tail_call('chat.extract_translate_model', {'usage': usage}, sanitize=True, strict=False)
            from lib.translate import _strip_notranslate_tags
            clean = _strip_notranslate_tags(result.strip()).strip()
            logger.info(
                '[Send] Auto-translated user message: %d→%d chars model=%s nt_stripped=%s',
                len(text), len(clean), model, clean != result.strip())
            return clean, text, model, None
    except Exception as exc:
        logger.warning('[Send] Auto-translate failed: %s', exc, exc_info=True)
    finally:
        translate_abort.set()
        if future is not None and not future.done():
            cancel_attended_translation(job_id)
    return text, None, None, 'failed'


def translate_user_text_to_english(text, config):
    from lib.conv_config import resolve_auto_translate
    if not resolve_auto_translate(config) or not text:
        return text, None, None, None
    source_lang = (config.get('translateSourceLang') or '').strip()
    if not _should_translate_input(text, config):
        return text, None, None, None

    from lib.translate import (
        _build_translate_prompt, _extract_notranslate_blocks,
        _reattach_notranslate_blocks, _strip_notranslate_tags, _translate_freetext,
    )
    system_prompt = _build_translate_prompt('English', source_lang)
    inner_text, nt_blocks = _extract_notranslate_blocks(text)
    if nt_blocks and not inner_text.strip():
        return _strip_notranslate_tags(text), None, None, None
    try:
        translated, usage = _translate_freetext(
            inner_text if nt_blocks else text, system_prompt, chunk_label=':api',
            source=source_lang, target='English')
    except Exception as exc:
        logger.warning('[API] input translate failed: %s', exc, exc_info=True)
        return text, None, None, 'failed'
    if not translated or not translated.strip():
        return text, None, None, 'failed'
    if nt_blocks:
        translated = _reattach_notranslate_blocks(translated, nt_blocks)
    return _strip_notranslate_tags(translated).strip(), text, usage, None


def _stamp_input_translation(user_msg, translated_text, original_text, translate_model, translate_fail):
    stamped = _tail_call(
        'chat.stamp_input_translation',
        {
            'user_msg': user_msg,
            'translated_text': translated_text,
            'original_text': original_text,
            'translate_model': translate_model,
            'translate_fail': translate_fail,
        },
        sanitize=True,
        strict=False,
    )
    user_msg.update(stamped)


def translate_input_projection(projection, config, *, user_id, conv_id=None):
    if not _tail_call('chat.needs_projection_translation', {'projection': projection}, sanitize=True, strict=False):
        return projection
    updated = dict(projection)
    _stamp_input_translation(updated, *auto_translate_user(
        projection['content'], config, user_id=user_id, conv_id=conv_id))
    return updated


def _sanitize_video_attachments(videos):
    return _call_chat_op('chat.sanitize_video_attachments', {'videos': videos})


def build_user_msg_from_payload(payload, config, *, user_id, conv_id=None, translate_input=True):
    text = payload.get('text', '')
    translation = None
    if translate_input:
        t_text, orig, model, fail = auto_translate_user(text, config, user_id=user_id, conv_id=conv_id)
        translation = {
            'translated_text': t_text, 'original_text': orig,
            'translate_model': model, 'translate_fail': fail,
        }
    attachments = None
    if payload.get('attachments'):
        from lib.media_attachments import resolve_client_refs
        attachments = resolve_client_refs(payload['attachments'], user_id=user_id)
    conv_ref_texts = payload.get('convRefTexts')
    if not conv_ref_texts and payload.get('convRefs'):
        conv_ref_texts = resolve_conv_refs(payload['convRefs'], user_id=user_id)
    return _call_chat_op(
        'chat.build_user_msg',
        {
            'payload': payload,
            'timestamp': int(time.time() * 1000),
            'attachments': attachments,
            'conv_ref_texts': conv_ref_texts,
            'translation': translation,
        },
    )


def scan_continue_checkpoint(assistant_msg):
    if not isinstance(assistant_msg, dict):
        return None
    raw_rounds = assistant_msg.get('toolRounds')
    all_rounds = raw_rounds if isinstance(raw_rounds, (list, tuple)) else []
    if not all_rounds:
        return None
    kept_rounds = list(scan_replayable_tool_round_prefix(all_rounds).rounds)
    if not kept_rounds:
        return None
    from lib.tools.todo import compact_todo_rounds_for_replay
    replay_batches = tool_round_batches(compact_todo_rounds_for_replay(kept_rounds))
    tool_history = [build_tool_history_round(batch) for batch in replay_batches]
    summary = _tail_call(
        'chat.summarize_continue_checkpoint',
        {
            'assistant_contents': [r.get('assistantContent') for r in kept_rounds],
            'thinkings': [r.get('thinking') for r in kept_rounds],
            'raw_content': assistant_msg.get('content'),
            'raw_thinking': assistant_msg.get('thinking'),
            'total_rounds': len(all_rounds),
            'kept_count': len(kept_rounds),
        },
        sanitize=True,
        strict=False,
    )
    return {'kept_rounds': kept_rounds, 'tool_history': tool_history, **summary}


__all__ = [
    '_TRANSLATE_SEND_TIMEOUT',
    'auto_translate_user',
    'translate_user_text_to_english',
    'build_user_msg_from_payload',
    'build_tool_history_round',
    'scan_continue_checkpoint',
]

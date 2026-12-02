"""Core transformation pipeline for the conversation message builder (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy

from lib.log import get_logger
from lib.orchestration.message_compat import normalize_flow_message
from lib.plan_contract import plan_execution_model_prompt
from lib.tasks_pkg.conv_message_builder._dedup import (
    _collapse_historical_flow_sessions,
    _dedup_duplicate_user_messages,
    _merge_consecutive_same_role,
)
from lib.tasks_pkg.conv_message_builder._toolcalls import _reconstruct_tool_call_messages
from lib.tasks_pkg.message_semantics import preserve_source
from lib.tasks_pkg.segments import _rust_bridge
from lib.video_analysis._frames import _fmt_video_ts, _thin_frames  # noqa: F401

logger = get_logger(__name__)


def _transform_messages(
    raw_messages: list[dict],
    config: dict,
    *,
    exclude_last: bool = False,
    user_id: int | None = None,
    prefix_messages: list[dict] | None = None,
) -> list[dict]:
    """Transform raw conversation messages into API-ready format."""
    messages = list(prefix_messages or [])
    retained_count = len(messages)
    if user_id is None:
        try:
            configured_user_id = int(config.get('userId') or 0)
            user_id = configured_user_id if configured_user_id > 0 else None
        except (AttributeError, TypeError, ValueError):
            user_id = None

    sys_prompt = (config.get('systemPrompt') or '').strip()
    if sys_prompt and not prefix_messages:
        messages.append({'role': 'system', 'content': sys_prompt})

    model = (config.get('model') or '') if isinstance(config, dict) else ''
    from lib.model_info import aggregate_image_cap
    _agg_cap = aggregate_image_cap(model) if model else None
    _images_used = sum(_count_image_blocks(message) for message in messages)

    def _remaining_budget() -> int | None:
        return None if _agg_cap is None else max(0, _agg_cap - _images_used)

    replay_memo: dict[str, bool] = {}

    src = raw_messages[:-1] if (exclude_last and raw_messages) else raw_messages
    src = [normalize_flow_message(message) for message in src]
    if not exclude_last and src and _rust_bridge.call(
        'conv_message_builder.should_drop_trailing_empty_assistant',
        {'last': src[-1]},
        sanitize=True,
    ):
        src = src[:-1]

    src = _dedup_duplicate_user_messages(src)
    src = _collapse_historical_flow_sessions(src)

    attachment_projection_budget = None
    if user_id and any(message.get('attachments') for message in src):
        from lib.media_attachments import (
            MediaProjectionBudget,
            document_text_request_cap,
        )
        attachment_count = sum(
            len(message.get('attachments') or [])
            for message in src
            if isinstance(message.get('attachments'), list)
        )
        attachment_projection_budget = MediaProjectionBudget(
            text_chars_remaining=max(
                0,
                document_text_request_cap(model)
                - sum(int(message.get('_attachmentTextChars') or 0) for message in messages),
            ),
            attachments_remaining=max(1, attachment_count),
        )

    from lib.tasks_pkg.compaction._history import is_request_message, make_history_carrier
    history_end = max(
        (index for index, message in enumerate(src) if message.get('_isCompactionSummary')),
        default=-1,
    )
    latest_human = next((message for message in reversed(src) if is_request_message(message)), None)
    opening_human = next((message for message in src if is_request_message(message)), None)

    for source_index, msg in enumerate(src):
        if _rust_bridge.call(
            'conv_message_builder.should_skip_raw_message',
            {'msg': msg},
            sanitize=True,
        ):
            continue

        role = msg.get('role', '')

        if role in ('system', 'developer'):
            built_policy = preserve_source(
                msg, {'role': role, 'content': deepcopy(msg.get('content', ''))}
            )
            messages.append(built_policy)
            _images_used += _count_image_blocks(built_policy)

        elif role == 'user':
            before_attachment_chars = (
                attachment_projection_budget.text_chars_remaining
                if attachment_projection_budget
                else 0
            )
            if isinstance(msg.get('planExecution'), dict):
                built_user = {
                    'role': 'user',
                    'content': plan_execution_model_prompt(msg['planExecution']),
                }
            else:
                built_user = _build_user_message(
                    msg,
                    model=model,
                    image_budget=_remaining_budget(),
                    user_id=user_id,
                    attachment_projection_budget=attachment_projection_budget,
                )
            preserve_source(msg, built_user)
            if attachment_projection_budget:
                built_user['_attachmentTextChars'] = max(
                    0,
                    before_attachment_chars - attachment_projection_budget.text_chars_remaining,
                )
            if source_index < history_end and is_request_message(msg) and msg is not latest_human:
                attachment_chars = built_user.get('_attachmentTextChars', 0)
                built_user = make_history_carrier([{
                    'kind': 'opening_request' if msg is opening_human else 'earlier_request',
                    'content': built_user['content'],
                }])
                if attachment_chars:
                    built_user['_attachmentTextChars'] = attachment_chars
            messages.append(built_user)
            _images_used += _count_image_blocks(built_user)

        elif role == 'assistant':
            built_asst = _build_assistant_messages(msg, model=model, replay_memo=replay_memo)
            if not built_asst and len(messages) > retained_count and messages[-1].get('role') == 'user':
                messages[-1]['_replyDropped'] = True
            for _m in built_asst:
                preserve_source(msg, _m)
                if (
                    msg.get('_turnStatus') == 'completed'
                    and _m.get('role') == 'assistant'
                    and (_m.get('thinking_signature') or _m.get('_anthropic_content_blocks'))
                ):
                    _m['_reasoning_continuity'] = 'completed_turn'
            messages.extend(built_asst)
            for _m in built_asst:
                _images_used += _count_image_blocks(_m)

    if retained_count:
        suffix = messages[retained_count:]
        _merge_consecutive_same_role(suffix)
        messages[retained_count:] = suffix
    else:
        _merge_consecutive_same_role(messages)

    from lib.tasks_pkg.compaction._history import coalesce_history_carriers
    if not retained_count:
        messages = coalesce_history_carriers(messages)

    return messages


def _count_image_blocks(msg: dict) -> int:
    """Count image_url blocks in one built message (0 for string content)."""
    return int(
        _rust_bridge.call('conv_message_builder.count_image_blocks', {'msg': msg}, sanitize=True)
    )


def _append_video_blocks(
    content_blocks: list,
    videos: list,
    *,
    model: str,
    image_budget: int | None,
) -> int:
    """Expand stored ``videos[]`` attachments into frame image blocks + transcript text."""
    from lib.model_info import video_frame_budget

    per_video_budgets = [
        video_frame_budget(model, avg_frame_bytes=int(vid.get('avg_frame_bytes') or 0))
        if isinstance(vid, dict)
        else 0
        for vid in videos
    ]
    res = _rust_bridge.call(
        'conv_message_builder.build_video_blocks',
        {
            'videos': videos,
            'per_video_budgets': per_video_budgets,
            'image_budget': image_budget,
        },
        sanitize=True,
    )
    content_blocks.extend(res.get('blocks') or [])
    return int(res.get('remaining_budget') or 0)


def _build_user_message(
    msg: dict,
    *,
    model: str = '',
    image_budget: int | None = None,
    user_id: int | None = None,
    attachment_projection_budget=None,
) -> dict:
    """Build a single user message for the API."""
    pdf_texts = msg.get('pdfTexts') or []
    pdf_refs: list[str] = []
    if pdf_texts:
        for pdf in pdf_texts:
            if not isinstance(pdf, dict) or pdf.get('kind') == 'archive':
                pdf_refs.append('')
                continue
            try:
                from lib.attachments import attachment_text_ref
                pdf_refs.append(str(attachment_text_ref(pdf) or ''))
            except Exception as _are:
                logger.debug('[Context] attachment_text_ref failed: %s', _are)
                pdf_refs.append('')

    fmt = _rust_bridge.call(
        'conv_message_builder.format_user_text_content',
        {'msg': msg, 'pdf_refs': pdf_refs},
        sanitize=True,
    )
    text_content = str(fmt.get('text') or '')
    if pdf_texts:
        logger.debug(
            '[Context] inject block=pdf_inline docs=%d chars=%d',
            len(pdf_texts),
            int(fmt.get('skipped') or 0),
        )

    images = msg.get('images') or []
    has_images = any(isinstance(img, dict) and (img.get('base64') or img.get('url')) for img in images)
    videos = msg.get('videos') or []
    has_videos = any(
        isinstance(v, dict) and (v.get('frames') or v.get('transcript')) for v in videos
    )

    attachment_blocks: list[dict] = []
    attachments = msg.get('attachments') or []
    if attachments and not user_id:
        attachment_blocks = [{
            'type': 'text',
            'text': '[Attached media references require an owner-scoped live projection.]',
        }]

    if has_images or has_videos or attachments:
        content_blocks = image_content_blocks(images)
        if has_videos:
            _own_images = sum(1 for b in content_blocks if b.get('type') == 'image_url')
            _remaining = None if image_budget is None else max(0, image_budget - _own_images)
            _added = _append_video_blocks(
                content_blocks, videos, model=model, image_budget=_remaining
            )
            logger.debug('[Context] inject block=videos count=%d frames=%d', len(videos), _added)

        if attachments and user_id:
            try:
                from lib.media_attachments import project_for_model
                _used = sum(1 for block in content_blocks if block.get('type') == 'image_url')
                _remaining = None if image_budget is None else max(0, image_budget - _used)
                attachment_projection = project_for_model(
                    attachments,
                    user_id=user_id,
                    query=str(msg.get('content') or ''),
                    model=model,
                    image_budget=_remaining,
                    projection_budget=attachment_projection_budget,
                )
                attachment_blocks = list(attachment_projection.get('blocks') or [])
            except Exception as exc:
                logger.warning('[Context] attachment projection failed: %s', exc)
                attachment_blocks = [{
                    'type': 'text',
                    'text': '[Attached media could not be loaded for this request.]',
                }]

        if attachment_blocks:
            content_blocks.extend(attachment_blocks)
            logger.debug(
                '[Context] inject block=attachments count=%d blocks=%d',
                len(attachments),
                len(attachment_blocks),
            )

        if text_content:
            content_blocks.append({'type': 'text', 'text': text_content})
        _n_img = sum(1 for b in content_blocks if b.get('type') == 'image_url')
        logger.debug(
            '[Context] inject block=images count=%d blocks=%d',
            _n_img,
            len(content_blocks),
        )
        return {
            'role': 'user',
            'content': content_blocks,
            '_authoredUserText': msg.get('content') or '',
        }

    result = {'role': 'user', 'content': text_content}
    authored_text = msg.get('content') or ''
    if text_content != authored_text:
        result['_authoredUserText'] = authored_text
    return result


def image_content_blocks(images: list) -> list[dict]:
    """Model content blocks for a user message's ``images``."""
    if not images:
        return []
    canonical_refs: list[str] = []
    for img in images:
        url = img.get('url') if isinstance(img, dict) else ''
        try:
            from lib.attachments import canonical_image_ref
            canonical_refs.append(str(canonical_image_ref(url or '') or ''))
        except Exception as _cre:
            logger.debug('[Context] canonical_image_ref failed: %s', _cre)
            canonical_refs.append('')
    res = _rust_bridge.call(
        'conv_message_builder.build_image_content_blocks',
        {'images': images, 'canonical_refs': canonical_refs},
        sanitize=True,
    )
    for old_mime, sniffed in res.get('refs') or []:
        logger.warning(
            '[MsgBuilder] Corrected mislabeled stored image '
            'mediaType %r → %r (bytes sniffed as %s) before '
            'building data URI',
            old_mime,
            sniffed,
            sniffed,
        )
    return list(res.get('blocks') or [])


def _replays_reasoning(model: str, memo: dict | None) -> bool:
    from lib.model_info import model_requires_reasoning_content_replay
    if memo is None:
        return model_requires_reasoning_content_replay(model)
    if model not in memo:
        memo[model] = model_requires_reasoning_content_replay(model)
    return memo[model]


def _reviewed_silence_note(segments) -> dict | None:
    if not isinstance(segments, (list, tuple)):
        return None
    return _rust_bridge.call(
        'conv_message_builder.reviewed_silence_note',
        {'segments': list(segments)},
        sanitize=True,
    )


def _build_assistant_messages(
    msg: dict,
    *,
    model: str = '',
    replay_memo: dict | None = None,
) -> list[dict]:
    """Build assistant message(s) for the API from a stored conversation row."""
    if msg.get('_isCompactionSummary') and isinstance(msg.get('content'), str):
        from lib.tasks_pkg.compaction._continuity import continuity_digest_from_text
        from lib.tasks_pkg.compaction._handoff import make_compaction_handoff
        digest = continuity_digest_from_text(msg['content'])
        if digest:
            return [
                make_compaction_handoff(
                    msg['content'], phase='pre_turn', continuity_digest=digest
                )
            ]
    raw_rounds = msg.get('toolRounds')
    rounds = raw_rounds if isinstance(raw_rounds, (list, tuple)) else []
    raw_content = msg.get('content')
    final_content = raw_content if isinstance(raw_content, str) else ''
    silence_note = _reviewed_silence_note(msg.get('segments'))
    if not final_content and silence_note is not None:
        from lib.tasks_pkg.stream_handler._intent_stall import SILENT_TURN_MARKER
        final_content = SILENT_TURN_MARKER
    raw_thinking = msg.get('thinking')
    final_thinking = raw_thinking if isinstance(raw_thinking, str) else ''
    replay_reasoning = bool(
        final_thinking and _replays_reasoning(model or msg.get('model') or '', replay_memo)
    )
    raw_responses_items = msg.get('_responsesItems')
    final_responses_items = (
        [item for item in raw_responses_items if isinstance(item, dict)]
        if isinstance(raw_responses_items, (list, tuple))
        else []
    )
    raw_anthropic_blocks = msg.get('_anthropicContentBlocks')
    final_anthropic_blocks = (
        [item for item in raw_anthropic_blocks if isinstance(item, dict)]
        if isinstance(raw_anthropic_blocks, (list, tuple))
        else []
    )
    tool_summary = msg['toolSummary'] if isinstance(msg.get('toolSummary'), str) else ''

    structured = None
    legacy_summary = ''
    if rounds:
        seg_list = msg.get('segments')
        if isinstance(seg_list, (list, tuple)) and seg_list:
            try:
                from lib.tasks_pkg.segments import (
                    reconstruct_tool_messages_from_segments,
                    rehydrate_segments,
                )
                structured = reconstruct_tool_messages_from_segments(
                    rehydrate_segments(seg_list, rounds)
                )
            except Exception as _seg_e:
                logger.warning(
                    '[MsgBuilder] segment reconstruction failed, falling back to toolRounds: %s',
                    _seg_e,
                )
                structured = None
        if structured is None:
            structured = _reconstruct_tool_call_messages(rounds)
        if structured is None and not tool_summary:
            legacy_summary = str(
                _rust_bridge.call(
                    'conv_message_builder.build_legacy_tool_summary_json',
                    {'rounds': list(rounds)},
                    sanitize=True,
                )
            )

    built = _rust_bridge.call(
        'conv_message_builder.assemble_assistant_messages',
        {
            'has_rounds': bool(rounds),
            'structured': structured,
            'final_content': final_content,
            'final_thinking': final_thinking,
            'replay_reasoning': replay_reasoning,
            'responses_items': final_responses_items,
            'anthropic_blocks': final_anthropic_blocks,
            'tool_summary': tool_summary,
            'legacy_summary': legacy_summary,
        },
        sanitize=True,
    )
    if built.get('dropped_empty'):
        logger.info('[MsgBuilder] Dropping empty assistant row from wire '
                    '(error=%s thinking=%dchars) — strict providers 400 on it',
                    bool(msg.get('error')), len(final_thinking))
        return []
    return list(built.get('messages') or [])

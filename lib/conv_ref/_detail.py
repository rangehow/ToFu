"""Conversation reference — single-conversation render surface (Rust-backed renderer)."""

from dataclasses import dataclass

from lib.billing import _rust_bridge
from lib.identity import require_user_id
from lib.log import get_logger
from lib.utils import safe_json

logger = get_logger(__name__)
MAX_CHARS = 80000
TRANSCRIPT_HEAD, TRANSCRIPT_TAIL, _RAW_TAIL_PROBE_WINDOW = 3, 60, 64
DIGEST_HEAD, DIGEST_TAIL, DIGEST_PREVIEW, DIGEST_FULL_CAP = 3, 100, 750, 8000
_CURRENT_CONVERSATION_NOTE = 'Current conversation: durable transcript, which may include Turns outside your current working view (page older Turns with before=N).'


@dataclass(frozen=True, slots=True)
class _RawMessageWindow:
    head: list[tuple[int, dict]]
    tail: list[tuple[int, dict]]
    total: int
    end: int
    reaches_head: bool


class _RawWindowNeedsFull(RuntimeError):
    pass


def _row_meta(row) -> dict:
    return {
        'id': row['id'], 'user_id': row['user_id'] if 'user_id' in row else None, 'title': row['title'],
        'created_at': row['created_at'] if 'created_at' in row else 0,
        'updated_at': row['updated_at'] if 'updated_at' in row else 0,
        'msg_count': row['msg_count'] if 'msg_count' in row else 0, 'rev': row['rev'] if 'rev' in row else 0,
    }


def _select_message_window(messages, head, tail, before=None):
    res = _rust_bridge.call('convref_select_message_window', {'messages': list(messages), 'head': int(head), 'tail': int(tail), 'before': None if before is None else int(before)}, sanitize=True)
    return [(int(i), m) for i, m in res['kept']], int(res['omitted']), int(res['total'])


def _digest_tool_desc(rnd):
    return _rust_bridge.call('convref_digest_tool_desc', {'rnd': rnd}, sanitize=True)


def _msg_fallback_text(msg):
    return _rust_bridge.call('convref_msg_fallback_text', {'msg': msg}, sanitize=True)


def _coerce_json(value, default, label=''):
    return value if isinstance(value, (dict, list)) else safe_json(value, default=default, label=label)


def _read_conversation_snapshot(conversation_id, *, user_id, **projection):
    from lib.conversations.repository import get_conversation
    return get_conversation(conversation_id, user_id=user_id, **projection)


def _digest_pages_share_epoch(first, second, total):
    rev = first.get('rev') if first is not None else None
    return second is not None and type(rev) is int and second.get('rev') == rev and second.get('msg_count') == total and isinstance(second['messages'], list)


def _read_prose_message_window(conversation_id, *, user_id, tail, before):
    def full_fallback():
        snap = _read_conversation_snapshot(conversation_id, user_id=user_id)
        if snap is None:
            return None
        msgs = snap['messages']
        if not isinstance(msgs, list):
            return snap, [], 0, 0
        kept, omitted, total = _select_message_window(msgs, TRANSCRIPT_HEAD, tail, before=before)
        return snap, kept, omitted, total

    if tail > 500:
        return full_fallback()
    proj = {'message_window': tail, **({'before_sequence': before} if before is not None else {})}
    tail_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, **proj)
    if tail_snap is None:
        return None
    total, tail_msgs = tail_snap.get('msg_count'), tail_snap['messages']
    if type(total) is not int or total < 0 or not isinstance(tail_msgs, list):
        return full_fallback()
    end = total if before is None else max(0, min(before, total))
    if len(tail_msgs) != min(tail, end):
        return full_fallback()
    if end <= len(tail_msgs):
        return tail_snap, list(enumerate(tail_msgs)), 0, total
    head_end = min(TRANSCRIPT_HEAD, end)
    head_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=head_end, before_sequence=head_end)
    if head_snap is None:
        return None
    if not _digest_pages_share_epoch(tail_snap, head_snap, total) or len(head_snap['messages']) != head_end:
        return full_fallback()
    head_msgs, tail_start = head_snap['messages'], end - len(tail_msgs)
    if end <= head_end + len(tail_msgs):
        merged = [*head_msgs, *tail_msgs[max(0, head_end - tail_start):]]
        return (tail_snap, list(enumerate(merged)), 0, total) if len(merged) == end else full_fallback()
    return tail_snap, [*enumerate(head_msgs), *((tail_start + i, m) for i, m in enumerate(tail_msgs))], tail_start - head_end, total


def _is_digest_anchor_worthy(message):
    return bool(_rust_bridge.call('convref_is_digest_anchor_worthy', {'message': message}, sanitize=True))


def _select_digest_message_window(messages, head, tail):
    res = _rust_bridge.call('convref_select_digest_message_window', {'messages': list(messages), 'head': int(head), 'tail': int(tail)}, sanitize=True)
    return [(int(i), m) for i, m in res['kept']], int(res['total']), int(res['omitted']), int(res['trailing_dropped'])


def _read_digest_message_window(conversation_id, *, user_id, head, tail):
    def full_fallback():
        snap = _read_conversation_snapshot(conversation_id, user_id=user_id)
        if snap is None or not isinstance(snap['messages'], list):
            return None
        return snap, *_select_digest_message_window(snap['messages'], head, tail)

    if type(head) is not int or type(tail) is not int or not (1 <= head <= 500 and 1 <= tail <= 500):
        return full_fallback()
    suffix_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=tail)
    if suffix_snap is None:
        return None
    total, suffix_msgs = suffix_snap.get('msg_count'), suffix_snap['messages']
    if type(total) is not int or total < 0 or not isinstance(suffix_msgs, list) or len(suffix_msgs) != min(tail, total):
        return full_fallback()
    suffix_start = total - len(suffix_msgs)
    local_anchor = next((i for i in range(len(suffix_msgs) - 1, -1, -1) if _is_digest_anchor_worthy(suffix_msgs[i])), None)
    if local_anchor is None:
        if suffix_start > 0:
            return full_fallback()
        tail_end = total - 1
    else:
        tail_end = suffix_start + local_anchor
    trailing_dropped = (total - 1) - tail_end
    if tail_end + 1 <= head + tail:
        if suffix_start == 0:
            return suffix_snap, list(enumerate(suffix_msgs[:tail_end + 1])), total, 0, trailing_dropped
        prefix_size = tail_end + 1
        if prefix_size > 500:
            return full_fallback()
        prefix_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=prefix_size, before_sequence=prefix_size)
        if not _digest_pages_share_epoch(suffix_snap, prefix_snap, total) or len(prefix_snap['messages']) != prefix_size:
            return full_fallback()
        return prefix_snap, list(enumerate(prefix_snap['messages'])), total, 0, trailing_dropped
    tail_start = tail_end - tail + 1
    if tail_start == suffix_start and tail_end == total - 1:
        selected_tail = suffix_msgs
    else:
        sel_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=tail, before_sequence=tail_end + 1)
        if not _digest_pages_share_epoch(suffix_snap, sel_snap, total) or len(sel_snap['messages']) != tail:
            return full_fallback()
        selected_tail = sel_snap['messages']
    head_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=head, before_sequence=head)
    if not _digest_pages_share_epoch(suffix_snap, head_snap, total) or len(head_snap['messages']) != head:
        return full_fallback()
    return suffix_snap, [*enumerate(head_snap['messages']), *((tail_start + i, m) for i, m in enumerate(selected_tail))], total, tail_start - head, trailing_dropped


def _read_raw_message_window(conversation_id, *, user_id, limit, before):
    def full_fallback():
        snap = _read_conversation_snapshot(conversation_id, user_id=user_id)
        return (snap, None) if snap is not None else None

    cand = _RAW_TAIL_PROBE_WINDOW if limit is None else max(1, int(limit))
    if cand > 500:
        return full_fallback()
    proj = {'message_window': cand, **({'before_sequence': before} if before is not None else {})}
    tail_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, **proj)
    if tail_snap is None:
        return None
    total, msgs = tail_snap.get('msg_count'), tail_snap['messages']
    if type(total) is not int or total < 0 or not isinstance(msgs, list):
        return full_fallback()
    end = total if before is None else max(0, min(before, total))
    if len(msgs) != min(cand, end):
        return full_fallback()
    tail_start, head_size = end - len(msgs), min(TRANSCRIPT_HEAD, end)
    if tail_start == 0:
        return tail_snap, _RawMessageWindow(list(enumerate(msgs[:head_size])), [(i, msgs[i]) for i in range(head_size, len(msgs))], total, end, True)
    head_snap = _read_conversation_snapshot(conversation_id, user_id=user_id, message_window=head_size, before_sequence=head_size)
    if not _digest_pages_share_epoch(tail_snap, head_snap, total) or len(head_snap['messages']) != head_size:
        return full_fallback()
    return tail_snap, _RawMessageWindow(list(enumerate(head_snap['messages'])), [(tail_start + i, m) for i, m in enumerate(msgs) if tail_start + i >= head_size], total, end, tail_start <= head_size)


def _read_anchored_window(conversation_id, *, user_id, turn_id, window):
    from lib.conversations.repository import get_anchored_conversation_window
    return get_anchored_conversation_window(conversation_id, user_id=user_id, turn_id=turn_id, message_window=window)


def _read_turn_record(conversation_id, *, user_id, turn_id):
    from lib.turn_lifecycle import LifecycleNotFound, get_turn
    try:
        return get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False)
    except LifecycleNotFound:
        return None


def _unanchored_turn_error(conversation_id, *, owner_id, turn_id, total, turn_status_tool):
    turn, exc_type = None, None
    try:
        turn = _read_turn_record(conversation_id, user_id=int(owner_id), turn_id=turn_id)
    except Exception as exc:
        exc_type = type(exc).__name__
    return _rust_bridge.call('convref_unanchored_turn_error', {'conversation_id': conversation_id, 'turn_id': turn_id, 'total': total, 'turn': turn, 'exc_type': exc_type, 'turn_status_tool': turn_status_tool}, sanitize=True)


def _turn_paging_hint(conversation_id, first, last, total, page):
    return _rust_bridge.call('convref_turn_paging_hint', {'conversation_id': conversation_id, 'first': first, 'last': last, 'total': total, 'page': page})


def _get_conversation_around_turn(conversation_id, *, owner_id, turn_id, include_tool_details, is_current, raw, limit, turn_status_tool=False):
    from lib.conversations.repository import MAX_MESSAGE_WINDOW
    window_size = min(MAX_MESSAGE_WINDOW, (_RAW_TAIL_PROBE_WINDOW if raw else TRANSCRIPT_TAIL) if limit is None else max(1, int(limit)))
    try:
        window = _read_anchored_window(conversation_id, user_id=int(owner_id), turn_id=turn_id, window=window_size)
    except Exception:
        window = None
    if window is None:
        return f"Error: Conversation '{conversation_id}' not found. Use list_conversations to find valid conversation IDs."
    if window.anchor_sequence is None:
        return _unanchored_turn_error(conversation_id, owner_id=owner_id, turn_id=turn_id, total=window.total_count, turn_status_tool=turn_status_tool)
    row, start = window.snapshot, window.snapshot.message_start
    pairs, total = [(start + i, m) for i, m in enumerate(row.messages)], window.total_count
    if raw:
        return _render_raw_conversation(row, conversation_id, limit=limit, message_window=_RawMessageWindow([], pairs, total, start + len(pairs), True), is_current=is_current, anchor=(window.anchor_sequence, turn_id))
    return _rust_bridge.call('convref_render_anchored_prose', {
        'title': row['title'] or '(untitled)', 'conversation_id': conversation_id, 'is_current': is_current,
        'turn_id': turn_id, 'anchor_sequence': window.anchor_sequence, 'anchor_pos': window.anchor_sequence - start,
        'total': total, 'pairs': [[i, m] for i, m in pairs], 'limit': None if limit is None else int(limit),
        'include_tool_details': bool(include_tool_details), 'max_chars': MAX_CHARS,
    }, sanitize=True)


def get_conversation(conversation_id, *, user_id, include_tool_details=True, current_conv_id=None, raw=False, limit=None, before=None, turn_id=None, turn_status_tool=False):
    is_current, owner_id = bool(current_conv_id) and conversation_id == current_conv_id, require_user_id(user_id, context='get conversation reference')
    if turn_id is not None:
        return _get_conversation_around_turn(conversation_id, owner_id=owner_id, turn_id=turn_id, include_tool_details=include_tool_details, is_current=is_current, raw=raw, limit=limit, turn_status_tool=turn_status_tool)
    _tail, _before = TRANSCRIPT_TAIL if limit is None else max(1, int(limit)), None if before is None else max(0, int(before) - 1)
    try:
        if raw:
            raw_proj = _read_raw_message_window(conversation_id, user_id=int(owner_id), limit=limit, before=_before)
            row, prose_proj = (raw_proj[0] if raw_proj is not None else None), None
        else:
            prose_proj = _read_prose_message_window(conversation_id, user_id=int(owner_id), tail=_tail, before=_before)
            row, raw_proj = (prose_proj[0] if prose_proj is not None else None), None
    except Exception:
        row, raw_proj, prose_proj = None, None, None
    if row is None:
        return f"Error: Conversation '{conversation_id}' not found. Use list_conversations to find valid conversation IDs."
    if raw:
        try:
            return _render_raw_conversation(row, conversation_id, limit=limit, before=before, message_window=raw_proj[1], is_current=is_current)
        except _RawWindowNeedsFull:
            try:
                full_row = _read_conversation_snapshot(conversation_id, user_id=int(owner_id))
            except Exception:
                full_row = None
            if full_row is None:
                return f"Error: Conversation '{conversation_id}' not found. Use list_conversations to find valid conversation IDs."
            return _render_raw_conversation(full_row, conversation_id, limit=limit, before=before, is_current=is_current)
    _, kept, omitted, total = prose_proj
    return _rust_bridge.call('convref_render_prose', {
        'title': row['title'] or '(untitled)', 'conversation_id': conversation_id, 'is_current': is_current,
        'settings': _coerce_json(row['settings'], default={}, label='conv-ref-settings'),
        'kept': [[i, m] for i, m in kept], 'omitted': omitted, 'total': total,
        'include_tool_details': bool(include_tool_details), 'max_chars': MAX_CHARS, 'transcript_head': TRANSCRIPT_HEAD,
    }, sanitize=True)


def _clamp_prose(result):
    return _rust_bridge.call('convref_clamp_prose', {'result': result, 'max_chars': MAX_CHARS})


def _prose_message_lines(i, msg, include_tool_details):
    return _rust_bridge.call('convref_prose_message_lines', {'i': i, 'msg': msg, 'include_tool_details': bool(include_tool_details)}, sanitize=True)


def build_conversation_digest(conversation_id, *, user_id, current_conv_id=None, head=DIGEST_HEAD, tail=DIGEST_TAIL, raw=False):
    if current_conv_id and conversation_id == current_conv_id:
        return None
    owner_id = require_user_id(user_id, context='build conversation digest')
    try:
        proj = _read_digest_message_window(conversation_id, user_id=owner_id, head=head, tail=tail)
    except Exception:
        return None
    if not proj:
        return None
    row, kept, n, omitted, trailing_dropped = proj
    return _rust_bridge.call('convref_build_digest', {
        'conversation_id': conversation_id, 'row': _row_meta(row),
        'settings': _coerce_json(row['settings'], default={}, label='conv-digest-settings'),
        'kept': [[i, m] for i, m in kept], 'total': n, 'omitted': omitted, 'trailing_dropped': trailing_dropped,
        'raw': bool(raw), 'preview_cap': DIGEST_PREVIEW, 'full_cap': DIGEST_FULL_CAP,
    }, sanitize=True)


def _clamp_message_fields(msg, budget, max_items=None):
    return _rust_bridge.call('convref_clamp_message_fields', {'msg': msg, 'budget': budget, 'max_items': max_items}, sanitize=True)


def _render_raw_conversation(row, conversation_id, limit=None, before=None, *, message_window: _RawMessageWindow | None = None, is_current: bool = False, anchor: tuple[int, str] | None = None):
    messages = _coerce_json(row['messages'], default=[], label='conv-ref-raw-messages')
    settings = _coerce_json(row['settings'], default={}, label='conv-ref-raw-settings')
    mw = None if message_window is None else {'head': [[i, m] for i, m in message_window.head], 'tail': [[i, m] for i, m in message_window.tail], 'total': message_window.total, 'end': message_window.end, 'reaches_head': message_window.reaches_head}
    res = _rust_bridge.call('convref_render_raw', {
        'row': _row_meta(row), 'messages': messages if isinstance(messages, list) else [], 'settings': settings,
        'conversation_id': conversation_id, 'limit': None if limit is None else int(limit), 'before': None if before is None else int(before),
        'message_window': mw, 'is_current': is_current, 'anchor': list(anchor) if anchor is not None else None,
        'max_chars': MAX_CHARS, 'transcript_head': TRANSCRIPT_HEAD,
    }, sanitize=True)
    if res['status'] == 'needs_full':
        raise _RawWindowNeedsFull
    if res['status'] == 'clamped':
        from lib.tools.result_value import CapturedToolResult, ResultPart, TrustedResultText
        return TrustedResultText(res['text'], source_omitted=True, canonical=CapturedToolResult((ResultPart('text', res['canonical_text']),), source_coverage='partial', retention_coverage='complete'))
    return res['text']


def _extract_text(content):
    return _rust_bridge.call('convref_extract_text', {'content': content}, sanitize=True)


def _format_tool_rounds(rounds, include_details=True):
    return _rust_bridge.call('convref_format_tool_rounds', {'rounds': list(rounds), 'include_details': bool(include_details)}, sanitize=True) if rounds else ''


def _extract_result_text(result):
    return _rust_bridge.call('convref_extract_result_text', {'result': result}, sanitize=True)


def _truncate(text, max_len=120):
    return _rust_bridge.call('convref_truncate', {'text': str(text), 'max_len': int(max_len)}, sanitize=True)

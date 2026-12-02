"""L2 ROI instrumentation, session stats, and compaction notification.

Everything here reaches into the shared ``_cache_states`` singleton (imported
from ``._state``) — it mutates per-conversation ``CacheState`` fields
(``compaction_pending`` / ``expected_rewrite_index`` / ``pending_l2_roi``)
and reads aggregate counters. ``_emit_l2_roi`` is the one function ``._state``
calls back into (lazily) when it flushes an unpaired ROI on eviction.
"""

from __future__ import annotations

import time
from typing import Any

from lib.cost import (
    is_responses_usage, normalize_usage, reported_responses_input_usage, split_input_tokens,
)
from lib.log import audit_log, get_logger, task_log_tag
from lib.tasks_pkg.cache_tracking._policy import MIN_CACHEABLE_PROMPT_TOKENS
from lib.tasks_pkg.cache_tracking._state import (
    CacheState,
    _cache_lock,
    _cache_states,
    _state_key,
    get_prev_turn_cache_read,
)
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)

def _apply_rewrite_notice_locked(
    state: CacheState,
    intended_rewrite_index: int | None,
) -> None:
    """Record either a whole-prefix compaction or a bounded intended rewrite.

    Caller holds ``_cache_lock``. A whole-prefix notify (``None``) raises
    ``compaction_pending`` and clears any bounded index. A bounded notify
    is a no-op once an L2 whole-prefix claim already owns the round, and
    otherwise keeps the earliest advertised api-form index.
    """
    if intended_rewrite_index is None:
        state.compaction_pending = True
        state.expected_rewrite_index = -1
        return
    if state.compaction_pending:
        return
    try:
        idx = int(intended_rewrite_index)
    except (TypeError, ValueError):
        return
    if idx < 0:
        return
    try:
        prev_idx = int(getattr(state, 'expected_rewrite_index', -1))
    except (TypeError, ValueError):
        prev_idx = -1
    if prev_idx < 0:
        state.expected_rewrite_index = idx
    else:
        state.expected_rewrite_index = min(prev_idx, idx)


def _claim_compaction_state_locked(
    conv_id: str,
    *,
    user_id: int,
    cross_thread_cache_read: int,
    set_pending: bool = True,
) -> tuple[CacheState | None, int]:
    """Return the current thread's state and optionally mark the next round compacted.

    Caller holds ``_cache_lock``. A new task thread can compact inherited
    conversation history *before* its first provider response, which means its
    normal post-response ``CacheState`` does not exist yet. Materialize a
    lightweight state only when a sibling/durable warm-read baseline proves
    there is cached history to invalidate; a truly cold conversation remains
    allocation-free. The timestamp ties an unconsumed placeholder to the
    existing one-hour stale-state lifecycle.

    Returns the cache read invalidated by this compaction. Current-thread
    evidence wins, including an explicit zero after a verified cold call;
    otherwise the cross-thread baseline supplies the pre-first-call value.
    """
    key = _state_key(conv_id, user_id=user_id)
    state = _cache_states.get(key)
    if state is None:
        if cross_thread_cache_read <= 0:
            return None, 0
        state = CacheState()
        _cache_states[key] = state
    if set_pending:
        state.compaction_pending = True
        state.expected_rewrite_index = -1
    state.last_update_time = time.time()
    invalidated_read = (
        int(state.last_cache_read_tokens)
        if state.call_count > 0
        else max(0, int(cross_thread_cache_read))
    )
    return state, invalidated_read


def get_session_cache_stats(
    conv_id: str, *, user_id: int,
) -> dict[str, Any] | None:
    """Get aggregate session-level cache stats for a conversation.

    Returns a dict with cumulative cache read/write tokens, break count,
    overall hit percentage, and session duration. Returns None if no
    state exists for this conversation.

    Use this for end-of-task diagnostics to understand overall cache
    effectiveness across the entire conversation session.
    """
    with _cache_lock:
        state = _cache_states.get(_state_key(conv_id, user_id=user_id))
        if not state or state.call_count == 0:
            return None
        total_input = state.total_input_tokens
        return {
            'calls': state.call_count,
            'total_cache_read': state.total_cache_read,
            'total_cache_write': state.total_cache_write,
            'total_input_tokens': total_input,
            'overall_hit_pct': round(
                state.total_cache_read / max(total_input, 1) * 100),
            'total_breaks': state.total_breaks,
            'session_duration_s': round(
                state.last_update_time - state.first_call_time, 1)
                if state.first_call_time else 0,
            'model': state.model,
        }


def notify_compaction(
    conv_id: str, *,
    user_id: int,
    intended_rewrite_index: int | None = None,
) -> None:
    """Notify that compaction occurred — the next cache_read drop is expected.

    ``intended_rewrite_index is None`` (default): a whole-prefix rewrite
    (L2 / structural). The next cache_read drop is expected; detectors are
    blanket-suppressed for one round via ``compaction_pending``.

    ``intended_rewrite_index >= 0``: a bounded in-place rewrite whose
    earliest mutated api-form message is at that index. Detectors stay
    live. ``prefix_mutation_break`` and token-drop gates treat a first
    change at or after this index as expected, and still alarm on an
    earlier mutation or an unexplained floor miss of the remaining prefix.

    Call this after micro-compaction or force-compaction modifies messages
    so that detect_cache_break doesn't false-positive on the resulting
    cache_read token drop.

    This also bridges a new task thread's pre-first-call gap: when the previous
    turn left a warm sibling/durable baseline, create the current thread's
    guarded placeholder so the expected post-summary read drop cannot be
    misclassified as a cross-turn re-bill.  Resets the baseline.
    """
    if not conv_id:
        return
    key = _state_key(conv_id, user_id=user_id)
    # Normal intra-thread compaction already has a state. Preserve its former
    # O(1) path and avoid a needless sibling scan / durable settings lookup.
    with _cache_lock:
        state = _cache_states.get(key)
        if state is not None:
            _apply_rewrite_notice_locked(state, intended_rewrite_index)
            state.last_update_time = time.time()
            return
    # Read before taking _cache_lock: get_prev_turn_cache_read takes the same
    # lock while scanning sibling states and may fall back to durable storage.
    cross_thread_cache_read = get_prev_turn_cache_read(
        conv_id, user_id=user_id)
    with _cache_lock:
        state, _invalidated = _claim_compaction_state_locked(
            conv_id, user_id=user_id,
            cross_thread_cache_read=cross_thread_cache_read,
            set_pending=(intended_rewrite_index is None),
        )
        if state is not None and intended_rewrite_index is not None:
            _apply_rewrite_notice_locked(state, intended_rewrite_index)


def _emit_l2_roi(conv_id: str, roi: dict, *, user_id: int,
                 cache_write_rebilled: int | None,
                 following_round: bool = False,
                 cache_read_next: int | None = None,
                 cache_uncached_next: int | None = None,
                 input_next: int | None = None,
                 turn_boundary: bool = False,
                 model: str = '',
                 now: float | None = None) -> None:
    """Emit ONE ``l2_cache_roi`` audit metric for a stashed L2 event (Rust-backed)."""
    try:
        res = _rust_call('cache.build_l2_roi_event', {
            'conv_id': conv_id,
            'roi': roi,
            'user_id': int(user_id),
            'cache_write_rebilled': int(cache_write_rebilled) if cache_write_rebilled is not None else None,
            'following_round': bool(following_round),
            'cache_read_next': int(cache_read_next) if cache_read_next is not None else None,
            'cache_uncached_next': int(cache_uncached_next) if cache_uncached_next is not None else None,
            'input_next': int(input_next) if input_next is not None else None,
            'turn_boundary': bool(turn_boundary),
            'model': str(model or ''),
            'now': float(now if now is not None else time.time()),
        })
        audit_log('l2_cache_roi', **res['details'])
        logger.info('%s', res['log_message'])
    except Exception as _roi_e:
        logger.debug('[CacheTrack] L2 ROI emit failed: %s', _roi_e)


def record_l2_compaction(
    conv_id: str, *, user_id: int, tokens_before: int, tokens_after: int,
    msgs_before: int, msgs_after: int,
) -> None:
    """Record the 'saved' half of ONE L2 (force-summary) compaction event.

    Phase-C instrumentation (measure, don't tune). The ROI of an L2 event has
    two halves separated in time:
      * SAVED   — ``tokens_before - tokens_after`` (prefix tokens the summary
                  dropped) + the ``cache_read`` that was in flight when it fired
                  (the cached prefix the bust discarded); captured HERE.
      * REBILLED — the ``cache_write`` on the FOLLOWING round (the fresh prefix
                  the summary forced to be re-written); completed in
                  ``detect_cache_break`` when that round's usage arrives.

    Stashes the saved half on ``CacheState.pending_l2_roi``; the next
    ``detect_cache_break`` pairs it with the re-billed half and emits ONE
    ``audit_log('l2_cache_roi', ...)`` with BOTH sides populated. No-op when no
    current state or cross-thread/durable warm evidence exists (cold conv —
    nothing was cached to bust, so ROI is trivially the saved tokens with zero
    re-bill). A warm sibling baseline materializes the current thread's state,
    preserving both suppression and ROI pairing when L2 runs before round 1.
    """
    if not conv_id:
        return
    # Must happen outside _cache_lock; see notify_compaction above.
    cross_thread_cache_read = get_prev_turn_cache_read(
        conv_id, user_id=user_id)
    with _cache_lock:
        state, invalidated_read = _claim_compaction_state_locked(
            conv_id, user_id=user_id,
            cross_thread_cache_read=cross_thread_cache_read)
        if state is None:
            return
        # A second L2 event in the same round-gap would clobber the first's
        # unpaired record → the first event's ROI is silently lost. Flush it
        # first (re-billed half unobserved) so it is counted, not dropped.
        if state.pending_l2_roi is not None:
            _emit_l2_roi(
                conv_id, state.pending_l2_roi, user_id=user_id,
                cache_write_rebilled=None)
            state.pending_l2_roi = None
        state.pending_l2_roi = {
            'tokens_dropped': max(0, int(tokens_before) - int(tokens_after)),
            'tokens_before': int(tokens_before),
            'tokens_after': int(tokens_after),
            'msgs_before': int(msgs_before),
            'msgs_after': int(msgs_after),
            # The cached prefix that was in flight and is now busted by the
            # summary — this read will NOT recur next round.
            'cache_read_at_event': invalidated_read,
            'event_time': time.time(),
        }


def log_round_cache_stats(
    conv_id: str,
    round_num: int,
    usage: dict | None,
    model: str,
    tid: str = '',
) -> None:
    """Log per-round cache stats at INFO level for visibility (Rust-backed)."""
    if not usage:
        return
    if is_responses_usage(usage):
        exact = reported_responses_input_usage(usage) or {}
        cache_read = exact.get('cache_read')
        if cache_read is None:
            return
        total_input = exact['input_tokens']
        cache_write = exact['cache_write']
    else:
        normalized = normalize_usage(usage)
        cache_read, cache_write = normalized['cache_read'], normalized['cache_write']
        _, total_input = split_input_tokens(usage)
    _disp = usage.get('_dispatch') if isinstance(usage, dict) else None
    msg = _rust_call('cache.format_round_cache_stats', {
        'conv_id': conv_id or '',
        'round_num': int(round_num),
        'model': model or '',
        'tid_tag': task_log_tag(tid) if tid else '',
        'total_input': int(total_input),
        'cache_read': int(cache_read),
        'cache_write': int(cache_write) if cache_write is not None else None,
        'dispatch_key': (_disp or {}).get('key', '?'),
        'retries': int((_disp or {}).get('429_retries', 0)),
        'trace_id': usage.get('trace_id', '') if isinstance(usage, dict) else '',
    })
    if msg:
        logger.info('%s', msg)

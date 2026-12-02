"""Layer 2 (manual) — user-triggered active context compaction (`/compact`, Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
import time
import uuid

from lib.log import audit_log, get_logger
from lib.agent_core.push import push_event
from lib.agent_core.store import get_conversation_store
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._archive import _archive_transcript
from lib.tasks_pkg.compaction._constants import (
    _MANUAL_COMPACT_MIN_TOKENS, _MANUAL_INTRA_TURN_HOT_ROUNDS,
    _MANUAL_RECONCILE_HARD_ITER_CAP, _MAX_PRESERVE_TURNS,
    _PRESERVE_BUDGET_RATIO, _SUMMARY_INPUT_CHAR_CAP, manual_reconcile_budget_sec,
)
from lib.tasks_pkg.compaction._layer2 import (
    _extract_current_query, _extract_objective_anchor_text,
    _extract_recently_accessed_files, _extract_summary_objective,
    _generate_query_aware_summary, _objective_anchor_index, _split_cold_rounds,
)
from lib.tasks_pkg.compaction._history import collect_history_entries, is_request_message
from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens, _get_context_limit, _usable_context
from lib.tasks_pkg.compaction._receipt import build_compaction_receipt
from lib.tasks_pkg.compaction._context_lifecycle import (
    BUSY_COMPACTION_REASON, PROTECTED_COMPACTION_SCOPES, ManualCompactionRefused,
    clear_scheduled_working_view_compaction, manual_compaction_rejection,
    schedule_working_view_compaction, scheduled_working_view_compaction,
)

logger = get_logger(__name__)
_SUMMARY_HEADER = '## 上下文已压缩（主动 /compact）'
_COMPACTION_CHANNEL = 'compaction'
_CONFIG_CHANGE_LOGGED = False


def _push_compaction(conv_id: str, payload: dict, *, user_id) -> None:
    """Best-effort push on the compaction channel (never breaks compaction)."""
    try:
        push_event(_COMPACTION_CHANNEL, conv_id, payload, user_id=user_id)
    except Exception as e:
        logger.debug('[ManualCompact] conv=%s push %s skipped: %s', conv_id if conv_id else '?', payload.get('type'), e)


def _audit_config_once() -> None:
    global _CONFIG_CHANGE_LOGGED
    if _CONFIG_CHANGE_LOGGED:
        return
    _CONFIG_CHANGE_LOGGED = True
    try:
        audit_log('config_change', change='manual_compaction_intra_turn',
                  intra_turn_hot_rounds=_MANUAL_INTRA_TURN_HOT_ROUNDS,
                  manual_compact_min_tokens=_MANUAL_COMPACT_MIN_TOKENS,
                  summary_input_char_cap=_SUMMARY_INPUT_CHAR_CAP, approved_by='user')
    except Exception as e:
        logger.debug('[ManualCompact] config_change audit skipped: %s', e)


def _project(raw_slice: list, config: dict | None = None) -> list:
    """Project a RAW message slice into api-form (READ-ONLY)."""
    from lib.tasks_pkg.conv_message_builder._transform import _transform_messages
    try:
        return _transform_messages(list(raw_slice), {})
    except Exception as e:
        logger.warning('[ManualCompact] projection failed (%d raw msgs): %s', len(raw_slice), e)
        return []


def _raw_estimate_tokens(raw_slice: list, config: dict | None = None) -> int:
    """Raw-aware token estimate for a slice of RAW conversation messages."""
    return _estimate_total_tokens(_project(raw_slice, config))


def _system_end(raw_messages: list) -> int:
    """Index just past the leading ``system`` block in the RAW list."""
    projected = [{"role": m.get("role")} if isinstance(m, dict) else None for m in raw_messages]
    return int(_rust_bridge.call("manual_system_end", {"raw_messages": projected}))


def _raw_turn_boundary(
    raw_messages: list, *, config: dict | None = None, task: dict | None = None,
    max_turns: int = _MAX_PRESERVE_TURNS, budget_tokens: int | None = None,
) -> int:
    """Preservation boundary in RAW index space (mirror of _find_turn_boundary)."""
    config = config or {}
    user_idx = [i for i, m in enumerate(raw_messages) if is_request_message(m)]
    if not user_idx:
        return len(raw_messages)
    if budget_tokens is None:
        budget_tokens = max(1, int(_usable_context(_get_context_limit(task)) * _PRESERVE_BUDGET_RATIO))
    tail_limit = max(1, int(max_turns))
    start_k = max(0, len(user_idx) - tail_limit)
    tail_starts = user_idx[start_k:]
    tail_ends = user_idx[start_k + 1:] + [len(raw_messages)]
    turn_costs = [_raw_estimate_tokens(raw_messages[s:e], config) for s, e in zip(tail_starts, tail_ends)]
    return int(_rust_bridge.call("manual_turn_boundary_from_costs", {
        "user_indices": tail_starts, "turn_costs": turn_costs,
        "total_len": len(raw_messages), "budget_tokens": int(budget_tokens), "max_turns": tail_limit,
    }))


def _complete_raw_round(round_value) -> bool:
    if not isinstance(round_value, dict):
        return False
    projected: dict = {"toolCallId": round_value.get("toolCallId"), "status": round_value.get("status")}
    if "toolContent" in round_value:
        projected["toolContent"] = "" if round_value.get("toolContent") is not None else None
    return bool(_rust_bridge.call("manual_complete_raw_round", {"round_value": projected}))


def _select_global_hot_rounds(raw_messages, *, config, budget_tokens):
    """Choose a chronological tail, charging enclosing user shells as needed."""
    prep = _rust_bridge.call("manual_prepare_global_hot_rounds", {"raw_messages": raw_messages})
    user_start = prep.get("userStart")
    if user_start is None:
        return set(), len(raw_messages)
    shells, candidates = prep["shells"], [tuple(c) for c in prep["candidates"]]
    incomplete_start = prep.get("incompleteStart")
    shell_start = min(user_start, incomplete_start) if incomplete_start is not None else user_start
    base_tokens = _raw_estimate_tokens(shells[shell_start:], config)

    def cost(descriptor):
        nonlocal shell_start
        _i, _ri, start, value = descriptor
        shell_cost = 0
        if start < shell_start:
            shell_cost = _raw_estimate_tokens(shells[start:shell_start], config)
            shell_start = start
        return shell_cost + _raw_estimate_tokens([{'role': 'assistant', 'content': '', 'toolRounds': [value]}], config)

    _, hot = _split_cold_rounds(
        candidates, _MANUAL_INTRA_TURN_HOT_ROUNDS,
        hot_budget_tokens=budget_tokens, base_tokens=base_tokens, token_cost=cost)
    boundary = min([user_start] + [d[2] for d in hot] + ([incomplete_start] if incomplete_start is not None else []))
    return {(d[0], d[1]) for d in hot}, boundary


def _collect_reserve_folds(
    reserve_raw: list, *, config: dict | None = None, hot_budget_tokens: int | None = None,
    selected_hot: set | None = None, raw_offset: int = 0,
) -> list:
    """Intra-turn fold plan for the RESERVE region."""
    if selected_hot is None:
        selected_hot, _ = _select_global_hot_rounds(reserve_raw, config=config or {}, budget_tokens=hot_budget_tokens)
        raw_offset = 0
    return list(_rust_bridge.call("manual_collect_reserve_folds", {
        "reserve_raw": reserve_raw, "selected_hot": [[a, b] for a, b in selected_hot], "raw_offset": int(raw_offset),
    }))


def plan_manual_compaction(
    raw_messages: list, *, config: dict | None = None, task: dict | None = None,
    max_turns: int | None = None, total_tokens: int | None = None,
) -> dict | None:
    """Compute the manual-compaction plan in RAW index space (pure, no DB/LLM)."""
    config = config or {}
    resolved_max = _MAX_PRESERVE_TURNS if max_turns is None else max(1, int(max_turns))
    if total_tokens is None:
        total_tokens = _raw_estimate_tokens(raw_messages, config)
    if total_tokens < _MANUAL_COMPACT_MIN_TOKENS:
        return None
    preserve_budget_tokens = max(1, int(_usable_context(_get_context_limit(task)) * _PRESERVE_BUDGET_RATIO))
    selected_hot, hot_boundary = _select_global_hot_rounds(raw_messages, config=config, budget_tokens=preserve_budget_tokens)
    boundary = min(
        _raw_turn_boundary(raw_messages, config=config, task=task, max_turns=resolved_max, budget_tokens=preserve_budget_tokens),
        hot_boundary,
    )
    assembled = _rust_bridge.call("manual_assemble_plan", {
        "raw_messages": raw_messages, "boundary": int(boundary), "selected_hot": [[a, b] for a, b in selected_hot],
    })
    if assembled is None:
        return None
    reserve_raw = list(raw_messages[boundary:])
    system_raw = [raw_messages[k] for k in assembled["system_indices"]]
    if assembled["mode"] == "turns":
        anchor_idx = assembled.get("anchor_idx")
        return {
            'mode': 'turns', 'system_end': int(assembled['system_end']), 'boundary': int(assembled['boundary']),
            'anchor_msg': raw_messages[anchor_idx] if anchor_idx is not None else None,
            'retained_users': [raw_messages[k] for k in assembled['retained_user_indices']],
            'old_raw': [raw_messages[k] for k in assembled['old_indices']],
            'reserve_raw': reserve_raw, 'system_raw': system_raw, 'intra_folds': list(assembled['intra_folds']),
        }
    return {
        'mode': 'intra_turn', 'system_end': int(assembled['system_end']), 'boundary': int(assembled['boundary']),
        'anchor_msg': None, 'old_raw': [], 'reserve_raw': reserve_raw, 'system_raw': system_raw,
        'intra_folds': list(assembled['intra_folds']),
    }


def _build_summary_message(summary_text: str, *, archive_id: str | None, tokens_after: int) -> dict:
    """Build the C1 summary message."""
    now = time.time()
    return dict(_rust_bridge.call("manual_build_summary_message", {
        "summary_text": summary_text, "summary_header": _SUMMARY_HEADER,
        "archive_id": archive_id, "tokens_after": int(tokens_after or 0),
        "ts_sec": int(now), "ts_ms": int(now * 1000),
    }))


def apply_manual_compaction(
    raw_messages: list, plan: dict, summary_text: str, *,
    archive_id: str | None = None, tokens_after: int = 0,
) -> list:
    """Rebuild the RAW message list from a plan + summary (pure)."""
    summary_msg = _build_summary_message(summary_text, archive_id=archive_id, tokens_after=tokens_after)
    reserve = [dict(m) for m in plan['reserve_raw']]
    for fold in plan.get('intra_folds', []):
        heavy = reserve[fold['asst_idx']]
        heavy['toolRounds'] = list(fold['hot_rounds'])
        heavy['_intraTurnFolded'] = len(fold['cold_rounds'])
    anchor_block = [plan['anchor_msg']] if plan.get('anchor_msg') is not None else []
    retained_ids = {id(m) for m in (list(plan['system_raw']) + anchor_block + list(plan.get('retained_users') or []))}
    retained_prefix = [m for m in raw_messages if id(m) in retained_ids]
    return retained_prefix + [summary_msg] + reserve


def _msgs_fingerprint(msgs: list) -> str:
    """Stable byte-image of a message slice for conflict detection."""
    try:
        return str(_rust_bridge.call("manual_msgs_fingerprint", {"msgs": msgs}))
    except TypeError:
        import json
        return str(_rust_bridge.call("manual_msgs_fingerprint", {"msgs": json.loads(json.dumps(msgs, ensure_ascii=False, default=str))}))


def _fold_watermark(plan: dict) -> int:
    """Highest RAW index the compaction READS/FOLDS (exclusive upper bound)."""
    return int(_rust_bridge.call("manual_fold_watermark", {
        "boundary": int(plan["boundary"]),
        "intra_folds": [{"asst_idx": int(f["asst_idx"])} for f in plan.get("intra_folds", [])],
    }))


def _schedule_protected(conv_id, *, store, user_id, rejection):
    return _schedule_working_view(
        conv_id, store=store, user_id=user_id, reason=rejection, protection=PROTECTED_COMPACTION_SCOPES[rejection])


def _wake_live_tasks(conv_id, *, user_id, request_id=''):
    from lib.tasks_pkg.compaction._pipeline import applies_scheduled_compaction
    from lib.tasks_pkg.manager import hint_scheduled_compaction
    return hint_scheduled_compaction(conv_id, user_id=user_id, eligible=applies_scheduled_compaction, request_id=request_id)


def _schedule_working_view(conv_id, *, store, user_id, reason, protection):
    """Record the durable marker, then wake live tasks that can apply it."""
    marker = schedule_working_view_compaction(conv_id, store=store, user_id=user_id, reason=reason)
    if marker is None:
        return {'ok': False, 'error': 'turn_protocol_unsupported'}
    woken, _claimed = _wake_live_tasks(conv_id, user_id=user_id)
    logger.info('[ManualCompact] conv=%s working-view compaction scheduled request=%s created=%s reason=%s woken=%d',
                conv_id, marker['requestId'][:8], marker['created'], reason, woken)
    return {
        'ok': True, 'scheduled': True, 'alreadyScheduled': not marker['created'],
        'requestId': marker['requestId'], 'requestedAt': marker['requestedAt'],
        'protection': protection, 'appliesAt': 'next_model_call' if woken else 'next_reply',
    }


def schedule_busy_compaction(conv_id: str, *, user_id, store=None):
    """Schedule an ordinary conversation's compaction while a task runs."""
    return _schedule_working_view(
        conv_id, store=store or get_conversation_store(), user_id=user_id, reason=BUSY_COMPACTION_REASON, protection=None)


def cancel_scheduled_compaction(conv_id: str, *, user_id, request_id: str, store=None):
    """Withdraw exactly ``request_id`` before a model call applies it."""
    store = store or get_conversation_store()
    cancelled = clear_scheduled_working_view_compaction(conv_id, store=store, user_id=user_id, request_id=request_id)
    _woken, applying = _wake_live_tasks(conv_id, user_id=user_id, request_id=request_id)
    logger.info('[ManualCompact] conv=%s scheduled compaction %s cancel: cancelled=%s applying=%s',
                conv_id, request_id[:8], cancelled, applying)
    return {'ok': True, 'cancelled': cancelled, 'applying': applying}


def _retire_superseded_schedule(conv_id, *, store, user_id):
    try:
        marker = scheduled_working_view_compaction(conv_id, store=store, user_id=user_id)
        if marker:
            clear_scheduled_working_view_compaction(conv_id, store=store, user_id=user_id, request_id=marker['requestId'])
    except Exception as exc:
        logger.warning('[ManualCompact] conv=%s superseded schedule kept: %s', conv_id, type(exc).__name__)


def schedule_protected_compaction(conv_id: str, *, user_id, messages=(), store=None):
    """Schedule a protected conversation's compaction; None keeps the manual rewrite."""
    store = store or get_conversation_store()
    rejection = manual_compaction_rejection(conv_id, store=store, user_id=user_id, messages=messages)
    if rejection is None:
        return None
    if rejection not in PROTECTED_COMPACTION_SCOPES:
        return {'ok': False, 'error': rejection}
    return _schedule_protected(conv_id, store=store, user_id=user_id, rejection=rejection)


def compact_conversation_now(
    conv_id: str, *, user_id, config: dict | None = None,
    task: dict | None = None, keep_recent_turns: int | None = None,
) -> dict:
    """User-triggered persistent compaction via atomic ``turn.compact`` CAS."""
    config = config or {}
    log_id = conv_id if conv_id else '?'
    _audit_config_once()
    store = get_conversation_store()
    loaded = store.load_transcript(conv_id, user_id=user_id)
    if loaded is None:
        logger.warning('[ManualCompact] conv=%s not found', log_id)
        return {'ok': False, 'error': 'not_found'}
    raw_messages, _updated_at, _load_rev = loaded

    scheduled = schedule_protected_compaction(conv_id, user_id=user_id, messages=raw_messages, store=store)
    if scheduled is not None:
        return scheduled
    if raw_messages and not all(isinstance(m, dict) and bool(m.get('_turnId')) for m in raw_messages):
        logger.error('[ManualCompact] conv=%s transcript contains a row without turn identity', log_id)
        return {'ok': False, 'error': 'turn_protocol_unsupported'}

    full_api = _project(raw_messages, config)
    tokens_before = _estimate_total_tokens(full_api)
    plan = plan_manual_compaction(raw_messages, config=config, task=task, max_turns=keep_recent_turns, total_tokens=tokens_before)
    if plan is None:
        logger.info('[ManualCompact] conv=%s nothing to compact (%d msgs)', log_id, len(raw_messages))
        return {'ok': False, 'error': 'nothing_to_compact'}

    boundary = plan['boundary']
    watermark = _fold_watermark(plan)
    folded_prefix_fp = _msgs_fingerprint(raw_messages[:watermark])
    human_steering_fp = _msgs_fingerprint([m for m in raw_messages if is_request_message(m)])
    objective_applied, msgs_before = False, len(raw_messages)

    archive_id = _archive_transcript(
        conv_id, raw_messages, user_id=user_id, trigger='manual', task=task, round_num=0,
        tokens_before=int(tokens_before), msgs_before=int(msgs_before), reason='manual /compact', emit_event=False)

    fold_input = list(plan.get('old_raw') or [])
    for fold in plan.get('intra_folds', []):
        fold_input.append({'role': 'assistant', 'content': '', 'toolRounds': list(fold['cold_rounds'])})
    old_api = _project(fold_input, config)
    current_query = _extract_current_query(_project(plan['reserve_raw'], config))
    anchor_text = _extract_objective_anchor_text(full_api)
    _folded_rounds = sum(len(f['cold_rounds']) for f in plan.get('intra_folds', []))
    _preserved_turns = sum(1 for m in plan.get('reserve_raw', []) if isinstance(m, dict) and m.get('role') == 'user')
    recent_files = _extract_recently_accessed_files(full_api)
    _summary_usage: dict = {}
    _summarize_ms, _turn_diff_included, continuity_digest = 0.0, False, ''

    def _manual_receipt(status: str, *, summary_value: str = '', summary_generated: bool = False,
                        outcome_reason: str = '', reconcile_attempts: int = 0) -> dict:
        return build_compaction_receipt(
            trigger='manual', status=status, strategy='selective_summary', implementation='model_summary',
            mode=plan.get('mode') or 'turns',
            continuation_format='durable_summary_turn' if status == 'completed' else 'none',
            summary_generated=summary_generated, summary_text=summary_value, continuity_digest=continuity_digest,
            summary_usage=_summary_usage, summary_duration_ms=_summarize_ms, summarized_messages=len(old_api),
            preserved_turns=_preserved_turns, folded_tool_rounds=_folded_rounds,
            objective_anchored=plan.get('anchor_msg') is not None, durable_objective_applied=objective_applied,
            retained_user_messages=len(plan.get('retained_users') or []), recent_files=recent_files,
            turn_diff_included=_turn_diff_included, reconcile_attempts=reconcile_attempts, outcome_reason=outcome_reason,
        )

    _push_compaction(conv_id, {'type': 'summary_start', 'archiveId': archive_id}, user_id=user_id)

    def _on_summary_delta(chunk: str) -> None:
        _push_compaction(conv_id, {'type': 'summary_delta', 'text': chunk, 'archiveId': archive_id}, user_id=user_id)

    _summarize_t0 = time.monotonic()
    summary_text = _generate_query_aware_summary(
        old_api, current_query, '[ManualCompact]', conv_id=conv_id, task=task,
        on_delta=_on_summary_delta, usage_out=_summary_usage, anchor_text=anchor_text, source_messages=full_api)
    _summarize_ms = (time.monotonic() - _summarize_t0) * 1000
    logger.info('[ManualCompact] conv=%s summary LLM call: %.0f ms  (fold_msgs=%d, fold_tokens≈%d)',
                log_id, _summarize_ms, len(old_api), _estimate_total_tokens(old_api))
    if not summary_text:
        logger.warning('[ManualCompact] conv=%s summary generation failed — leaving conversation intact', log_id)
        failure_receipt = _manual_receipt('failed', outcome_reason='summary_failed')
        if archive_id is not None:
            try:
                store.update_archive_summary(archive_id, '', int(tokens_before), int(msgs_before), user_id=user_id, receipt=failure_receipt)
            except Exception as e:
                logger.debug('[ManualCompact] failed receipt update skipped: %s', e)
        _push_compaction(conv_id, {'type': 'summary_failed', 'archiveId': archive_id, 'receipt': failure_receipt}, user_id=user_id)
        return {'ok': False, 'error': 'summary_failed', 'archiveId': archive_id, 'receipt': failure_receipt}

    if recent_files:
        file_list = '\n'.join(f'  - {f}' for f in recent_files)
        summary_text += f'\n\n### Recently Accessed Files\nUse read_files to review current state if needed:\n{file_list}'
    try:
        from lib.tasks_pkg.commit_round._turn_diff import build_turn_diff_block
        _diff_block = build_turn_diff_block(task, config.get('projectPath') or '', config.get('projectPaths') or None)
        if _diff_block:
            summary_text += f'\n\n{_diff_block}'
            _turn_diff_included = True
    except Exception as e:
        logger.debug('[ManualCompact] turn-diff block failed: %s', e)

    from lib.tasks_pkg.compaction._continuity import attach_continuity
    archive_summary_text = summary_text
    summary_text, continuity_digest = attach_continuity(summary_text, old_api, task)

    def _settle_aborted_archive(outcome_reason: str, attempts: int) -> dict:
        receipt = _manual_receipt('aborted', summary_value=summary_text, summary_generated=True,
                                  outcome_reason=outcome_reason, reconcile_attempts=attempts)
        if archive_id is not None:
            try:
                store.update_archive_summary(archive_id, archive_summary_text, int(tokens_before), int(msgs_before), user_id=user_id, receipt=receipt)
            except Exception as e:
                logger.debug('[ManualCompact] aborted receipt update skipped: %s', e)
        _push_compaction(conv_id, {'type': 'summary_failed', 'archiveId': archive_id, 'reason': outcome_reason, 'receipt': receipt}, user_id=user_id)
        return receipt

    budget_sec = manual_reconcile_budget_sec()
    deadline = time.monotonic() + budget_sec
    new_messages, tokens_after, msgs_after, reduction_pct, attempts = None, 0, 0, 0.0, 0
    compact_command_root = str(uuid.uuid4())
    while True:
        if task and task.get('aborted'):
            return {'ok': False, 'error': 'aborted', 'archiveId': archive_id, 'receipt': _settle_aborted_archive('aborted', attempts)}
        attempts += 1
        reloaded = store.load_transcript(conv_id, user_id=user_id)
        if reloaded is None:
            logger.warning('[ManualCompact] conv=%s vanished during compaction (archive %s kept)', log_id, archive_id)
            return {'ok': False, 'error': 'not_found', 'archiveId': archive_id, 'receipt': _settle_aborted_archive('conversation_not_found', attempts)}
        cur_messages, _cur_updated_at, cur_rev = reloaded
        if _msgs_fingerprint(cur_messages[:watermark]) != folded_prefix_fp:
            logger.warning('[ManualCompact] conv=%s folded region changed — aborting stale (archive %s kept)', log_id, archive_id)
            return {'ok': False, 'error': 'stale', 'archiveId': archive_id, 'receipt': _settle_aborted_archive('folded_region_changed', attempts)}

        plan_current = {**plan, 'reserve_raw': list(cur_messages[boundary:])}
        new_messages = apply_manual_compaction(cur_messages, plan_current, summary_text, archive_id=archive_id, tokens_after=0)
        tokens_after, msgs_after = _raw_estimate_tokens(new_messages, config), len(new_messages)
        stamped = _rust_bridge.call('manual_stamp_summary_stats', {
            'messages': new_messages, 'tokens_before': int(tokens_before), 'tokens_after': int(tokens_after),
            'msgs_before': int(msgs_before), 'msgs_after': int(msgs_after), 'folded_rounds': int(_folded_rounds),
        })
        new_messages, reduction_pct = list(stamped['messages']), float(stamped['reductionPct'])
        if task and task.get('aborted'):
            return {'ok': False, 'error': 'aborted', 'archiveId': archive_id, 'receipt': _settle_aborted_archive('aborted', attempts)}
        try:
            affected = store.compact_turn_transcript(
                conv_id, cur_messages, new_messages, cur_rev,
                command_id=f'manual-compact:{conv_id}:{compact_command_root}:{cur_rev}', user_id=user_id)
        except ManualCompactionRefused as exc:
            receipt = _settle_aborted_archive(exc.reason, attempts)
            if exc.reason in PROTECTED_COMPACTION_SCOPES:
                return {**_schedule_protected(conv_id, store=store, user_id=user_id, rejection=exc.reason),
                        'archiveId': archive_id, 'receipt': receipt}
            return {'ok': False, 'error': exc.reason, 'archiveId': archive_id, 'receipt': receipt}
        if affected:
            break
        if time.monotonic() >= deadline or attempts >= _MANUAL_RECONCILE_HARD_ITER_CAP:
            logger.warning('[ManualCompact] conv=%s CAS lost %d× within %.1fs budget — aborting stale (archive %s kept)',
                           log_id, attempts, budget_sec, archive_id)
            return {'ok': False, 'error': 'stale', 'archiveId': archive_id, 'receipt': _settle_aborted_archive('reconcile_budget_exhausted', attempts)}
        logger.info('[ManualCompact] conv=%s reload→CAS raced (attempt %d, %.2fs left)', log_id, attempts, max(0.0, deadline - time.monotonic()))

    if _msgs_fingerprint([m for m in cur_messages if is_request_message(m)]) == human_steering_fp:
        try:
            from lib.goal_runs.run_pins import update_objective_from_receipt as _update_objective_from_receipt
            objective = _extract_summary_objective(summary_text)
            _update_objective_from_receipt(conv_id, objective, user_id=user_id)
            objective_applied = bool(objective)
        except Exception as e:
            logger.debug('[ManualCompact] objective pin update skipped: %s', e)

    receipt = _manual_receipt('completed', summary_value=summary_text, summary_generated=True, reconcile_attempts=attempts)
    if archive_id is not None:
        try:
            store.update_archive_summary(archive_id, archive_summary_text, int(tokens_after), int(msgs_after),
                                         user_id=user_id, receipt=receipt, post_messages=deepcopy(new_messages))
        except Exception as e:
            logger.debug('[ManualCompact] archive row update failed: %s', e)
    try:
        store.notify_conversation_changed(conv_id, user_id=user_id)
    except Exception as e:
        logger.debug('[ManualCompact] conv=%s conv-changed notify skipped: %s', log_id, e)

    audit_log('manual_compaction', conv_id=conv_id, archive_id=archive_id,
              tokens_before=int(tokens_before), tokens_after=int(tokens_after),
              msgs_before=int(msgs_before), msgs_after=int(msgs_after))
    logger.info('[ManualCompact] conv=%s DONE  tokens: %d → %d (%.0f%%)  msgs: %d → %d  archive=%s',
                log_id, tokens_before, tokens_after, reduction_pct, msgs_before, msgs_after, archive_id)
    _retire_superseded_schedule(conv_id, store=store, user_id=user_id)
    stats = {
        'archiveId': archive_id, 'tokensBefore': int(tokens_before), 'tokensAfter': int(tokens_after),
        'tokenCountKind': 'estimated', 'msgsBefore': int(msgs_before), 'msgsAfter': int(msgs_after),
        'reductionPct': reduction_pct, 'receipt': receipt,
    }
    _push_compaction(conv_id, {'type': 'summary_done', **stats}, user_id=user_id)
    return {'ok': True, **stats, 'summaryPreview': summary_text[:500]}

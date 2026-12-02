"""Layer 1 — micro_compact orchestration shell (Rust-backed)."""

import copy
import time

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
import lib.tasks_pkg.compaction._constants as compaction_constants

logger = get_logger(__name__)


def _sent_step_boundary(messages: list, sent_count: int, step_names: list, *,
                        conv_id: str, task: dict | None, constants) -> tuple[int, int | None]:
    """Return ``(cache_prefix_count, rewrite_from)`` inside the previous request."""
    step_start = _rust_bridge.call('layer1_sent_step_start', {
        'roles': [str(m.get('role') or '') if isinstance(m, dict) else '' for m in messages[:sent_count]],
        'sent_count': int(sent_count),
    })
    if step_start is None:
        return sent_count, None
    step_start = int(step_start)
    from lib.tasks_pkg.compaction._steps import CompactionContext, run_steps
    candidate = [dict(m) for m in messages[:step_start]] + copy.deepcopy(messages[step_start:])
    run_steps(step_names, CompactionContext(
        messages=candidate, conv_id=conv_id, task=task, constants=constants,
        cache_prefix_count=step_start, dry_run=True))
    if candidate[step_start:sent_count] == messages[step_start:sent_count]:
        return sent_count, None

    from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
    from lib.tasks_pkg.compaction._cache_economics import _main_route, sent_step_rewrite_economics
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens, estimate_msg_tokens_for_model
    model = _main_route(task or {})[0]
    before = sum(estimate_msg_tokens_for_model(m, model) for m in messages[step_start:sent_count])
    after = sum(estimate_msg_tokens_for_model(m, model) for m in candidate[step_start:sent_count])
    verdict = sent_step_rewrite_economics(
        task, tokens_before=before, tokens_after=after, prompt_tokens=_estimate_total_tokens(messages))
    priced = str(_rust_bridge.call('layer1_format_verdict', {'verdict': verdict}))
    logger.info('[L1] conv=%s sent-step edit %s: msgs[%d:%d] ~%d -> ~%d tokens; %s',
                _log_id(conv_id), 'admitted' if verdict['admitted'] else 'refused',
                step_start, sent_count, before, after, priced)
    return (step_start, step_start) if verdict['admitted'] else (sent_count, None)


def micro_compact(messages: list, conv_id: str = '', task: dict | None = None, **kwargs) -> int:
    """Compress cold tool results and strip old thinking/images (zero LLM cost)."""
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key
    conv_id = compaction_owner_key(task, conv_id)
    owner_id = None
    if task is not None:
        from lib.tasks_pkg.manager import task_user_id
        owner_id = task_user_id(task)

    round_by_call_id = None
    emitted_count = failed_count = 0
    event_elapsed, started_at = 0.0, time.monotonic()

    def _stamp_l1(msg: dict, before_chars: int, after_chars: int) -> None:
        nonlocal round_by_call_id, emitted_count, failed_count, event_elapsed
        if kwargs.get('_dry_run', False):
            return
        tc_id = msg.get('tool_call_id', '')
        if not tc_id or task is None:
            return
        if round_by_call_id is None:
            round_by_call_id = {}
            for row in task.get('toolRounds') or ():
                if isinstance(row, dict):
                    round_by_call_id.setdefault(str(row.get('toolCallId') or ''), row)
        round_entry = round_by_call_id.get(str(tc_id), {})
        try:
            from lib.token_counter import count_text
            tool_tokens = count_text(
                msg.get('content', '') if isinstance(msg.get('content'), str) else str(msg.get('content', '')),
                model=task.get('model', '') if task else '')
        except Exception as _e:
            logger.debug('[L1] count_text failed for tc_id=%s: %s', tc_id, _e)
            tool_tokens = max(1, after_chars // 4)
        event_started_at = time.monotonic()
        try:
            from lib.agent_core.events import EventType, build_event
            from lib.tasks_pkg.manager import append_event
            _placeholder = msg.get('content', '') if isinstance(msg.get('content'), str) else ''
            append_event(task, build_event(
                EventType.TOOL_COMPACTED, roundNum=round_entry.get('roundNum'), toolCallId=tc_id,
                toolName=round_entry.get('toolName', ''), compactionLayer='L1',
                compactedFromChars=before_chars, compactedToChars=after_chars,
                toolTokens=tool_tokens, compactedContent=_placeholder))
            emitted_count += 1
            logger.debug('[L1] tool_compacted emitted: tc_id=%s tool=%s round=%s %dch→%dch (-%.0f%%)',
                         tc_id or '?', round_entry.get('toolName', '?'), round_entry.get('roundNum'),
                         before_chars, after_chars, (1 - after_chars / before_chars) * 100 if before_chars else 0)
        except Exception as _ev_err:
            failed_count += 1
            logger.warning('[L1] tool_compacted SSE emit failed: tc_id=%s tool=%s round=%s err=%s',
                           tc_id or '?', round_entry.get('toolName', '?'), round_entry.get('roundNum'), _ev_err)
        finally:
            event_elapsed += max(0.0, time.monotonic() - event_started_at)

    ignore_cache_prefix, dry_run = bool(kwargs.get('ignore_cache_prefix', False)), bool(kwargs.get('_dry_run', False))
    idle_activity, cold_route = 0, False
    if not ignore_cache_prefix and not dry_run and task is not None:
        from lib.tasks_pkg.compaction._idle import idle_l1_activity
        idle_activity = idle_l1_activity(task, now=time.time())
        if idle_activity:
            ignore_cache_prefix = True
        else:
            from lib.tasks_pkg.compaction._cache_evidence import current_route_cache_cold
            if current_route_cache_cold(task):
                cold_route = ignore_cache_prefix = True

    sent_count = 0
    if conv_id and not ignore_cache_prefix:
        try:
            from lib.tasks_pkg.cache_tracking._prefix import get_cache_prefix_count
            sent_count = get_cache_prefix_count(conv_id, user_id=owner_id, current_msg_count=len(messages))
        except Exception as e:
            logger.debug('[Compaction] cache_tracking not available: %s', e)
    restored_count = ((task or {}).get('config') or {}).get('_modelReplayProtectedCount')
    restored_count = max(0, min(restored_count, len(messages))) if (not ignore_cache_prefix and type(restored_count) is int) else 0
    sent_count = min(sent_count, len(messages))

    from lib.tasks_pkg.compaction._steps import CompactionContext, make_constants, run_steps
    import lib.tasks_pkg.compaction._builtin_steps  # noqa: F401

    step_names = _rust_bridge.call('layer1_default_steps', {
        'explicit_steps': kwargs.get('steps'),
        'enable_paired': bool(kwargs.get('enable_paired_assistant_compact', False)),
        'enable_assistant': bool(kwargs.get('enable_assistant_compact', False)),
    })
    constants = make_constants(compaction_constants, kwargs.get('constant_overrides'))
    cache_prefix_count, rewrite_from = max(sent_count, restored_count), None
    if sent_count > restored_count and not dry_run:
        cache_prefix_count, rewrite_from = _sent_step_boundary(
            messages, sent_count, step_names, conv_id=conv_id, task=task, constants=constants)
        if rewrite_from is not None and rewrite_from < restored_count:
            cache_prefix_count, rewrite_from = sent_count, None
    sent_step = copy.deepcopy(messages[rewrite_from:sent_count]) if rewrite_from is not None else None

    ctx = CompactionContext(
        messages=messages, conv_id=conv_id, task=task, constants=constants,
        cache_prefix_count=cache_prefix_count, ignore_cache_prefix=ignore_cache_prefix,
        keep_refetched_results=bool(kwargs.get('keep_refetched_results', False)),
        dry_run=dry_run, stamp_fn=_stamp_l1)
    tokens_saved = run_steps(step_names, ctx)

    if idle_activity and not task.get('aborted'):
        task['_lastIdleL1ActivityAtMs'] = idle_activity
        if tokens_saved > 0:
            task.pop('_compactionCacheObservation', None)
            try:
                from lib.tasks_pkg.cache_tracking._roi import notify_compaction
                notify_compaction(conv_id, user_id=owner_id, intended_rewrite_index=0)
            except Exception as exc:
                logger.debug('[L1] idle cache notification failed: %s', exc)
            logger.info('[L1] conv=%s cloud idle policy saved ~%d tokens', conv_id, tokens_saved)
    elif cold_route and tokens_saved > 0 and not task.get('aborted'):
        try:
            from lib.tasks_pkg.cache_tracking._roi import notify_compaction
            notify_compaction(conv_id, user_id=owner_id, intended_rewrite_index=0)
        except Exception as exc:
            logger.debug('[L1] cold-route cache notification failed: %s', exc)
        logger.info('[L1] conv=%s cold-route cleanup saved ~%d tokens', conv_id, tokens_saved)

    if sent_step is not None and messages[rewrite_from:sent_count] != sent_step:
        try:
            from lib.tasks_pkg.cache_tracking._roi import notify_compaction
            notify_compaction(conv_id, user_id=owner_id, intended_rewrite_index=rewrite_from)
        except Exception as exc:
            logger.debug('[L1] cache notification failed: %s', exc)

    if not (task or {}).get('aborted'):
        from lib.tasks_pkg.context_composer.checklist import carry_checklist_through_compaction
        carry_checklist_through_compaction(messages, task, protected_count=cache_prefix_count)
    if emitted_count or failed_count:
        logger.info('[L1] evidence task=%s emitted=%d failed=%d event_ms=%.1f total_ms=%.1f',
                    str(task.get('id') or '?') if task else '?', emitted_count, failed_count,
                    event_elapsed * 1000, max(0.0, time.monotonic() - started_at) * 1000)
    return tokens_saved

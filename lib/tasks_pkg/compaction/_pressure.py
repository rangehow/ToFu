"""One bounded L1 candidate before L2, sharing its target and cache economics.

Normal L1 never edits a warm prefix. Under pressure this owner tries a
non-tool reduction first: retiring superseded managed snapshots preserves
every tool result and avoids rewriting cold execution evidence; only if that
cannot reach the target does it rewrite cold tool results. Adoption requires
resolving the target and repaying the suffix the break invalidates, or safety
requires the space. A rejected candidate changes no messages/events/cache
state. No LLM, durable reads, or new cache.
"""

from copy import deepcopy

from lib.log import audit_log, get_logger

logger = get_logger(__name__)


def retain_oversized_tool_batch(messages, task, *, target_tokens,
                                schema_tokens, measure) -> bool:
    """Shrink unconsumed observations only after retaining their exact bytes.

    This mandatory path keeps the assistant call and every result in place.
    Failed retention, incomplete batches, cancellation and an overfull candidate
    leave the live prompt untouched. Durable tool history is never rewritten.
    """
    if not isinstance(task, dict) or task.get('aborted'):
        return False
    from lib.tasks_pkg.manager import task_user_id
    from lib.tasks_pkg.compaction._layer2._anchor import _apiform_tool_rounds
    from lib.tool_results.tool_history_pairing import adjacent_tool_call_result_pairs
    from lib.tasks_pkg.compaction._budget import enforce_round_aggregate_budget_v2
    from lib.tools.result_value import TrustedResultText
    import json

    spans = _apiform_tool_rounds(messages)
    if not spans:
        return False
    start, end = spans[-1]
    calls = messages[start].get('tool_calls') or []
    if len(adjacent_tool_call_result_pairs(messages[start:end])) != len(calls):
        return False
    try:
        owner = task_user_id(task)
    except (ValueError, TypeError):
        return False
    functions = {call['id']: call.get('function', {}).get('name', '') for call in calls}
    rows = list(task.get('_checkpointToolRounds') or ()) + list(task.get('toolRounds') or ())
    results, origins = {}, {}
    for index in range(start + 1, end):
        message = messages[index]
        content = message.get('content')
        if not isinstance(content, str):
            # Images and opaque provider state retain their ordinary boundary.
            return False
        call_id = message.get('tool_call_id')
        row = next((row for row in reversed(rows) if isinstance(row, dict)
                    and row.get('toolCallId') == call_id
                    and content in (row.get('toolContent'), row.get('toolModelContent'))), {})
        evidence = row.get('toolResultEvidence') or {}
        if (isinstance(evidence, dict)
                and evidence.get('resultContractVersion') == 'tofu.tool-result/v2'):
            # Only executor-owned metadata can authorize an existing envelope.
            try:
                value = json.loads(content)
                import re
                ref = evidence.get('artifactRef')
                if (isinstance(value, dict) and isinstance(ref, str)
                        and re.fullmatch(r'tool-result:[0-9a-f]{64}', ref)
                        and value.get('artifactRef') == ref):
                    content = TrustedResultText(content, envelope=True)
            except ValueError:
                pass
        key = str(index)
        origins[key] = row
        results[key] = (content, functions.get(call_id, ''), str(call_id or ''))
    budget = max(1, (int(target_tokens) - int(schema_tokens)) // 4)
    reduced = enforce_round_aggregate_budget_v2(
        results, user_id=owner, model=str((task.get('config') or {}).get('model') or ''),
        token_budget=budget, require_retention=True,
        recovery_by_call_id={key: {'policy': 'artifact'} for key in results})
    candidate = deepcopy(messages)
    for key, (content, _, _) in reduced.items():
        if (origins[key].get('status') in {'error', 'failed'}
                and content != messages[int(key)]['content']):
            value = json.loads(content)
            value.update(status='error', executionStatus='error')
            content = json.dumps(value, ensure_ascii=False)
        candidate[int(key)]['content'] = content
    if candidate == messages or task.get('aborted'):
        return False
    after = measure(candidate)
    if after > target_tokens or task.get('aborted'):
        return False
    messages[:] = candidate
    task['_lastRetainedToolBatch'] = {
        'targetTokens': int(target_tokens), 'candidateTokens': int(after),
        'results': end - start - 1,
    }
    return True


def try_pressure_l1(messages, task, *, target_tokens, total_tokens,
                    schema_tokens=0, mandatory=False, round_num=0,
                    remaining_api_rounds=None, measure=None) -> bool:
    if total_tokens <= target_tokens or (task or {}).get('aborted'):
        return False
    has_tools = any(message.get('role') == 'tool' for message in messages)
    if not has_tools and not any(message.get('_contextComposer') for message in messages):
        return False
    from lib.context_experiment_flags import normalize_context_experiment_flags
    if normalize_context_experiment_flags(
            (task or {}).get('config') or {})['compaction']['evidenceLedger']:
        # This opt-in transform writes recovery artifacts. A speculative
        # candidate cannot promise its final reference bytes without I/O;
        # retain the existing L2 path instead of producing speculative files.
        return False
    from lib.tasks_pkg.compaction._layer1 import micro_compact
    from lib.tasks_pkg.compaction._tokens import (
        _count_tokens_authoritative, _estimate_total_tokens)
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key
    from lib.tasks_pkg.compaction._constants import (
        MICRO_HOT_TAIL_TOKENS, _AUTO_COMPACT_MIN_REDUCTION_RATIO)
    from lib.tasks_pkg.context_composer import compact_context_snapshots

    def _first_change(before, after):
        """Index of the first changed message and the tokens before it.

        Those leading tokens stay byte-identical, so the provider reads them
        back from its cache; only the suffix after the index is written.
        """
        index = next((i for i, (old, new) in enumerate(zip(before, after))
                      if old != new), min(len(before), len(after)))
        return index, _estimate_total_tokens(before[:index])

    def _accepts(after, *, rewrite_from_tokens, reduction_floor):
        if after > target_tokens or after >= total_tokens:
            return False, None
        if reduction_floor and ((total_tokens - after) / max(1, total_tokens)
                                < _AUTO_COMPACT_MIN_REDUCTION_RATIO):
            return False, None
        payback = None
        if not mandatory:
            from lib.tasks_pkg.compaction._cache_economics import (
                _proactive_cache_economics, _proactive_payback_policy)
            economics = _proactive_cache_economics(
                task, tokens_before=total_tokens, candidate_tokens=after,
                rewrite_from_tokens=rewrite_from_tokens)
            horizon, _ = _proactive_payback_policy(
                task, current_round=round_num,
                remaining_api_rounds=remaining_api_rounds)
            payback = economics['payback_rounds']
            if economics['warm_prefix_tokens'] > 0 and payback > horizon:
                return False, payback
        return True, payback

    def _measure_candidate(candidate):
        if measure is not None:
            return measure(candidate)
        # The caller's exact tool surface may not yet be in the task counter.
        # Never under-budget a candidate on that account.
        return max(_count_tokens_authoritative(candidate, task)[0],
                   _estimate_total_tokens(candidate) + schema_tokens)

    def _publish(*, first_change, after, mode, payback):
        owner = compaction_owner_key(task)
        if owner and task is not None:
            try:
                from lib.tasks_pkg.manager import task_user_id
                from lib.tasks_pkg.cache_tracking._roi import notify_compaction
                notify_compaction(owner, user_id=task_user_id(task),
                                  intended_rewrite_index=first_change)
            except Exception as exc:
                # Cache-break diagnostics cannot roll back an accepted projection.
                logger.debug('[PressureL1] cache notification failed: %s', exc)
        if task is not None:
            task.pop('_autoCompactRetryAfterTokens', None)
            task.pop('_autoCompactRetryWitness', None)
        stable_prefix = _estimate_total_tokens(messages[:first_change])
        evidence = dict(round=int(round_num or 0), mandatory=bool(mandatory),
                        beforeTokens=int(total_tokens),
                        candidateTokens=int(after),
                        targetTokens=int(target_tokens), accepted=True,
                        mode=mode, rewriteFromIndex=int(first_change),
                        stablePrefixTokens=int(stable_prefix),
                        rewriteTokens=int(max(0, after - stable_prefix)))
        if payback is not None and payback != float('inf'):
            evidence['paybackRounds'] = payback
        if task is not None:
            task['_lastPressureL1'] = evidence
        # One grep-able line per accepted rewrite: its cost is the invalidated
        # suffix, so the ordinary log can report it without the summary ledger.
        logger.info('[PressureL1] conv=%s mode=%s before=%d after=%d '
                    'stable=%d rewrite=%d target=%d',
                    owner or '?', mode, int(total_tokens), int(after),
                    int(stable_prefix), int(max(0, after - stable_prefix)),
                    int(target_tokens))
        try:
            audit_log('context_pressure_l1', conv=owner,
                      task=str((task or {}).get('id') or ''), **evidence)
        except Exception as exc:
            logger.debug('[PressureL1] audit unavailable: %s', exc)

    # Non-tool reduction first: retiring superseded managed snapshots keeps
    # every tool result and can resolve pressure without rewriting cold
    # execution evidence. Only when it alone cannot reach the target do we
    # rewrite cold tool results. A rejected candidate leaves the live list
    # untouched.
    snapshots = compact_context_snapshots(messages)
    snapshots_changed = snapshots != messages
    if snapshots_changed:
        snap_after = _measure_candidate(snapshots)
        snap_index, snap_prefix = _first_change(messages, snapshots)
        ok, payback = _accepts(snap_after, rewrite_from_tokens=snap_prefix,
                               reduction_floor=not mandatory)
        if ok and not (task or {}).get('aborted'):
            messages[:] = snapshots
            _publish(first_change=snap_index, after=snap_after,
                     mode='snapshots', payback=payback)
            return True

    # Reserve most of the target for non-tool context. The newest complete
    # tool batch remains protected by the existing L1 step regardless of size.
    hot_budget = min(MICRO_HOT_TAIL_TOKENS,
                     max(0, (target_tokens - schema_tokens) // 4))
    # An economic pass must not evict evidence the model re-fetched after an
    # earlier compaction: the saving is repaid by the next re-read. Safety
    # passes keep the historical recency selection. Because this pass already
    # accepts a prefix break, it performs every deterministic cold reduction
    # (thinking and cold assistant prose included) in the same break instead
    # of leaving them for a second rewrite.
    options = dict(steps=['strip_thinking', 'compact_tool_results',
                          'strip_cold_images', 'compact_cold_assistant'],
                   ignore_cache_prefix=True,
                   keep_refetched_results=not mandatory,
                   constant_overrides={'MICRO_HOT_TAIL_TOKENS': hot_budget})
    if not has_tools:
        return False
    candidate = deepcopy(snapshots)
    saved = micro_compact(candidate,
                          task=dict(task) if task is not None else None,
                          _dry_run=True, **options)
    if not saved and not snapshots_changed:
        return False
    after = _measure_candidate(candidate)
    first_change, rewrite_from = _first_change(messages, candidate)
    accepted, payback = _accepts(after, rewrite_from_tokens=rewrite_from,
                                 reduction_floor=not mandatory)
    if task is not None:
        task['_lastPressureL1'] = dict(
            round=int(round_num or 0), mandatory=bool(mandatory),
            beforeTokens=int(total_tokens), candidateTokens=int(after),
            targetTokens=int(target_tokens), accepted=bool(accepted),
            mode='tool_results', rewriteFromIndex=int(first_change))
    if not accepted or (task or {}).get('aborted'):
        return False
    # Repeat the deterministic transform only after adoption; rejected trials
    # never emit tool_compacted or mark an expected provider cache break.
    # Re-running it on the live list (rather than assigning the dry-run copy)
    # emits the ordinary request-local evidence events.
    messages[:] = snapshots
    micro_compact(messages, task=task, **options)
    _publish(first_change=first_change, after=after,
             mode='tool_results', payback=payback)
    return True

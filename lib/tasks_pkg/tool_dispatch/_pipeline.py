# HOT_PATH
"""Shared tool admission and ordered result projection.

execute_tool_pipeline binds one invocation's canonical settlement carriers,
performs authority/approval checks and delegates worker ownership to _execution.
_reuse owns freshness-checked cache delivery. Replay and aggregate budgeting
retain provider order after per-occurrence completion has been published.
"""

from __future__ import annotations

import json
import os
import threading
import time
from concurrent.futures import FIRST_COMPLETED, Future, wait
from functools import partial
from lib.observability import InstrumentedThreadPoolExecutor
import uuid
from typing import Any

from lib.agent_core.execution_clock import task_execution_time_ms
from lib.agent_core.events import EventType, build_event
from lib.llm.tool_call_ids import portable_tool_call_id
from lib.log import get_logger, task_log_tag
from lib.logging_pkg.log_record_values import text_value
from lib.model_info import model_supports_vision
from lib.tasks_pkg.compaction.api import (
    budget_tool_result,
    budget_tool_result_v2,
    clamp_tool_result_text,
    enforce_round_aggregate_budget,
    enforce_round_aggregate_budget_v2,
    mark_empty_result,
)
from lib.tasks_pkg.executor import _execute_tool_one, _finalize_tool_round
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.tool_hooks import run_post_hooks, run_pre_hooks
from lib.tasks_pkg.user_action_guard import (
    block_call, blocking_requirement, record_tool_result,
)
from lib.tool_results.tool_rejection import (
    stamp_tool_rejection,
    tool_rejection_descriptor,
)
from lib.tool_results.tool_round_status import FAILED_TOOL_ROUND_STATUSES
from lib.tool_input_repair import contract_rejection_text, with_argument_warnings
from lib.tools.contracts import ToolContractError
from lib.tools.gateway import EXECUTE_NAME, EXECUTE_TOOLS_NAME, GATEWAY_TOOL_NAMES
from lib.tools.result_projection import (
    TOOL_RESULT_PRODUCER_METADATA_KEY,
    TOOL_RESULT_PROJECTION_ITEMS_KEY,
)
from lib.tools.result_surfaces import requires_canonical_budget
from lib.turn_verdict import stopped_tool_result

from lib.tasks_pkg.tool_dispatch._approval import _handle_approval
from lib.tasks_pkg.tool_dispatch._prefetch import discard_prefetch, remap_prefetch
from lib.tasks_pkg.tool_dispatch._flags import (
    _cache_entry_producer_metadata,
    _cache_entry_projection_items,
    _build_cache_hit_meta,
    _ensure_tool_call_id_receipts,
    _ensure_tool_result_cache,
    _discard_tool_result_cache_entry,
    _tool_receipt_lock,
    _publish_execute_gateway_direct_siblings,
    _make_cache_key,
    _safe_count_tokens,
    _store_tool_result_cache_entry,
    _store_tool_call_id_receipt,
    _task_confirmation_tools,
    _task_partitions,
)
from lib.tasks_pkg.tool_dispatch._heartbeat import (
    _SERIAL_BLOCKING_TOOLS,
    _execute_tool_one_in_pool,
    _is_exempt_wait,
    _start_tool_heartbeat,
)
from lib.tasks_pkg.tool_dispatch._ordering import (
    call_predecessors, gateway_sibling_adopter,
    publish_gateway_sibling_order, release_gateway_siblings,
)
from lib.tasks_pkg.tool_dispatch._unchanged import (
    UnchangedProjection,
    compact_unchanged_tool_names,
    maybe_project_unchanged_result,
    remember_full_result,
)

from lib.tasks_pkg.tool_dispatch._execution import (
    AdmittedCall, ToolExecutionBatch, ToolExecutionPorts, UnexecutedCall,
    execute_admitted_tools,
    _ToolCollectionExpiry as _ToolCollectionExpiry,
    _WRITE_SENSITIVE_READ_TOOLS as _WRITE_SENSITIVE_READ_TOOLS,
)
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tasks_pkg.tool_dispatch._reuse import try_reuse_tool_result
from lib.tasks_pkg.tool_dispatch._labels import artifact_reader_callable

logger = get_logger(__name__)


def _tool_result_recovery_policy(task: dict[str, Any], tool_name: str) -> str:
    """Resolve overflow recovery only from the request-owned tool contract."""
    documents = (task or {}).get('_toolContractDocumentsByName') or {}
    doc = documents.get(tool_name) if isinstance(documents, dict) else None
    return str(_rust_call('dispatch.tool_result_recovery_policy', {
        'tool_name': tool_name,
        'documents': {tool_name: {'resultRecovery': doc.get('resultRecovery')}}
        if isinstance(doc, dict) else {},
    }))


def _source_retry_safe(task: dict[str, Any], tool_name: str) -> bool:
    """Whether asking the tool again repeats no effect (read-only/idempotent)."""
    documents = (task or {}).get('_toolContractDocumentsByName') or {}
    doc = documents.get(tool_name) if isinstance(documents, dict) else None
    return bool(_rust_call('dispatch.source_retry_safe', {
        'tool_name': tool_name,
        'documents': {tool_name: {'effectRecovery': doc.get('effectRecovery')}}
        if isinstance(doc, dict) else {},
    }))


def _post_tool_snapshot_enabled(task: dict[str, Any]) -> bool:
    """Whether to emit the per-round post-tool ``kind='state'`` wire snapshot."""
    raw = os.environ.get('TOFU_POST_TOOL_SNAPSHOT', '').strip().lower()
    if raw in ('1', 'true', 'on', 'yes'):
        return True
    if raw in ('0', 'false', 'off', 'no'):
        return False
    return bool(task.get('_attended') or task.get('_invocationEventSink'))


def _blocked_multi_agent_write(
        tc: dict[str, Any], fn_name: str, banned_tools: frozenset) -> str:
    """Return the non-root agent name when its mutation must be refused."""
    caller = tc.get('caller') if isinstance(tc, dict) else None
    return str(_rust_call('dispatch.blocked_multi_agent_write', {
        'tc': {'caller': caller} if isinstance(caller, dict) else {},
        'fn_name': fn_name,
        'banned_tools': sorted(banned_tools),
    }))


def _collect_used_tool_call_ids(
    task: dict[str, Any],
    messages: list[dict[str, Any]],
    *,
    current_round_entries: tuple[dict[str, Any], ...] = (),
    exclude_trailing_assistant: bool = False,
) -> set[str]:
    """Index call ids that belong to earlier or enclosing tool occurrences."""
    projected_msgs = [
        {
            'role': msg.get('role'),
            'tool_call_id': msg.get('tool_call_id'),
            'tool_calls': [
                {'id': str(tc.get('id'))}
                for tc in (msg.get('tool_calls') or ())
                if isinstance(tc, dict) and tc.get('id')
            ],
        }
        if isinstance(msg, dict) else {}
        for msg in (messages or ())
    ]
    current_entry_ids = {id(entry) for entry in current_round_entries}
    round_call_ids = [
        str(row.get('toolCallId'))
        for row in ((task or {}).get('toolRounds') or ())
        if isinstance(row, dict) and id(row) not in current_entry_ids and row.get('toolCallId')
    ]
    receipt_ids: list[str] = []
    receipts = (task or {}).get('_tool_call_id_receipts')
    if isinstance(receipts, dict):
        with _tool_receipt_lock(task):
            receipt_ids = [str(call_id) for call_id in receipts]
    return set(_rust_call('dispatch.collect_used_tool_call_ids', {
        'messages': projected_msgs,
        'exclude_trailing_assistant': bool(exclude_trailing_assistant),
        'round_call_ids': round_call_ids,
        'receipt_ids': receipt_ids,
    }))


def _mint_fresh_call_id(
    task: dict[str, Any],
    messages: list[dict[str, Any]],
    preferred: str,
    round_num: int,
    *,
    used_ids: set[str] | None = None,
) -> str:
    """Mint a call id that is globally unique across the conversation.

    Positional-id models (kimi-k3 ``{tool}_{index-in-message}``) re-emit the
    SAME id every round with different arguments. Executing those under the
    model's id makes ``messages`` carry two tool_result/tool_call entries with
    one ``tool_call_id``; id-keyed writers (the round-aggregate budget
    apply-back below, L1's ``_round_index``, the rebuild path) then re-bind the
    OLD cached result to the NEW content every turn — the exact
    ``PREFIX MUTATION DETECTED`` re-bill loop. A fresh id that can never
    collide with any id already present in the conversation makes that class
    of rewrite unrepresentable.

    The id is persisted and replayed to whichever provider serves a later
    round, so it is spelled within every provider's contract.
    """
    seen = (used_ids if used_ids is not None
            else _collect_used_tool_call_ids(task, messages))

    base = preferred or 'call'
    while True:
        candidate = portable_tool_call_id(
            base, f'r{round_num}_{uuid.uuid4().hex[:8]}')
        if candidate not in seen:
            seen.add(candidate)
            return candidate


def _reject_by_dispatch_contract(item: tuple, refusal: ToolContractError,
                                 tid: str) -> tuple:
    """Turn a file-scope argument-shape refusal into this call's contract rejection."""
    tc, fn_name, tc_id, fn_args, rn, round_entry, _parse_error = item
    reason = contract_rejection_text(fn_name, refusal, fn_args)
    contract_error = refusal.to_dict()
    if isinstance(round_entry, dict):
        round_entry['status'] = 'rejected'
        round_entry['_contractError'] = contract_error
        stamp_tool_rejection(round_entry, {
            'kind': 'tool_contract_invalid', 'tool': fn_name,
            'code': contract_error['code'], 'path': contract_error['path'],
            'reason': reason, 'retryable': contract_error['retryable'],
        }, tool_name=fn_name, reason=reason)
    logger.warning('[Task %s] project dispatch rejected %s arguments before '
                   'execution: %s', tid, fn_name, refusal)
    return tc, fn_name, tc_id, fn_args, rn, round_entry, reason


def _admit_dispatch_tool_calls(task: dict[str, Any], parsed_tcs: list,
                               project_path: str | None, tid: str) -> Any:
    """Admit every still-executable call of a project dispatch before any runs.

    One live validation admits the whole batch: every call decides from it,
    and it is returned for the batch's executors, whose gates share it. One
    authority refusal therefore fails the turn ahead of all sibling effects.
    A call already rejected at parse/contract validation never executes: its
    rejection, with the next_action, is its result. A file-scope argument-shape
    refusal becomes that call's contract rejection in place.
    """
    from lib.project_dispatch.scope import admit_call
    admission = None
    for admission_index, item in enumerate(parsed_tcs):
        if item[6]:
            continue
        try:
            _, admission = admit_call(task, item[1], item[3], project_path=project_path,
                                      admission=admission)
        except ToolContractError as refusal:
            parsed_tcs[admission_index] = _reject_by_dispatch_contract(
                item, refusal, tid)
    return admission


def _expire_collected_tool(task: dict[str, Any], expiry: _ToolCollectionExpiry,
                           *, futures: dict, parallel_by_id: dict,
                           tool_results: dict, tool_verdicts: dict,
                           settle_current, idempotent_tools, cache, tid: str,
                           round_num: int) -> None:
    """Publish the timeout verdict of one occurrence past its own deadline."""
    fut = expiry.future
    fut_tc_id, fut_fn_name, _generation = futures[fut]
    fut.cancel()
    from lib.tasks_pkg.tool_runtime import active_context_for_call
    item = parallel_by_id[fut_tc_id]
    context = active_context_for_call(
        task, round_num=item[4], tool_call_id=fut_tc_id, round_entry=item[5])
    if context is not None:
        # Request cancellation without draining the resource owner: a
        # noncooperative callback must not hold sibling collection or this
        # round's return. Waits observe the event before the verdict settles.
        context.resource_cancel_event.set()
        canceller = threading.Thread(
            target=context.request_resource_cancellation,
            name=f'tool-expiry-cancel-{tid}', daemon=True)
        try:
            canceller.start()
        except RuntimeError as error:
            logger.warning('[Task %s] expiry cancellation thread for %s could not '
                           'start (%s); cancelling on the collector',
                           tid, fut_tc_id, error)
            context.request_resource_cancellation()
    from lib.tasks_pkg.executor._effects import tool_timeout_result
    content = tool_timeout_result(task, fut_fn_name, item[5])
    tool_results[fut_tc_id] = (content, False)
    tool_verdicts[fut_tc_id] = 'error'
    logger.warning(
        '[Task %s] Tool %s (tc_id=%s) exceeded its collection deadline',
        tid, fut_fn_name, fut_tc_id)
    # Publish/revoke now, while longer siblings continue.
    # A late handler cannot replace this timeout verdict.
    settle_current(
        task, fut_fn_name, fut_tc_id, item[3], item[4], item[5],
        content, idempotent_tools=idempotent_tools,
        cache=cache, tid=tid, round_num=round_num,
        terminal_status='error')


def _repair_current_tool_call_identity(
    task: dict[str, Any],
    messages: list[dict[str, Any]],
    parsed_tcs: list[tuple],
    item_index: int,
    item: tuple,
    *,
    round_num: int,
    tid: str,
    receipts: dict[str, dict],
    historical_used_ids: set[str],
    used_ids: set[str],
    claimed_ids: set[str],
    settled_results: dict[str, Any],
    pending_envelopes: dict[str, Any],
) -> tuple:
    """Remint recycled/history and same-response duplicate correlation IDs.

    A positional-ID provider may reuse ``{tool}_{position}`` in every response.
    Executing under that old ID makes later ID-keyed history reconciliation
    capable of rewriting an already-cached result.  Every provider occurrence
    remains a fresh action; receipts describe it but never replay it.
    """
    tc, fn_name, tc_id, fn_args, rn, round_entry, parse_error = item
    _identity = _rust_call('dispatch.plan_call_id_repair', {
        'fn_name': fn_name,
        'fn_args': fn_args,
        'tc_id': tc_id,
        'round_num': round_num,
        'tid': tid,
        'historical_used_ids': sorted(historical_used_ids),
        'used_ids': sorted(used_ids),
        'claimed_ids': sorted(claimed_ids),
        'receipts': receipts,
        'random_hexes': [uuid.uuid4().hex[:8] for _ in range(4)],
    })
    _pop_settled_id = _identity.get('pop_settled_id')
    if _pop_settled_id is not None:
        settled_results.pop(str(_pop_settled_id), None)
        pending_envelopes.pop(str(_pop_settled_id), None)

    _reissued = _identity.get('store_reissued_receipt')
    if isinstance(_reissued, dict):
        _store_tool_call_id_receipt(
            task, str(_reissued['call_id']), dict(_reissued['receipt']))
    for _log in _identity.get('logs') or ():
        _message = str((_log or {}).get('message') or '')
        if (_log or {}).get('level') == 'info':
            logger.info('%s', _message)
        else:
            logger.warning('%s', _message)
    _repaired_id = str(_identity.get('tc_id') or tc_id)
    if _repaired_id != tc_id:
        tc_id = _repaired_id
        tc['id'] = tc_id
        if isinstance(round_entry, dict):
            round_entry['toolCallId'] = tc_id
        item = (
            tc, fn_name, tc_id, fn_args, rn, round_entry, parse_error)
    used_ids.update(
        str(minted) for minted in (_identity.get('minted_ids') or ()))
    claimed_ids.add(tc_id)
    used_ids.add(tc_id)
    parsed_tcs[item_index] = item
    return item


def _bounded_tool_env_int(name: str, default: int, minimum: int,
                          maximum: int) -> int:
    res = _rust_call('dispatch.bounded_env_int', {
        'name': name,
        'raw': os.environ.get(name, ''),
        'default': default,
        'minimum': minimum,
        'maximum': maximum,
    })
    if res.get('warning'):
        logger.warning('%s', res['warning'])
    return int(res['value'])


def _completed_tools_until_cancel(futures, task, deadlines):
    """Observe Stop and expire each occurrence without shortening its siblings."""
    pending = set(futures)
    while pending:
        if task.get('aborted'):
            # Preserve real receipts completed before Stop was observed. Only
            # the remaining occurrences receive the cancellation verdict.
            completed = {f for f in pending if f.done() and not f.cancelled()}
            yield from completed
            yield None
            return
        # Already-returned receipts win over collection delay. Expiry revokes
        # only still-running calls; a deadline is armed at handler entry.
        completed = {future for future in pending if future.done()}
        pending.difference_update(completed)
        yield from completed
        if not pending:
            return
        now = time.monotonic()
        expired = {future for future in pending if deadlines[future] <= now}
        if expired:
            pending.difference_update(expired)
            for future in expired:
                yield _ToolCollectionExpiry(future)
            continue
        remaining = min(deadlines[future] for future in pending) - now
        done, pending = wait(
            pending, timeout=min(0.1, remaining), return_when=FIRST_COMPLETED)
        for future in done:
            yield future


def _harvest_completed_tool_results(futures, task, tool_results, tool_verdicts,
                                   *, round_num, reason, items_by_id):
    """Recover omitted executor receipts without waiting, retrying or resettling."""
    for future, (call_id, name, _generation) in futures.items():
        if call_id in tool_results or not future.done():
            continue
        try:
            # The common executor has validated the handler's occurrence.
            # Keep ownership anchored to the submitted Future's identity.
            receipt = future.result()
            _returned_id, content, is_search = receipt
            tool_results[call_id] = (content, is_search)
            if isinstance(receipt, UnexecutedCall):
                tool_verdicts[call_id] = receipt.verdict
            logger.warning(
                '[Task %s] conv=%s Recovered completed tool=%s tc_id=%s '
                'round=%d after %s; handler was not repeated',
                task_log_tag(task['id']), task.get('convId', ''), name, call_id,
                round_num, reason)
        except Exception as error:
            logger.warning(
                '[Task %s] conv=%s Tool=%s tc_id=%s completed with error '
                'at round=%d after %s: %s',
                task_log_tag(task['id']), task.get('convId', ''), name, call_id,
                round_num, reason, text_value(error))
            from lib.tasks_pkg.executor._effects import tool_exception_result
            item = items_by_id.get(call_id)
            tool_results[call_id] = (tool_exception_result(
                task, name, item[5] if item is not None else None, error), False)
            tool_verdicts[call_id] = 'error'


def _drain_cancelled_tool_workers(task, futures, *, items_by_id=None):
    """Release scoped resources before allowing the task to become terminal.

    Python threads cannot be killed safely. A worker still owns the live task,
    round and possibly external write handles: abandoning it with wait=False
    would allow mutations AFTER settlement. Cancellation callbacks are the
    existing runtime's resource boundary; keep ownership until workers exit.
    Non-cooperative handlers therefore remain cancelling (not falsely stopped).
    No reaper thread or replacement executor is spawned here.
    """
    from lib.tasks_pkg.tool_runtime import active_context_for_call, cancel_task_contexts

    pending = set(futures)
    for future in pending:
        future.cancel()
    while pending:
        # Repeat fanout to close the submit -> context registration race.
        # Callback removal is exactly-once in the runtime context registry.
        if items_by_id is None:
            cancel_task_contexts(task)
        else:
            # A dispatch failure owns only this invocation's workers. Nested
            # pipelines can share a task without sharing resource lifetimes.
            for future in pending:
                item = items_by_id[futures[future][0]]
                context = active_context_for_call(
                    task, round_num=item[4], tool_call_id=item[2], round_entry=item[5])
                if context is not None:
                    context.request_resource_cancellation()
        pending = {future for future in pending if not future.done()}
        if pending:
            wait(pending, timeout=0.1, return_when=FIRST_COMPLETED)


def _parallel_idle_reuse_hint(item_count: int, *, programmatic: bool = False
                           ) -> int:
    """Legacy launch hints size idle reuse only; every accepted tool starts."""
    from runtime_guards import deployment_resource_default
    configured = _bounded_tool_env_int(
        'TOOL_MAX_PARALLEL_WORKERS',
        deployment_resource_default(
            'TOOL_MAX_PARALLEL_WORKERS', os.environ),
        1,
        32)
    if programmatic:
        from lib.tools.programmatic import PROGRAMMATIC_MAX_CONCURRENT_CALLS
        configured = min(configured, PROGRAMMATIC_MAX_CONCURRENT_CALLS)
    return max(1, min(configured, max(1, int(item_count))))


# ── Per-turn search/fetch accumulator budget ──
# ``all_search_results_text`` accumulates the turn's web evidence across EVERY
# round, each distinct result once, exactly as the model received it (see
# ``_record_round_search_evidence``, its only writer). The no-prose fallback
# (orchestrator._finalize) joins it into one assistant message when the model
# returned tools but no prose, so an unbounded list re-sends the whole corpus
# and blows up memory + context.
# Bound it in UTF-8 bytes; keep the NEWEST results (closest to the final
# answer) and head-truncate any single oversized result with a marker. Sits
# below the per-round aggregate budget (300k chars) because this buffer spans
# the whole turn, not one round.
SEARCH_RESULTS_ACCUM_BYTES = 200_000

_SEARCH_RESULTS_FALLBACK_SEPARATOR = '\n\n---\n\n'

_SEARCH_RESULTS_TRUNCATION_MARKER = (
    '\n… [search-result text truncated to fit the turn accumulator budget]')


def _trim_search_results_accumulator(results: list[str]) -> None:
    """Bound *results* to :data:`SEARCH_RESULTS_ACCUM_BYTES`, newest kept."""
    if not results:
        return
    results[:] = _rust_call('dispatch.search_results_append', {
        'results': [str(r) for r in results],
        'max_bytes': SEARCH_RESULTS_ACCUM_BYTES,
    })


def _append_search_result_text(results: list[str], text: str) -> None:
    """Append one distinct search/fetch result and re-enforce the budget."""
    results[:] = _rust_call('dispatch.search_results_append', {
        'results': [str(r) for r in results],
        'text': str(text),
        'max_bytes': SEARCH_RESULTS_ACCUM_BYTES,
    })


def _record_round_search_evidence(
    task, parsed_tcs, tool_results, tool_verdicts, results: list[str],
) -> None:
    """Admit this round's web evidence for the no-prose fallback, in call order."""
    _items = []
    for _tc, fn_name, tc_id, _args, _rn, round_entry, _parse_error in parsed_tcs:
        _settled = (round_entry or {}).get('toolContent')
        _items.append({
            'fn_name': fn_name,
            'is_search': bool(tool_results.get(tc_id, (None, False))[1]),
            'verdict': str(tool_verdicts.get(tc_id) or ''),
            'status': str((round_entry or {}).get('status') or ''),
            'tool_content': _settled if isinstance(_settled, str) else None,
        })
    _texts = _rust_call(
        'dispatch.collect_search_evidence_texts', {'items': _items})
    if _texts:
        with _tool_receipt_lock(task):
            for _text in _texts:
                _append_search_result_text(results, str(_text))


def bounded_search_results_text(
    results: list[str],
    separator: str = _SEARCH_RESULTS_FALLBACK_SEPARATOR,
) -> str:
    """Join search results, keeping the JOINED output within the byte budget."""
    return str(_rust_call('dispatch.bounded_search_results_text', {
        'results': [str(item) for item in results],
        'separator': separator,
        'max_bytes': SEARCH_RESULTS_ACCUM_BYTES,
    }))


def _register_spilled_artifact_origin(task, round_entry, tool_name, content):
    """Record which tool call a freshly-spilled artifact pointer came from.

    Both L0 budget lanes (per-result and round-aggregate) replace an
    oversized result with a v2 envelope whose ``artifactRef`` is a bare
    content hash. The origin is registered HERE — the only place source
    identity and pointer coexist — so a later continuation row
    (read_tool_artifact / search_tool_artifact) can label itself with the
    source round + tool instead of the digest. No-op unless ``content`` is a
    v2 envelope carrying a pointer.
    """
    if not (round_entry and isinstance(content, str)
            and '"artifactRef":"tool-result:' in content):
        return
    try:
        artifact_ref = str(json.loads(content).get('artifactRef') or '')
    except (json.JSONDecodeError, AttributeError, TypeError):
        return
    if not artifact_ref:
        return
    from lib.tool_results.tool_result_artifacts import register_artifact_provenance
    register_artifact_provenance(
        task, artifact_ref, tool_name=tool_name,
        display=round_entry.get('query', ''),
        llm_round=round_entry.get('llmRound'),
        tool_call_id=round_entry.get('toolCallId', ''))


def _project_spilled_artifact_alias(task, round_entry, tool_name,
                                    internal_envelope, model_text):
    """Swap the model-visible ``artifactRef`` digest for a semantic alias.

    The internal envelope and the evidence sidecar keep the canonical
    ``tool-result:<sha256>`` pointer — CAS dedup, compaction anchors, signed
    cursor binding, and the storage validator all depend on it. Only the
    sparse model projection carries ``tr:<slug>:<prefix>`` (shorter,
    BPE-friendly, memorable); a later read/search resolves it back to the
    digest before any storage call. Any mint/store failure keeps the digest
    projection — always valid, just longer.
    """
    if not (isinstance(internal_envelope, str) and isinstance(model_text, str)
            and '"artifactRef":"tool-result:' in internal_envelope
            and '"artifactRef":"tool-result:' in model_text):
        return model_text
    try:
        artifact_ref = str(json.loads(internal_envelope).get('artifactRef') or '')
    except (json.JSONDecodeError, AttributeError, TypeError):
        return model_text
    try:
        from lib.tasks_pkg.manager import task_user_id
        owner = task_user_id(task)
    except Exception as diagnostic_error:
        logger.debug('_project_spilled_artifact_alias failure handled: %s', type(diagnostic_error).__name__)
        owner = None
    from lib.tool_results.tool_result_artifacts import mint_artifact_alias
    alias = mint_artifact_alias(
        task, artifact_ref, tool_name=tool_name,
        display=(round_entry.get('query', '')
                 if isinstance(round_entry, dict) else ''),
        user_id=owner)
    if not alias:
        return model_text
    # Byte-exact swap: both strings are escape-free JSON string literals in a
    # compact-json projection. An ambiguous shape keeps the digest instead.
    needle = '"artifactRef":"%s"' % artifact_ref
    if model_text.count(needle) != 1:
        return model_text
    return model_text.replace(needle, '"artifactRef":"%s"' % alias)


def _stopped_by_restart_or_fence(task) -> bool:
    from lib.turn_verdict import INTERNAL_FENCE_ABORT_REASONS, PAUSE_ABORT_REASONS
    return (isinstance(task, dict) and bool(task.get('aborted'))
            and task.get('_abort_reason') in PAUSE_ABORT_REASONS | INTERNAL_FENCE_ABORT_REASONS)


def _settle_tool_result(
    task: dict[str, Any],
    fn_name: str,
    tc_id: str,
    fn_args: dict[str, Any],
    rn: int,
    round_entry: dict[str, Any] | None,
    tool_content: Any,
    *,
    idempotent_tools: frozenset,
    cache: dict,
    tid: str,
    round_num: int,
    terminal_status: str | None = None,
    internal_result_sink: Any = None,
    context_messages: list[dict[str, Any]] | None = None,
    unchanged_receipt_tools: frozenset[str] = frozenset(),
    settled_results: dict[str, Any] | None = None,
    pending_envelopes: dict[str, Any] | None = None,
    canonical_content: Any = None,
    produced_cache_entry: Any = None,
) -> Any:
    """Settle ONE tool call: budget its result, stamp the round, emit
    ``tool_complete``. Returns the final (budgeted) content for the message.

    WHY THIS IS A FUNCTION (). This work used to live inline in the
    post-phase loop, which runs AFTER ``pool.shutdown(wait=True)``. That made a
    tool's completion unobservable until every SIBLING in the same round had
    also finished: in a round with a 0.05s ``read_files`` and a 40s
    ``web_search``, the fast tool's content/token chips landed 40 seconds after
    it actually returned, and the user had no way to tell which of the two was
    slow. Hoisting it into a function lets the ``as_completed`` loop settle each
    tool AT ITS OWN completion instant, while the post-phase keeps ownership of
    the one thing that genuinely must stay ordered — appending the
    ``role:'tool'`` messages in the model's ORIGINAL tool-call order.

    Everything here is PER-TOOL by construction. The round-AGGREGATE budget is
    deliberately NOT here: it needs every result to size the round, so it stays
    after the barrier and corrects an already-announced result with a
    ``tool_compacted`` event instead of delaying the first announcement.

    ``terminal_status`` () carries a NON-SUCCESS verdict for the
    lanes where the tool never actually ran — ``rejected`` (hallucinated call,
    pre-hook block, user pressed Reject) or ``aborted`` (user pressed Stop) —
    and, since 2026-08-06, ``error`` for the lanes where it ran but FAILED
    (raised, or cancelled by the parallel-pool timeout ceiling).
    Settling those lanes promptly is the whole point of this extension, but a
    settle that reported success would be far worse than the latency it
    removes: a write the user REFUSED would render as applied. So the verdict is
    stamped on the round AND shipped on the wire, and the client is required
    never to overwrite it (see ``stream_reducer.js``' tool_complete case).
    Without this parameter such a round would sit at ``pending_approval`` /
    ``searching`` until the end-of-task dangling sweep — i.e. spin for the rest
    of the turn.

    Idempotent: a second call for the same ``tc_id`` is a no-op (returns the
    already-settled content), so the post-phase can call it unconditionally
    without double-emitting for a tool an earlier lane already settled.
    """
    # Production dispatch supplies an invocation-local map.  The task fallback
    # remains for focused direct callers, but no long task needs to retain every
    # settled body across later LLM rounds or nested gateway pipelines.
    discard_prefetch(task, fn_name, round_entry)
    if isinstance(round_entry, dict):
        round_entry.pop('_speculativePresentation', None)
    _settled = (settled_results if settled_results is not None
                else task.setdefault('_settled_tool_results', {}))
    if tc_id in _settled:
        return _settled[tc_id]
    record_tool_result(task, fn_name, fn_args, tool_content)

    # Later lanes (hooks, budgets, events, cache sync) treat non-text results as
    # JSON data; a returned typed envelope object settles as its envelope text.
    from lib.tools.result_envelope import ToolResultEnvelopeV2
    if isinstance(tool_content, ToolResultEnvelopeV2):
        tool_content = tool_content.to_envelope_text()

    # A concurrent occurrence may publish the same query while this result is
    # compacted. Rewrite only this producer's observed receipt, by identity.
    _sync_key = _make_cache_key(fn_name, fn_args) if fn_name in idempotent_tools else None
    _producer_cache_entry = (produced_cache_entry if produced_cache_entry is not None
                             else cache.get(_sync_key) if _sync_key is not None else None)
    if (not isinstance(_producer_cache_entry, (tuple, list)) or not _producer_cache_entry
            or not isinstance(tool_content, str) or _producer_cache_entry[0] != tool_content):
        _producer_cache_entry = None

    # The result owner now controls presentation. A timed-out worker can still
    # own resources, but cannot replace this occurrence's published evidence.
    from lib.tasks_pkg.tool_runtime import close_tool_result_publication
    close_tool_result_publication(
        task, round_num=rn, tool_call_id=tc_id, round_entry=round_entry,
        terminal_status=terminal_status)

    projection_items = (
        round_entry.pop(TOOL_RESULT_PROJECTION_ITEMS_KEY, None)
        if isinstance(round_entry, dict) else None)
    producer_metadata = (
        round_entry.pop(TOOL_RESULT_PRODUCER_METADATA_KEY, None)
        if isinstance(round_entry, dict) else None)

    # Post-tool hooks: modify/enrich result after execution.
    _uses_v2_result_contract = False
    from lib.project_dispatch.admission import is_dispatch_task
    if isinstance(tool_content, str) and not is_dispatch_task(task):
        _projection_source = tool_content
        from lib.tools.result_value import posthook_result
        tool_content = posthook_result(tool_content,
            lambda text: run_post_hooks(fn_name, fn_args, text, task))
        if tool_content != _projection_source:
            # Producer boundaries describe the producer's exact raw result.
            # A hook that rewrites it invalidates those offsets/previews; fall
            # back to argument-derived identities rather than show stale text.
            projection_items = None

    # Known credential values (vault entries, provider keys, the task owner's
    # model-routing keys) never reach the model, the events or the stored
    # round, whichever tool printed them.
    from lib.tasks_pkg.manager import task_user_id
    from lib.tool_results.credential_redaction import known_credential_redactor
    _known_credentials = known_credential_redactor(owner_user_id=task_user_id(task))
    if _known_credentials:
        if isinstance(tool_content, str):
            if _known_credentials.contains(tool_content):
                from lib.tools.result_value import posthook_result
                tool_content = posthook_result(tool_content, _known_credentials.redact)
                projection_items = None
        else:
            tool_content = _known_credentials.redact_value(tool_content)
        if canonical_content is not None:
            canonical_content = _known_credentials.redact_value(canonical_content)

    # Empty result marker: prevent models from misinterpreting
    # empty tool results as conversation end.
    if isinstance(tool_content, str):
        tool_content = mark_empty_result(fn_name, tool_content)

    from lib.tools.result_value import capture_result, TrustedResultText
    # The handler has already settled executed failures. Carry its verdict
    # into the canonical receipt as well as the terminal event; otherwise a
    # refused write has a failed card but an executionStatus=ok receipt.
    if (terminal_status is None
            and (round_entry or {}).get('status') in FAILED_TOOL_ROUND_STATUSES):
        terminal_status = round_entry['status']
    # ``canonical_content`` carries the evidence-rich source (an image-
    # protocol dict with retained ``_modelReplaySources``) when the model-
    # visible content had to be flattened to display text. Capturing the
    # text alone would silently drop the media from the artifact tree while
    # still reporting retentionCoverage=complete — the "media empty"
    # read-back lie. The capture seam always owns the honest evidence.
    captured_result = capture_result(
        canonical_content if canonical_content is not None else tool_content,
        execution_status=terminal_status,
        source_coverage='partial' if (producer_metadata or {}).get('truncated') else (producer_metadata or {}).get('sourceCoverage'))
    if terminal_status is None:
        from lib.tools.result_value import tool_result_failure_verdict
        terminal_status = tool_result_failure_verdict(captured_result)
    if captured_result.execution_status != 'ok':
        # A failed observation is not a reusable result. In particular, a
        # declared timeout can replace an otherwise successful worker return
        # after the parallel lane has populated its cache. Evict at the shared
        # settlement boundary so a later authorized call can observe recovery.
        if isinstance(round_entry, dict):
            round_entry['_cacheableResult'] = False
        if _sync_key is not None and produced_cache_entry is not None:
            _discard_tool_result_cache_entry(task, _sync_key, produced_cache_entry)
    if isinstance(tool_content, str):
        tool_content = TrustedResultText(tool_content, canonical=captured_result,
                                         envelope=isinstance(tool_content, TrustedResultText) and tool_content.envelope)

    # Retained media descriptors ride the round row before any budget lane
    # runs: the v2 envelope path collapses the runtime canonical to a single
    # artifact pointer (children=()), after which these refs exist only
    # inside the persisted manifest. The post-phase multimodal projection
    # re-reads this stamp so a vision model still receives the actual images.
    if isinstance(round_entry, dict):
        _retained_media_refs = captured_result.media_references()
        if _retained_media_refs:
            round_entry['_retainedMediaRefs'] = _retained_media_refs

    # Internal consumers borrow a separate transient result lane. Capture only
    # after post-tool hooks (the semantic/redaction boundary) and before model
    # compaction. Program sinks own their byte budget; progress adapters retain
    # only occurrence status. Neither enters ``task`` or the durable transcript.
    if internal_result_sink is not None:
        try:
            internal_result_sink.capture(tc_id, captured_result)
        except Exception as exc:
            logger.warning(
                '[ToolPipeline] internal result capture failed for '
                '%s: %s', tc_id, exc)

    # Mutable control-plane observers execute every time. When a fresh result
    # is byte-identical and its prior full projection is still literally in
    # the active context, replace only this new model projection with a short
    # receipt. The transient program sink above intentionally keeps the full
    # value. Error settlements are never folded into a success-like receipt.
    unchanged_projection = UnchangedProjection('', tool_content)
    fresh_result_content = tool_content
    fresh_result_chars = (
        len(tool_content) if isinstance(tool_content, str) else 0)
    fresh_result_tokens = 0
    if round_entry and isinstance(tool_content, str):
        # Count the fresh producer observation before unchanged projection.
        # ``toolTokens`` below remains the model-paid compact count.
        fresh_result_tokens = _safe_count_tokens(
            tool_content, model=task.get('model', '') if task else '')
        if fresh_result_tokens > 0:
            round_entry['rawToolTokens'] = fresh_result_tokens
    unchanged_enabled = fn_name in unchanged_receipt_tools
    if (isinstance(tool_content, str)
            and terminal_status is None
            and unchanged_enabled):
        unchanged_projection = maybe_project_unchanged_result(
            task,
            tool_name=fn_name,
            arguments=fn_args,
            tool_content=tool_content,
            messages=context_messages,
            enabled=True,
        )
        if unchanged_projection.compacted and fresh_result_tokens > 0:
            receipt_tokens = _safe_count_tokens(
                unchanged_projection.model_content,
                model=task.get('model', '') if task else '')
            paid_baseline_tokens = (
                unchanged_projection.previous_model_tokens
                or fresh_result_tokens)
            if (receipt_tokens <= 0
                    or receipt_tokens >= paid_baseline_tokens):
                unchanged_projection = UnchangedProjection(
                    unchanged_projection.raw_digest, fresh_result_content)
        tool_content = TrustedResultText(unchanged_projection.model_content,
                                         canonical=captured_result)
        if unchanged_projection.compacted and round_entry is not None:
            round_entry['compactionLayer'] = 'unchanged'
            round_entry['compactedFromChars'] = fresh_result_chars
            round_entry['compactedToChars'] = len(tool_content)

    # Arguments the input boundary changed instead of refusing the call (an
    # over-long display title) are stated in the result the model reads. They
    # join before budgeting so every later projection of the result keeps
    # them; the canonical capture stays the handler's own output.
    _argument_warnings = ((round_entry.get('_repaired') or {}).get('warnings')
                          if isinstance(round_entry, dict) else None)
    if (_argument_warnings and terminal_status != 'rejected'
            and isinstance(tool_content, str)
            and not getattr(tool_content, 'envelope', False)):
        _warned = with_argument_warnings(tool_content, _argument_warnings)
        tool_content = (TrustedResultText(_warned, canonical=tool_content.canonical)
                        if isinstance(tool_content, TrustedResultText) else _warned)

    # Issue the existing snapshot metadata before budgeting. Its model-visible
    # read expression consumes the same result budget as the diagnostic body.
    _program_input = None
    _program_latch = task.get('_ptc_local')
    if isinstance(_program_latch, dict) and _program_latch.get('tier') == 'program':
        from lib.tasks_pkg.manager import task_user_id
        from lib.tools.program_results import (
            describe_program_input, replayed_program_input, retain_program_result)
        _owner_id = task_user_id(task)
        _retained_input = retain_program_result(task, fn_name, fn_args, tc_id,
                                               captured_result, user_id=_owner_id)
        if _retained_input is None:
            # A cached replay must advertise the same capture as its first delivery.
            _retained_input = replayed_program_input(task, fn_name, fn_args, tool_content)
        _catalog = task.get('_executable_tool_catalog') or []
        _names = {(tool.get('function') or {}).get('name') for tool in _catalog
                  if isinstance(tool, dict)} - {None}
        _program_input = describe_program_input(task, _retained_input,
                                                user_id=_owner_id, catalog_names=_names)

    # Layer 0: Budget tool results before they enter context. V2 applies one
    # bounded envelope contract to every tool; legacy mode retains its older
    # per-tool exemptions. Declared canonical projections retain their sources
    # and use the shared V2 budget in either mode. Batched read_files results use the
    # producer sidecar above so each requested file remains represented.
    # Layer 1 (micro_compact) will further compress these once
    # they fall outside the hot tail.
    _l0_pre_chars = len(tool_content) if isinstance(tool_content, str) else 0
    if isinstance(tool_content, str):
        _conv_id = task.get('convId', '') if task else ''
        from lib.context_experiment_flags import normalize_context_experiment_flags
        _result_contract = normalize_context_experiment_flags(
            (task or {}).get('config') or {})['tools']['resultEnvelope']
        if _result_contract == 'v2' or requires_canonical_budget(fn_name):
            _uses_v2_result_contract = True
            from lib.tasks_pkg.manager import task_user_id
            tool_content = budget_tool_result_v2(
                fn_name, tool_content,
                user_id=task_user_id(task),
                model=(task or {}).get('model', ''),
                observed_at_ms=int((task or {}).get('_observedAtMs') or 0),
                world_version=str((task or {}).get('_worldVersion') or ''),
                tool_arguments=fn_args,
                projection_items=projection_items,
                producer_metadata=producer_metadata,
                recovery_policy=_tool_result_recovery_policy(task, fn_name),
                program_input=_program_input,
                artifact_reader=artifact_reader_callable(task or {}),
                source_retry_safe=_source_retry_safe(task, fn_name),
            )
        else:
            tool_content = budget_tool_result(fn_name, tool_content,
                                              tool_use_id=tc_id,
                                              conv_id=_conv_id)
    # Deliberately OUTSIDE the shrink check above: structural truncation
    # (>64 items) also mints a pointer, sometimes without shrinking chars.
    _register_spilled_artifact_origin(task, round_entry, fn_name, tool_content)
    # Layer 2: tool-agnostic hard ceiling — the LAST line of
    # defence. Unlike Layer 0 (budget_tool_result) this has NO
    # per-tool exemption, so it ALSO clamps read_files (which Layer 0
    # skips). Makes the "opaque blob floods context" bug class
    # unrepresentable: a relative-path PNG decoded as text, a str()'d
    # image dict, or any future leak gets clamped to a survivable
    # result instead of a fatal HTTP 400. See conv mqgfkmxy (2026-06).
    if isinstance(tool_content, str):
        _conv_id_hc = task.get('convId', '') if task else ''
        tool_content = clamp_tool_result_text(
            fn_name, tool_content, tc_id=tc_id, conv_id=_conv_id_hc)

    # Sync the budgeted/offloaded form back into the dedup cache.
    # The cache entry was populated with the PRE-budget content (the
    # parallel-phase writer / the streaming prefetch injector), while
    # budgeting above only rewrote the local message copy. Left unsynced, the
    # full result (e.g. a 680 KB web_search dump) stays pinned in the live task
    # and is replayed verbatim on a later dedup hit, re-flooding context with
    # content the offloader had already spilled to disk. Rewrite content[0]
    # to the budgeted string, preserving the rest of
    # the entry (is_search / source / display / engine_breakdown / vertical)
    # so the rich UI-replay path is unchanged. Producer sidecars in slots 8–9
    # are consumed here: the cache then owns the final internal envelope and
    # must not retain a second preview/omission representation.
    if (captured_result.execution_status == 'ok'
            and isinstance(tool_content, str) and fn_name in idempotent_tools):
        _cached_entry = _producer_cache_entry
        if (_cached_entry is not None
                and isinstance(_cached_entry, (tuple, list))
                and len(_cached_entry) >= 1
                and isinstance(_cached_entry[0], str)):
            _cached_projection = _cache_entry_projection_items(_cached_entry)
            _cached_producer_metadata = _cache_entry_producer_metadata(
                _cached_entry)
            if (len(_cached_entry[0]) > len(tool_content)
                    or _cached_projection is not None
                    or _cached_producer_metadata is not None):
                _cache_tail = tuple(_cached_entry)[1:]
                if (_cached_projection is not None
                        or _cached_producer_metadata is not None):
                    _cache_tail = _cache_tail[:6]
                _store_tool_result_cache_entry(
                    task, _sync_key, (tool_content, *_cache_tail),
                    generation=getattr(_cached_entry, 'generation', None),
                    expected_entry=_cached_entry)

    # The canonical V2 envelope is server-owned evidence. Keep it only through
    # the current round's aggregate-budget pass, and place the sparse projection
    # in messages/events. This prevents byte counters, empty freshness fields,
    # evidence ids, and contract plumbing from consuming model context.
    tool_result_evidence = None
    # Configuration selects wrapping for ordinary producer values. An already
    # owned envelope keeps its declared model view even on a legacy turn.
    _uses_v2_result_contract = _uses_v2_result_contract or (
        isinstance(tool_content, TrustedResultText) and tool_content.envelope)
    if _uses_v2_result_contract and isinstance(tool_content, str):
        from lib.tools.result_envelope import split_tool_result_delivery

        internal_envelope = tool_content
        delivery = split_tool_result_delivery(internal_envelope)
        tool_content = _project_spilled_artifact_alias(
            task, round_entry, fn_name, internal_envelope, delivery.model_text)
        tool_result_evidence = (dict(delivery.evidence,
            visibleBytes=len(tool_content.encode('utf-8', errors='replace')))
            if delivery.evidence is not None else None)
        if pending_envelopes is not None:
            pending_envelopes[tc_id] = internal_envelope

    # Settlement projection is owned by the Rust planner: terminal status,
    # L0 stamp, timing, tool_complete fields and cache-sync policy all derive
    # from the values computed above. This function keeps the side effects
    # (events, cache mutation, receipts, working sources).
    if isinstance(tool_content, str):
        tc_content_str = tool_content
    else:
        tc_content_str = json.dumps(tool_content, ensure_ascii=False)
    _tc_tokens = _safe_count_tokens(
        tc_content_str, model=task.get('model', '') if task else '')
    _producer_cached_chars = None
    _producer_has_projection = False
    _producer_has_metadata = False
    if (captured_result.execution_status == 'ok'
            and isinstance(tool_content, str)
            and fn_name in idempotent_tools
            and isinstance(_producer_cache_entry, (tuple, list))
            and len(_producer_cache_entry) >= 1
            and isinstance(_producer_cache_entry[0], str)):
        _producer_cached_chars = len(_producer_cache_entry[0])
        _producer_has_projection = (
            _cache_entry_projection_items(_producer_cache_entry) is not None)
        _producer_has_metadata = (
            _cache_entry_producer_metadata(_producer_cache_entry) is not None)
    _settlement = _rust_call('dispatch.plan_tool_settlement', {
        'fn_name': fn_name,
        'tc_id': tc_id,
        'fn_args': fn_args,
        'rn': rn,
        'round_entry': round_entry if isinstance(round_entry, dict) else None,
        'round_entry_truthy': bool(round_entry),
        'execution_status': str(captured_result.execution_status or 'ok'),
        'terminal_status': terminal_status,
        'tool_content_is_str': isinstance(tool_content, str),
        'tc_content_str': tc_content_str,
        'l0_pre_chars': _l0_pre_chars,
        'uses_v2_result_contract': _uses_v2_result_contract,
        'tool_result_evidence': tool_result_evidence,
        'producer_cached_chars': _producer_cached_chars,
        'producer_has_projection': _producer_has_projection,
        'producer_has_metadata': _producer_has_metadata,
        'budgeted_content_chars': len(tc_content_str),
        'tc_tokens': _tc_tokens,
        'now_ms': task_execution_time_ms(task),
        'transient_runtime': bool(task.get('_transientRuntime')),
        'stopped_by_restart_or_fence': _stopped_by_restart_or_fence(task),
    })
    _round_patches = _settlement.get('round_patches') or {}
    if _round_patches and isinstance(round_entry, dict):
        round_entry.update(_round_patches)

    # Sync the budgeted/offloaded form back into the dedup cache. The Rust
    # planner decides whether the retained producer entry is stale or carries
    # sidecars; the tail-preserving rewrite itself stays at the cache owner.
    if _settlement.get('sync_cache_entry') and _producer_cache_entry is not None:
        _cache_tail = tuple(_producer_cache_entry)[1:]
        if _settlement.get('cache_trim_tail_to_6'):
            _cache_tail = _cache_tail[:6]
        _store_tool_result_cache_entry(
            task, _sync_key, (tool_content, *_cache_tail),
            generation=getattr(_producer_cache_entry, 'generation', None),
            expected_entry=_producer_cache_entry)

    # ``spawn_agents`` can finish an entire fast wave before its returned
    # handle reaches this round. Completion callbacks then had nowhere to
    # attach their snapshot (no live handle match and no durable round
    # yet), leaving history with the "details were not persisted" shell.
    # Settlement is the first guaranteed handle-readable boundary: repair
    # the exact round from the still-authoritative active session. The
    # snapshot helper is monotonic/idempotent, so a callback that already
    # won remains untouched.
    if fn_name == 'spawn_agents' and round_entry is not None:
        from lib.swarm.snapshot import (
            reconcile_spawn_round_from_active_session,
        )
        reconcile_spawn_round_from_active_session(task, round_entry)
    if isinstance(tool_content, str):
        remember_full_result(
            task,
            tool_name=fn_name,
            arguments=fn_args,
            tool_call_id=tc_id,
            projection=unchanged_projection,
            final_model_content=tool_content,
            result_evidence=tool_result_evidence,
            enabled=unchanged_enabled,
            final_model_tokens=_tc_tokens,
        )

    # Emit tool_complete AFTER budgeting so that toolContent reflects the
    # ACTUAL content given to the model (budgeted/persisted form).
    try:
        _evt = build_event(
            EventType.TOOL_COMPLETE,
            **dict(_settlement.get('tool_complete_event') or {}))
        if ((round_entry or {}).get('toolModelContent') is not None
                and not task.get('_transientRuntime')):
            _evt['toolModelContent'] = round_entry['toolModelContent']
        _rejection = tool_rejection_descriptor(round_entry)
        if _rejection is not None:
            stamp_tool_rejection(_evt, _rejection)
        append_event(task, _evt)
    except Exception as e:
        logger.warning(
            '[Task %s] tool_complete event error for tool=%s at round %d (non-fatal): %s',
            tid, fn_name, round_num, e, exc_info=True)

    from lib.tasks_pkg.working_tool_sources import settle_tool_source
    try:
        settle_tool_source(task, fn_name, tc_id, round_entry, captured_result)
    except (ValueError, PermissionError):
        logger.debug('[WorkingSource] Unavailable scope or invalid canonical text; no source issued', exc_info=True)

    _settled[tc_id] = tool_content
    _store_tool_call_id_receipt(
        task, tc_id, dict(_settlement.get('call_id_receipt') or {}))
    from lib.tasks_pkg.tool_call_outcome import audit_round_outcome
    audit_round_outcome(
        task, round_entry,
        status=terminal_status or (round_entry or {}).get('status') or 'done')
    return tool_content


def _screenshot_display_content(model: str, tool_content: dict) -> tuple[str, bool]:
    """Resolve what a screenshot result should DISPLAY, and whether the model sees it."""
    res = _rust_call('dispatch.screenshot_display_content', {
        'model': model or '',
        'supports_vision': bool(model_supports_vision(model)) if model else True,
        'tool_content': {
            '_no_vision_fallback': tool_content.get('_no_vision_fallback'),
            '_text_fallback': tool_content.get('_text_fallback'),
        },
    })
    return str(res['text']), bool(res['no_vision'])


_INLINE_MODEL_IMAGE_MAX_BYTES = 256 * 1024
_INLINE_MODEL_IMAGES_PER_TURN_MAX_BYTES = 1024 * 1024


def _prepare_screenshot_replay(task, row, screenshot, model, tool_name, call_id):
    """Freeze the multimodal model receipt before the terminal event is sent."""
    if row is None or row.get('toolModelContent') is not None:
        return
    if _screenshot_display_content(model, screenshot)[1]:
        return
    carrier = []
    _append_screenshot_message(carrier, call_id, screenshot)
    blocks = carrier[0]['content']
    if task.get('_userId') and not task.get('_transientRuntime'):
        from types import SimpleNamespace
        from lib.tasks_pkg.mcp_result_media import (
            capture_mcp_result_images, task_media_lock)
        _payload_plan = _rust_call('dispatch.plan_screenshot_replay_projection', {
            'phase': 'extract_payloads',
            'blocks': blocks,
        })
        capture_mcp_result_images(
            task, SimpleNamespace(image_contents=_payload_plan['payloads']),
            source_tool=tool_name, tool_call_id=call_id, reference_field='_toolModelImages')
        with task_media_lock(task):
            _projection = _rust_call('dispatch.plan_screenshot_replay_projection', {
                'phase': 'project',
                'blocks': blocks,
                'tool_name': tool_name,
                'call_id': call_id,
                'tool_model_images': list(task.get('_toolModelImages') or ()),
                'max_single_bytes': _INLINE_MODEL_IMAGE_MAX_BYTES,
                'max_turn_bytes': _INLINE_MODEL_IMAGES_PER_TURN_MAX_BYTES,
                'inline_used_bytes': int(
                    task.get('_inlineModelImageBytes') or 0),
            })
            blocks = _projection['projected']
            task['_inlineModelImageBytes'] = _projection['inline_used_bytes']
        screenshot['_modelReplayBlocks'] = _projection['live_projected']
        screenshot['_modelReplaySources'] = _projection['replay_sources']
    row['toolModelContent'] = blocks
    screenshot.setdefault('_modelReplayBlocks', blocks)


def _apply_round_aggregate_budget(
    task: dict[str, Any],
    parsed_tcs: list[tuple],
    round_results: list[tuple[str, str, str]],
    appended_tool_messages: list[dict[str, Any]],
    *,
    settled_results: dict[str, Any] | None = None,
    pending_envelopes: dict[str, Any] | None = None,
) -> None:
    """Compact oversized model-visible results and reconcile their UI rows.

    Only messages appended by the current tool round may be rewritten.  A
    positional call id can recur in history, so scanning the full message list
    would mutate an already-cached result and break the next request prefix.
    """
    pending_envelopes = pending_envelopes if pending_envelopes is not None else {}
    if not round_results:
        pending_envelopes.clear()
        return

    from lib.context_experiment_flags import normalize_context_experiment_flags
    result_contract = normalize_context_experiment_flags(
        (task or {}).get('config') or {})['tools']['resultEnvelope']
    # A declared lossless model view needs the same retained originals during
    # round pressure as during single-call fitting, including mixed rounds.
    if any(requires_canonical_budget(name) for _, _, name in round_results):
        result_contract = 'v2'
    aggregate_results = {
        tool_call_id: (
            pending_envelopes.get(tool_call_id, content)
            if result_contract == 'v2' else content,
            tool_name,
            tool_call_id,
        )
        for tool_call_id, content, tool_name in round_results
        if isinstance(content, str)
    }
    conversation_id = task.get('convId', '') if task else ''
    original_chars_by_call_id = {
        tool_call_id: len(content)
        for tool_call_id, content, _ in round_results
        if isinstance(content, str)
    }
    if result_contract == 'v2':
        from lib.tasks_pkg.manager import task_user_id
        artifact_reader = artifact_reader_callable(task or {})
        recovery_by_call_id = {
            parsed_call[2]: {
                'policy': _tool_result_recovery_policy(task, parsed_call[1]),
                'arguments': parsed_call[3],
                'artifactReader': artifact_reader,
                'sourceRetrySafe': _source_retry_safe(task, parsed_call[1]),
            }
            for parsed_call in parsed_tcs
            if parsed_call[2] in aggregate_results
        }
        updated_results = enforce_round_aggregate_budget_v2(
            aggregate_results,
            user_id=task_user_id(task),
            model=(task or {}).get('model', ''),
            observed_at_ms=int((task or {}).get('_observedAtMs') or 0),
            recovery_by_call_id=recovery_by_call_id,
        )
    else:
        updated_results = enforce_round_aggregate_budget(
            aggregate_results, conv_id=conversation_id)

    parsed_by_call_id = {
        parsed_call[2]: parsed_call for parsed_call in parsed_tcs
    }
    for message in appended_tool_messages:
        if message.get('role') != 'tool':
            continue
        tool_call_id = message.get('tool_call_id', '')
        if tool_call_id not in updated_results:
            continue
        new_internal_content, _, _ = updated_results[tool_call_id]
        tool_result_evidence = None
        if result_contract == 'v2' and isinstance(new_internal_content, str):
            from lib.tools.result_envelope import split_tool_result_delivery

            delivery = split_tool_result_delivery(new_internal_content)
            _parsed_call = parsed_by_call_id.get(tool_call_id)
            new_content = _project_spilled_artifact_alias(
                task,
                _parsed_call[5] if _parsed_call is not None else None,
                _parsed_call[1] if _parsed_call is not None else '',
                new_internal_content, delivery.model_text)
            tool_result_evidence = (dict(delivery.evidence,
                visibleBytes=len(new_content.encode('utf-8', errors='replace')))
                if delivery.evidence is not None else None)
            pending_envelopes[tool_call_id] = new_internal_content
        else:
            new_content = new_internal_content

        parsed_call = parsed_by_call_id.get(tool_call_id)
        if parsed_call is not None:
            round_entry = parsed_call[5]
            if round_entry and tool_result_evidence is not None:
                round_entry['toolResultEvidence'] = dict(
                    tool_result_evidence)
        _existing_content = message.get('content')
        _content_text = (
            new_content if isinstance(new_content, str) else str(new_content))
        _tool_tokens = _safe_count_tokens(
            _content_text, model=task.get('model', '') if task else '')
        _agg_plan = _rust_call('dispatch.plan_aggregate_budget_updates', {
            'phase': 'apply',
            'tool_call_id': tool_call_id,
            'tool_name': parsed_call[1] if parsed_call is not None else '',
            'entry_round_num': parsed_call[4] if parsed_call is not None else 0,
            'existing_content': _existing_content,
            'new_content': new_content,
            'new_internal_content': new_internal_content,
            'original_chars': original_chars_by_call_id.get(tool_call_id, 0),
            'tool_tokens': _tool_tokens,
            'tool_result_evidence': tool_result_evidence,
        })
        if not _agg_plan['changed']:
            continue
        message['content'] = _agg_plan['message_content']

        if parsed_call is not None:
            round_entry = parsed_call[5]
            entry_round_num = parsed_call[4]
            tool_name = parsed_call[1]
            if round_entry:
                _compacted = _agg_plan['compacted_event']
                round_entry['toolContent'] = _agg_plan['content_text']
                round_entry['compactionLayer'] = 'L0'
                round_entry['compactedFromChars'] = _compacted[
                    'compactedFromChars']
                round_entry['compactedToChars'] = _compacted[
                    'compactedToChars']
                if (_agg_plan.get('update_tool_model_content')
                        and isinstance(
                            round_entry.get('toolModelContent'), list)):
                    import copy as _copy_mv
                    round_entry['toolModelContent'] = _copy_mv.deepcopy(
                        _agg_plan['message_content'])

                # Parse the internal envelope, not the sparse model text.
                _register_spilled_artifact_origin(
                    task, round_entry, tool_name, new_internal_content)
                round_entry['toolTokens'] = _tool_tokens
                try:
                    compacted_event = build_event(
                        EventType.TOOL_COMPACTED, **dict(_compacted))
                    append_event(task, compacted_event)
                    logger.info('%s', _agg_plan['log_message'])
                except Exception as event_error:
                    logger.warning(
                        '[L0] tool_compacted SSE emit failed: tc_id=%s '
                        'tool=%s round=%s err=%s',
                        tool_call_id if tool_call_id else '?',
                        tool_name or '?', entry_round_num, event_error,
                    )
        settled = (settled_results if settled_results is not None
                   else task.get('_settled_tool_results'))
        if isinstance(settled, dict):
            settled[tool_call_id] = new_content

    # Internal envelopes exist only until the current round's shared-budget
    # reconciliation. Dedup caches retain their own bounded copy where useful;
    # this transient map must not grow with a long-running task.
    for tool_call_id, _, _ in round_results:
        pending_envelopes.pop(tool_call_id, None)


def _git_guard_presence_roots(command, project_path):
    """Attribute presence to each destructive Git checkout, not dispatch cwd.

    Start where the project runner starts every command (the task's bound
    project root), then follow literal shell cd and Git -C hops. Git global options stop at the subcommand: a
    commit message or pathspec containing -C must not select a different root.
    A leading cd that cannot fail leaves no fallback to the starting cwd, so
    ``cd <own worktree> && a; git rm x`` does not borrow the shared checkout's
    presence. Unresolvable paths fall back to the existing approval gate via
    the caller.
    """
    from lib.project_mod.git_command_scope import git_command_scopes

    if not project_path:
        return ['']  # An unattached task cannot borrow the server's cwd/presence.
    return list(dict.fromkeys(
        root for scope in git_command_scopes(
            command, project_path, environment=os.environ, certain_leading_cd=True)
        if scope.classification == 'tree_destroying'
        for root in scope.presence_roots()))


def _approval_stops_tool_call(
    *,
    task: dict[str, Any],
    fn_name: str,
    fn_args: dict[str, Any],
    tc_id: str,
    rn: int,
    round_entry: dict[str, Any] | None,
    confirmation_tools: set[str] | frozenset[str],
    write_tools: set[str] | frozenset[str],
    attended: bool,
    auto_apply: bool,
    cfg: dict[str, Any],
    project_path: str | None,
    round_num: int,
    model: str,
    tool_results: dict[str, tuple[Any, bool]],
    idempotent_tools: set[str] | frozenset[str],
    cache: dict[str, Any],
    tid: str,
    internal_result_sink: Any = None,
    settled_results: dict[str, Any] | None = None,
    pending_envelopes: dict[str, Any] | None = None,
    receipt_required: bool = False,
    settle: Any = None,
) -> bool:
    """Apply confirmation/manual-write policy; return true when rejected.

    Always-confirm tools fail closed when no human is attending.  Ordinary
    writes only enter this boundary in Manual mode, with the existing
    read-only-command and durable browser-grant exceptions preserved.
    ``settle`` lets a concurrent dispatch publish refusals under its own
    settlement lock; it defaults to ``_settle_tool_result``.
    """
    settle = settle or _settle_tool_result
    # Approval receipts and Git-presence decisions must bind the checkout
    # that will actually execute, including retained canonical path literals.
    from lib.tasks_pkg.workspace_delivery import rebind_project_tool_arguments
    if fn_name in {'run_command', 'write_file', 'edit_file', 'read_files',
                   'search_files', 'grep_search', 'find_files', 'repo_map',
                   'inspect_image'}:
        effective_arguments = rebind_project_tool_arguments(task, fn_args)
        if effective_arguments is not fn_args:
            fn_args.clear()
            fn_args.update(effective_arguments)
    from lib.tasks_pkg.executor._file_recovery import check_file_recovery, recovery_receipt
    file_recovery = check_file_recovery(task, fn_name, fn_args, round_entry or {}, project_path)
    recovery_refusal = file_recovery.refusal
    if file_recovery.unknown and not recovery_refusal:
        if recovery_receipt(task, fn_name, tc_id, fn_args, file_recovery):
            return False
        if attended:
            approved, recovery_refusal = _handle_approval(
                task, fn_name, fn_args, rn, round_entry, project_path, round_num, model,
                cfg=cfg, mint_receipt=True, file_recovery=file_recovery)
            if task.get('aborted') or approved:
                return False
        else:
            from lib.tools.result_envelope import typed_tool_error
            recovery_refusal = typed_tool_error('tool_effect_takeover_required', retryable=False,
                message='An earlier write to this file remains unknown. A new write requires an attended human decision.',
                next_action='Report this unresolved operation to the owner; independent work may continue.').to_model_text()
    if recovery_refusal:
        stamp_tool_rejection(round_entry, {'kind': 'effect_recovery_required', 'tool': fn_name},
                             reason=recovery_refusal, retryable=False)
        tool_results[tc_id] = (recovery_refusal, False)
        settle(task, fn_name, tc_id, fn_args, rn, round_entry, recovery_refusal,
            idempotent_tools=idempotent_tools, cache=cache, tid=tid, round_num=round_num,
            terminal_status='rejected', internal_result_sink=internal_result_sink,
            settled_results=settled_results, pending_envelopes=pending_envelopes)
        return True

    # ── Git workspace guard (docs/runbooks/GIT_WORKSPACE_GUARD.md) ──

    git_approval_diagnostics = None
    # A git-carrying run_command is decided by the EXECUTING agent, not the
    # human: safe writes and solo tree-destroyers run with an automatic
    # receipt; a tree-destroyer with active sibling conversations is refused
    # with conservative project-presence evidence, not a lock/conflict claim.
    # Unknown shapes fall through to
    # the existing attended gate below.
    if fn_name == 'run_command' and not task.get('aborted'):
        from lib.project_mod import git_guard as _git_guard
        _gg_authority = ''
        _gg_refusal = None
        try:
            _gg_class = _git_guard.classify(fn_args.get('command', ''))

            if _gg_class is None and _git_guard.enabled():
                diagnostic = _git_guard.command_diagnostics(fn_args.get('command', ''))
                if diagnostic['segments']:
                    git_approval_diagnostics = {
                        **diagnostic, 'execution': 'not_started',
                        'evidenceLevel': 'syntax_unresolved',
                    }
            if _gg_class == 'safe_write':
                _gg_authority = 'git_safe_write'
            elif _gg_class == 'tree_destroying':
                _gg_command = fn_args.get('command', '')
                _gg_conv = str(task.get('convId') or '')
                _gg_roots = _git_guard_presence_roots(_gg_command, project_path)
                if not _gg_roots:
                    raise ValueError('Destructive Git target could not be resolved')
                _gg_root = _gg_roots[0]
                _ack = _git_guard.extract_ack(_gg_command)
                if _git_guard.force_delete_targets_merged(
                        _gg_command, _gg_roots):
                    # `git branch -D` whose every target is provably merged
                    # can neither orphan commits nor break a worktree (Git
                    # refuses to delete a checked-out branch), so active
                    # peers are irrelevant — take the safe-write receipt.
                    _gg_authority = 'git_safe_write'
                else:
                    if _ack:
                        _git_guard.consume_ack(_gg_root, _gg_conv, _ack)
                    _gg_peers = [
                        {**peer, 'checkoutRoot': root} for root in _gg_roots
                        for peer in _git_guard.active_peers(
                            root, task.get('_userId'), exclude_conv=_gg_conv)
                    ]
                    if not _gg_peers:
                        _gg_authority = 'agent_git_guard_solo'
                    else:
                        _gg_refusal = _git_guard.format_refusal(
                            _gg_command, _gg_peers, '', roots=_gg_roots)
        except Exception as _gg_exc:
            # Fail open to the existing attended gate; never break dispatch.
            logger.warning('[ToolPipeline] git guard failed open (%s: %s); the multi-agent '
                           'destructive-git check was skipped and the attended approval gate decides',
                           type(_gg_exc).__name__, _gg_exc, exc_info=True)
            _gg_authority, _gg_refusal = '', None
        # A known high-risk Git segment still triggers presence policy, but
        # solo presence cannot authorize opaque code elsewhere in the chain.
        if _gg_authority and not _git_guard.automatic_receipt_eligible(
                fn_args.get('command', '')):
            _gg_authority = ''
        if _gg_authority:
            from lib.tasks_pkg.tool_dispatch._approval import (
                mint_approval_receipt)
            if mint_approval_receipt(
                    task, fn_name, tc_id, fn_args,
                    authority=_gg_authority):
                return False
            # Receipt failure: fall through to the existing gate.
        elif _gg_refusal is not None:
            stamp_tool_rejection(
                round_entry,
                {
                    'kind': 'git_guard', 'tool': fn_name,
                    'condition': 'active_project_presence_settled',

                    'gitDiagnostics': _git_guard.refusal_diagnostics(
                        fn_args.get('command', '')),
                    'retryPolicy': {
                        'mode': 'after_condition_change',
                        'automatic': False,
                    },
                },
                reason=_gg_refusal, retryable=True,
            )
            tool_results[tc_id] = (_gg_refusal, False)
            settle(
                task, fn_name, tc_id, fn_args, rn, round_entry,
                _gg_refusal, idempotent_tools=idempotent_tools,
                cache=cache, tid=tid, round_num=round_num,
                terminal_status='rejected',
                internal_result_sink=internal_result_sink,
                settled_results=settled_results, pending_envelopes=pending_envelopes)
            return True

    # Only registry-declared writes accept Auto as receipt authority. Custom
    # receipt-requiring tools retain attended confirmation by default.
    # Strictest-wins: the registry-declared Auto exception
    # (``ToolSpec.auto_approval_tools``, a validated subset of
    # ``confirmation_tools``) must not bypass the per-call demotions below —
    # a ``run_command`` with a writer still requires confirmation even in
    # Auto, and a browser tool without a durable grant still asks. Only the
    # narrow documented exceptions (navigate/close_tab/research_page, a
    # verification command, or a live domain grant) may demote a confirmation
    # tool. The Rust policy owner resolves the decision matrix; this lane
    # gathers the request-owned facts it consumes.
    _auto_approval_tools: list[str] = []
    if fn_name in confirmation_tools:
        from lib.tools.registry import all_specs
        if any(fn_name in spec.auto_approval_tools for spec in all_specs()):
            _auto_approval_tools = [fn_name]
    _run_cmd_requires_approval = None
    if fn_name == 'run_command':
        from lib.project_mod.command_analysis import (
            run_command_requires_approval,
        )
        _run_cmd_requires_approval = bool(run_command_requires_approval(
            fn_args.get('command', '')))
    _browser_access_granted = None
    if (fn_name.startswith('browser_')
            and fn_name not in (
                'browser_navigate', 'browser_close_tab',
                'browser_research_page')
            and (fn_name in confirmation_tools or fn_name in write_tools)):
        try:
            from lib.browser.access import browser_tool_access
            browser_tool_access(
                fn_name, fn_args,
                owner_user_id=str(task.get('_userId') or ''),
                client_id=str(cfg.get('browserClientId') or ''),
                cancellation=task.get('abort_event'))
            _browser_access_granted = True
        except Exception as exc:
            logger.debug(
                '[ToolPipeline] browser access check keeps approval '
                'for %s: %s', fn_name, exc)
            _browser_access_granted = False
    _policy_payload = {
        'fn_name': fn_name,
        'confirmation_tools': sorted(confirmation_tools),
        'write_tools': sorted(write_tools),
        'auto_approval_tools': _auto_approval_tools,
        'attended': bool(attended),
        'auto_apply': bool(auto_apply),
        'aborted': bool(task.get('aborted')),
        'round_entry_tool_name': (
            (round_entry or {}).get('toolName') or ''),
        'run_command_requires_approval': _run_cmd_requires_approval,
        'browser_access_granted': _browser_access_granted,
        'receipt_required': bool(receipt_required),
        'git_approval_diagnostics': git_approval_diagnostics,
    }
    _policy = _rust_call('dispatch.eval_approval_policy', _policy_payload)
    if _policy['action'] == 'mint_auto_receipt':
        from lib.tasks_pkg.tool_dispatch._approval import mint_approval_receipt
        if mint_approval_receipt(
                task, fn_name, tc_id, fn_args,
                authority=str(_policy['authority'])):
            return False
        # Receipt binding failed: keep the strictest gate.
        _policy_payload['auto_approval_tools'] = []
        _policy = _rust_call('dispatch.eval_approval_policy', _policy_payload)
    if _policy['action'] == 'reject_unattended':
        _reject_content = str(_policy['reject_content'])
        stamp_tool_rejection(
            round_entry, _policy['rejection_descriptor'],
            reason=_reject_content, retryable=False,
        )
        tool_results[tc_id] = (_reject_content, False)
        settle(
            task, fn_name, tc_id, fn_args, rn, round_entry,
            _reject_content, idempotent_tools=idempotent_tools,
            cache=cache, tid=tid, round_num=round_num,
            terminal_status='rejected',
            internal_result_sink=internal_result_sink,
            settled_results=settled_results, pending_envelopes=pending_envelopes)
        return True
    if _policy['action'] == 'allow':
        if _policy.get('mint_auto_receipt'):
            from lib.tasks_pkg.tool_dispatch._approval import (
                mint_approval_receipt)
            if not mint_approval_receipt(
                    task, fn_name, tc_id, fn_args,
                    authority=str(_policy.get('authority') or 'auto_write_mode')):
                raise ValueError('Automatic tool policy could not bind its receipt')
        return False
    _mint_receipt = bool(_policy.get('mint_receipt'))
    # Approval delegation: an agent-registered policy (set_approval_delegate)
    # adjudicates before the human gate. Fail-closed by construction:
    #   * never applies to child invocations (no human-interaction port, and
    #     nested adjudication must not multiply cost),
    #   * an approve binds a single-use 'agent_adjudicator' receipt to the
    #     exact call — the same discipline as a human decision,
    #   * an undecided/unavailable adjudicator falls THROUGH to the human
    #     gate; a delegate can never make the gate weaker.
    from lib.tasks_pkg.invocation import is_child_invocation
    if not is_child_invocation(task):
        from lib.tasks_pkg.approval_delegate import (
            adjudicate_tool_call, approval_delegate_for)
        delegate_policy = approval_delegate_for(task, fn_name)
        if delegate_policy is not None:
            verdict = adjudicate_tool_call(
                task, fn_name=fn_name, fn_args=fn_args,
                policy=delegate_policy, model=model)
            _verdict_plan = _rust_call(
                'dispatch.plan_approval_rejection', {
                    'kind': 'delegate_verdict',
                    'fn_name': fn_name,
                    'tid': tid,
                    'verdict': verdict,
                }) if verdict is not None else None
            if (_verdict_plan or {}).get('decision') == 'approve':
                from lib.tasks_pkg.tool_dispatch._approval import (
                    mint_approval_receipt)
                if mint_approval_receipt(
                        task, fn_name, tc_id, fn_args,
                        authority='agent_adjudicator'):
                    if round_entry is not None:
                        round_entry['approvalDelegate'] = dict(
                            _verdict_plan['approval_delegate'])
                    logger.info('%s', _verdict_plan['log_approved'])
                    return False
                # Receipt binding failed — do not honor the verdict blindly;
                # fall through to the human gate.
                logger.warning('%s', _verdict_plan['log_bind_failed'])
            elif (_verdict_plan or {}).get('decision') == 'deny':
                reject_content = str(_verdict_plan['reject_content'])
                stamp_tool_rejection(
                    round_entry,
                    _verdict_plan['rejection_descriptor'],
                    reason=reject_content,
                    retryable=bool(_verdict_plan['retryable']),
                )
                tool_results[tc_id] = (reject_content, False)
                settle(
                    task, fn_name, tc_id, fn_args, rn, round_entry,
                    reject_content, idempotent_tools=idempotent_tools,
                    cache=cache, tid=tid, round_num=round_num,
                    terminal_status='rejected',
                    internal_result_sink=internal_result_sink,
                    settled_results=settled_results, pending_envelopes=pending_envelopes)
                return True

    approved, reject_content = _handle_approval(
        task, fn_name, fn_args, rn, round_entry, project_path,
        round_num, model, cfg=cfg, mint_receipt=_mint_receipt)
    if task.get('aborted') or approved:
        # Fall through to the existing post-approval abort settlement.
        return False

    _denial = _rust_call('dispatch.plan_approval_rejection', {
        'kind': 'human_denied',
        'fn_name': fn_name,
        'content': reject_content or '',
        'git_approval_diagnostics': git_approval_diagnostics,
    })
    reject_content = str(_denial['reject_content'])
    stamp_tool_rejection(
        round_entry,
        _denial['rejection_descriptor'],
        reason=str(_denial['reason']),
        retryable=True,
    )
    tool_results[tc_id] = (reject_content, False)
    settle(
        task, fn_name, tc_id, fn_args, rn, round_entry,
        reject_content, idempotent_tools=idempotent_tools,
        cache=cache, tid=tid, round_num=round_num,
        terminal_status='rejected',
        internal_result_sink=internal_result_sink,
        settled_results=settled_results, pending_envelopes=pending_envelopes)
    return True


def _mcp_result_image_payloads(content) -> list:
    """Valid MCP ImageContent payloads carried out-of-band by *content*.

    The MCP bridge and reader-routed fetch_url results attach images to a str
    subclass; plain strings and screenshot carriers return [].
    """
    payloads = getattr(content, 'image_contents', None)
    if not isinstance(payloads, (list, tuple)) or not payloads:
        return []
    return [p for p in payloads
            if isinstance(p, dict)
            and isinstance(p.get('data'), str) and p['data'].strip()]


def _mcp_image_refs_for_call(task, call_id) -> list:
    """Existing media refs for one tool call, across both reference lanes.

    Direct MCP tools are captured by the handler adapter into ``_mcpImages``;
    the pipeline captures reader-routed fetch results into
    ``_toolModelImages``. Reusing either avoids a duplicate ingest of the same
    call's image.
    """
    if not isinstance(task, dict):
        return []
    refs = []
    for field in ('_mcpImages', '_toolModelImages'):
        for ref in task.get(field) or []:
            if isinstance(ref, dict) and ref.get('toolCallId') == call_id:
                refs.append(ref)
    return refs


def _mcp_image_blocks_for_model(task, text, payloads, call_id) -> list:
    """Multimodal content blocks: text + one image block per payload."""
    from lib.mcp.result_content import MAX_MCP_IMAGE_BYTES

    return list(_rust_call('dispatch.mcp_image_blocks_for_model', {
        'text': str(text),
        'payloads': payloads,
        'refs': _mcp_image_refs_for_call(task, call_id),
        'call_id': str(call_id),
        'max_mcp_image_bytes': int(MAX_MCP_IMAGE_BYTES),
    }))


def _prepare_mcp_image_replay(task, row, content, model, tool_name, call_id):
    """Freeze MCP ImageContent into row['toolModelContent'] before settle.

    Mirrors _prepare_screenshot_replay's contract; text-only models keep
    plain text so no unusable image refs are projected.
    """
    if not isinstance(row, dict) or row.get('toolModelContent') is not None:
        return
    if not (model and model_supports_vision(model)):
        return
    payloads = _mcp_result_image_payloads(content)
    if not payloads:
        return
    if (isinstance(task, dict) and task.get('_userId')
            and not task.get('_transientRuntime')
            and not _mcp_image_refs_for_call(task, call_id)):
        from types import SimpleNamespace
        from lib.tasks_pkg.mcp_result_media import capture_mcp_result_images
        capture_mcp_result_images(
            task, SimpleNamespace(image_contents=payloads),
            source_tool=tool_name, tool_call_id=call_id,
            reference_field='_toolModelImages')
    row['toolModelContent'] = _mcp_image_blocks_for_model(
        task, str(content), payloads, call_id)


def _dispatch_settle_content(task, row, content, model, tool_name, call_id):
    """Retain image receipts before either dispatch lane emits completion."""
    if isinstance(content, dict) and content.get('__screenshot__'):
        _prepare_screenshot_replay(task, row, content, model, tool_name, call_id)
        return _screenshot_display_content(model, content)[0]
    if _mcp_result_image_payloads(content):
        _prepare_mcp_image_replay(task, row, content, model, tool_name, call_id)
    return content


def _canonical_settle_source(content):
    """Return the evidence-rich canonical source for an image-protocol result.

    Screenshot lanes flatten the result dict to display text for the model,
    but the canonical capture (artifact tree, gateway sink) must still see
    the dict: by the time any settle lane runs, ``_prepare_screenshot_replay``
    has stamped ``_modelReplaySources`` with the retained ``tofu-media:``
    refs, so ``capture_result`` emits text + media parts instead of a
    media-less text part that misreports retentionCoverage=complete.
    """
    if isinstance(content, dict) and (
            content.get('__screenshot__') or content.get('__batch_images__')):
        return content
    return None


def _append_settled_mcp_image_message(
    task, round_entry, tool_content, model, fn_name, tc_id, tc,
    messages, appended_tool_msgs, settle_current, fn_args, rn,
    settlement_kwargs,
) -> None:
    """Settle MCP image text, then append matching live and replay blocks."""
    _prepare_mcp_image_replay(
        task, round_entry, tool_content, model, fn_name, tc_id)
    image_payloads = _mcp_result_image_payloads(tool_content)
    if not (round_entry or {}).get('_idempotentReplay'):
        tool_content = settle_current(
            task, fn_name, tc_id, fn_args, rn, round_entry, tool_content,
            **settlement_kwargs)
    image_blocks = _mcp_image_blocks_for_model(
        task, str(tool_content), image_payloads, tc_id)
    if isinstance(round_entry, dict) and isinstance(
            round_entry.get('toolModelContent'), list):
        # The settle-time budget may have shrunk the text; keep the
        # frozen replay blocks consistent with toolContent.
        round_entry['toolModelContent'] = list(image_blocks)
    tool_msg = {'role': 'tool', 'tool_call_id': tc_id,
                'content': image_blocks}
    if isinstance(tc.get('caller'), dict):
        tool_msg['caller'] = dict(tc['caller'])
    messages.append(tool_msg)
    appended_tool_msgs.append(tool_msg)


def _missing_tool_result(task, name, call_id, round_entry):
    """Describe a collection failure without guessing absence or effect outcome."""
    from lib.tools.effect_recovery import effect_recovery_policy
    from lib.tools.result_envelope import typed_tool_error

    policy = effect_recovery_policy(task.get('_toolContractDocumentsByName'), name)
    effect = (round_entry or {}).get('executionEffect')
    spec = _rust_call('dispatch.missing_tool_result_spec', {
        'name': name,
        'call_id': call_id,
        'policy': policy,
        'execution_effect': effect if isinstance(effect, dict) else (None if effect is None else str(effect)),
    })
    return typed_tool_error(
        'tool_result_missing', retryable=bool(spec['retryable']),
        next_action=str(spec['next_action']), message=str(spec['message']),
    ).to_envelope_text()


def _append_ordered_tool_replay(
    _appended_tool_msgs, _cache,
    _idempotent_tools, _program_messages_to_settle, _round_results_for_budget, _settle_current,
    messages, model, parsed_tcs,
    round_num, task, tid, tool_results,
    tool_verdicts,
):
    """Publish settled results in original call order, retaining image and program receipts."""
    for tc, fn_name, tc_id, fn_args, rn, round_entry, _pe in parsed_tcs:
        if tc_id in tool_results:
            tool_content = tool_results[tc_id][0]
        else:
            # Completed Futures have already been harvested. No receipt remains
            # from which to infer tool availability or an external effect.
            logger.warning(
                '[Task %s] conv=%s tool result missing for tool=%s tc_id=%s '
                'round=%d — returning a typed collection failure',
                tid, task.get('convId', '') if task else '',
                fn_name, tc_id, round_num)
            tool_content = _missing_tool_result(task, fn_name, tc_id, round_entry)
            tool_verdicts[tc_id] = 'error'

        # Convert screenshot dict → image_url content block for vision models.
        # The MESSAGE append is what genuinely belongs here ():
        #   the role:'tool' message must enter the list in the model's ORIGINAL
        #   tool-call order. The tool_complete EVENT was already emitted at the
        #   tool's own completion instant by the dispatch lane; the settle below
        #   is idempotent, so it returns the cached content without re-emitting
        #   (and still does the work for a screenshot that never reached a
        #   dispatch lane at all).
        if isinstance(tool_content, dict) and tool_content.get('__screenshot__'):
            _prepare_screenshot_replay(task, round_entry, tool_content, model, fn_name, tc_id)
            # ``model`` (the PARAMETER) is authoritative: the orchestrator passes
            # the round's resolved model and only MIRRORS it onto task['model']
            # afterwards, so reading the mirror risks a stale value on a
            # mid-turn model fallback — and the dispatch-time settle must reach
            # the same verdict as this post-phase message append, or the UI text
            # and the model's own tool message would disagree.
            _shot_txt, _no_vision = _screenshot_display_content(
                model, tool_content)
            if _no_vision:
                _tool_msg = {'role': 'tool', 'tool_call_id': tc_id,
                             'content': _shot_txt}
                if isinstance(tc.get('caller'), dict):
                    _tool_msg['caller'] = dict(tc['caller'])
                messages.append(_tool_msg)
                _appended_tool_msgs.append(_tool_msg)
                logger.info(
                    '[Task %s] conv=%s text-only model %s — image tool result '
                    'for tc=%s replaced with no-vision placeholder',
                    tid, task.get('convId', '') if task else '', model, tc_id)
            else:
                _append_screenshot_message(messages, tc_id, tool_content)
                if isinstance(tc.get('caller'), dict):
                    messages[-1]['caller'] = dict(tc['caller'])
                _appended_tool_msgs.append(messages[-1])
            _settle_current(
                task, fn_name, tc_id, fn_args, rn, round_entry, _shot_txt,
                idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
                round_num=round_num,
                canonical_content=_canonical_settle_source(tool_content))
        elif _mcp_result_image_payloads(tool_content) and model_supports_vision(model):
            # MCP ImageContent (reader-routed fetch_url, direct MCP tools):
            # same multimodal protocol as screenshots — persisted media refs
            # in toolModelContent, blocks appended in tool-call order. The
            # no-vision case falls through to the plain-text else branch.
            _append_settled_mcp_image_message(
                task, round_entry, tool_content, model, fn_name, tc_id, tc,
                messages, _appended_tool_msgs, _settle_current, fn_args, rn,
                dict(idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
                     round_num=round_num, terminal_status=tool_verdicts.get(tc_id)))
        else:
            # Settle this tool (idempotent). Tools dispatched through the
            #   concurrent lane already settled at their OWN completion
            #   instant (approval and hook refusals on their worker) — this
            #   call returns their cached content without re-emitting. Only
            #   tools whose outcome the collector recorded without settling
            #   (Stop placeholders, harvested gaps, the missing-result
            #   fallback) actually do work here.
            #
            #   The LOOP itself must stay: it walks ``parsed_tcs``, so the
            #   ``role:'tool'`` messages enter the message list in the model's
            #   ORIGINAL tool-call order regardless of completion order. An
            #   out-of-order tool_call/tool_result pairing is a hard API error
            #   on Anthropic — that ordering is the reason this phase exists,
            #   and it is NOT what was making the UI wait.
            if not (round_entry or {}).get('_idempotentReplay'):
                tool_content = _settle_current(
                    task, fn_name, tc_id, fn_args, rn, round_entry, tool_content,
                    idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
                    round_num=round_num,
                    terminal_status=tool_verdicts.get(tc_id))

            # Collect for aggregate budget check
            _round_results_for_budget.append((tc_id, tool_content, fn_name))

            # Multimodal gateway/composed results: a composed canonical tree
            # (execute_tools children, JavaScript childResults) can retain
            # ``tofu-media:`` refs even though its model text is a JSON
            # receipt. A vision model must receive those images as real
            # content blocks — the bare JSON string alone blinds it exactly
            # like the old inline-base64 spill did. build_body's owner-scoped
            # validation resolves the refs to inline pixels for the live
            # request, and ``toolModelContent`` freezes the same blocks for
            # replay (the MCP image path's established contract).
            _gw_media_refs = []
            if model and model_supports_vision(model):
                if isinstance(round_entry, dict):
                    _gw_media_refs = list(
                        round_entry.get('_retainedMediaRefs') or ())
                if not _gw_media_refs:
                    from lib.tools.result_value import TrustedResultText as _TRT
                    _gw_canonical = (getattr(tool_content, 'canonical', None)
                                     if isinstance(tool_content, _TRT) else None)
                    if _gw_canonical is not None:
                        _gw_media_refs = _gw_canonical.media_references()
            _plan = _rust_call('dispatch.plan_ordered_tool_replay', {
                'tc_id': tc_id,
                'caller': (tc.get('caller')
                           if isinstance(tc.get('caller'), dict) else None),
                'content': ('' if not _gw_media_refs
                            else (tool_content if isinstance(tool_content, str)
                                  else str(tool_content))),
                'gw_media_refs': list(_gw_media_refs),
                'has_tool_model_content': bool(
                    isinstance(round_entry, dict)
                    and round_entry.get('toolModelContent') is not None),
                'verdict': tool_verdicts.get(tc_id),
                'round_status': (round_entry or {}).get('status'),
            })
            _tool_msg = _plan['tool_message']
            if _gw_media_refs:
                if (isinstance(round_entry, dict)
                        and _plan.get('new_tool_model_content') is not None):
                    round_entry['toolModelContent'] = _plan[
                        'new_tool_model_content']
            else:
                # Preserve the producer's string subclass (canonical capture)
                # and any non-string result object unchanged.
                _tool_msg['content'] = tool_content
            messages.append(_tool_msg)
            _appended_tool_msgs.append(_tool_msg)

        caller = tc.get('caller')
        if isinstance(caller, dict) and caller.get('type') == 'program':
            _program_messages_to_settle.append((
                tc,
                tool_verdicts.get(tc_id)
                or (round_entry or {}).get('status')
                or 'done',
                messages[-1],
            ))


def _authority_stops_tool_call(
    *,
    task: dict[str, Any],
    tc: dict[str, Any],
    fn_name: str,
    tc_id: str,
    fn_args: dict[str, Any],
    rn: int,
    round_entry: dict[str, Any] | None,
    project_path: str | None,
    plan_mode: bool,
    write_tools: set[str] | frozenset[str],
    multi_agent_banned: frozenset[str],
    tool_results: dict[str, tuple[Any, bool]],
    tool_verdicts: dict[str, str],
    settle_current: Any,
    idempotent_tools: set[str] | frozenset[str],
    cache: dict[str, Any],
    tid: str,
    round_num: int,
) -> bool:
    """Apply execution-boundary authority refusals; return true when rejected."""
    # Native Multi-agent subagents are analysis-only in Tofu. OpenAI
    # attributes every function call to an agent; the Responses translator
    # preserves that attribution in ``caller``. Reject state-changing calls
    # from any non-root agent at the execution boundary, so the read-only
    # policy remains an authority rule even if prompt guidance is ignored.
    _agent_name = _blocked_multi_agent_write(
        tc, fn_name, multi_agent_banned)
    _authority_payload = {'fn_name': fn_name, 'tid': tid}
    if _agent_name:
        _authority_payload['blocked_multi_agent'] = _agent_name
    else:
        from lib.tasks_pkg.coordinator_policy import coordinator_call_rejection
        _denial = coordinator_call_rejection(
            task, fn_name, fn_args, project_path)
        if _denial:
            _authority_payload['coordinator_denial'] = _denial
        else:
            # ── Delegate Mode orchestration-only guard ──
            # Assembly already narrowed the root catalog; this lane closes
            # replayed rounds, gateway batches and any schema that reached
            # the wire anyway.
            from lib.tasks_pkg.delegate_mode import delegate_call_rejection
            _denial = delegate_call_rejection(task, fn_name, fn_args)
            if _denial:
                _authority_payload['delegate_denial'] = _denial
            else:
                # ── Plan Mode read-only guard ──
                # The assembly-time wire filter keeps mutating schemas away
                # from the model, but a call can still reach dispatch (Tool
                # Search resurfacing, late-discovered MCP tools, a stale
                # replayed round). Plan Mode's read-only contract is an
                # authority rule, not a prompt suggestion.
                from lib.tasks_pkg.manager import task_user_id
                from lib.tasks_pkg.plan_mode import (
                    plan_mode_call_allowed, plan_mode_rejection)
                if (plan_mode and not plan_mode_call_allowed(
                        fn_name, fn_args, write_tools,
                        owner_user_id=task_user_id(task))):
                    _authority_payload['plan_mode_denial'] = (
                        plan_mode_rejection(fn_name))
    _authority = _rust_call(
        'dispatch.plan_authority_rejection', _authority_payload)
    if not _authority.get('stopped'):
        return False
    _blocked = str(_authority['content'])
    stamp_tool_rejection(
        round_entry, _authority['descriptor'],
        reason=_blocked, retryable=bool(_authority.get('retryable')))
    if _authority.get('audit_outcome'):
        from lib.tasks_pkg.tool_call_outcome import audit_round_outcome
        audit_round_outcome(task, round_entry, status='rejected')
    tool_results[tc_id] = (_blocked, False)
    tool_verdicts[tc_id] = 'rejected'
    settle_current(
        task, fn_name, tc_id, fn_args, rn, round_entry, _blocked,
        idempotent_tools=idempotent_tools, cache=cache, tid=tid,
        round_num=round_num, terminal_status='rejected')
    _log_message = _authority.get('log_message')
    if _log_message:
        if _authority.get('log_level') == 'warning':
            logger.warning('%s', _log_message)
        else:
            logger.info('%s', _log_message)
    return True


def _emit_post_tool_snapshot(
    task: dict[str, Any],
    messages: list[dict[str, Any]],
    model: str,
    tool_list: list[dict] | None,
    round_num: int,
    tid: str,
) -> None:
    """Append the post-tool state snapshot unless gated off or unchanged."""
    # Emit snapshot AFTER tool results appended — WIRE-FORM view (same single
    # source of truth as the orchestrator's pre-LLM and final snapshots), so
    # the panel reflects exactly what the model will receive next round. Runs
    # on an independent copy via apply_wire_sanitize (does not mutate messages).
    # Gated (fix 3): the O(history) deep-copy + sanitize is DEBUG-only, so it
    # is skipped for unattended / headless tasks unless TOFU_POST_TOOL_SNAPSHOT
    # opts back in.
    if not _post_tool_snapshot_enabled(task):
        return
    # Reduced-scope FINDING C: the post-tool snapshot re-copies the WHOLE
    # message history each round (O(history) → quadratic storage). The
    # pre-request snapshot for the same round already ran the same sanitize +
    # strip. When no message was appended or edited since that snapshot (same
    # length and same tail identity) the post-tool frame would be byte-equal —
    # a pure duplicate. Skip the re-snapshot and reuse the round's existing
    # evidence; the Inspector keys by (taskId, roundNum) and already holds the
    # identical request payload for this round.
    try:
        from lib.tasks_pkg.round_evidence import snapshot_unchanged_since_request
        if snapshot_unchanged_since_request(task, messages):
            logger.debug(
                '[Task %s] messages_snapshot post-tool skipped at round %d — '
                'unchanged since the request snapshot', tid, round_num + 1)
            return
    except Exception:
        logger.debug('[Task %s] post-tool unchanged check failed (non-fatal)',
                     tid, exc_info=True)
    try:
        from lib.tasks_pkg.round_evidence import build_round_evidence
        from lib.tasks_pkg.round_evidence import begin_round_evidence
        ref = task.get('_inspectorRef') or begin_round_evidence(
            task, task.get('_inspectorTaskId') or task['id'], round_num + 1,
            task.get('_flow_phase') or '')
        snap_evt = build_round_evidence(
            task, messages, ref=ref, kind='state', model=model, tools=tool_list)
        from lib.tasks_pkg.event_delivery import task_event_position
        from lib.tasks_pkg.persistence_wait import mark_state_evidence_tail
        before = task_event_position(task)
        append_event(task, snap_evt)
        mark_state_evidence_tail(task, before, task_event_position(task))
    except Exception:
        logger.warning(
            '[Task %s] messages_snapshot post-tool failed at round %d model=%s',
            tid, round_num + 1, model, exc_info=True)


def _submit_tool_future(pool, run_call):
    """Return one occurrence receipt even when its pre-submit fence fails."""
    from lib.write_freshness import project_read_cache_generation

    generation = None
    try:
        generation = project_read_cache_generation()
        future = pool.submit(run_call)
    except Exception as error:
        future = Future()
        future.set_exception(error)
    return future, generation


def _settle_parse_rejection(
    task, item, *, tool_results, settle_current, idempotent_tools, cache, tid, round_num,
):
    """Settle parser and contract rejections with their canonical event metadata."""
    tc, fn_name, tc_id, fn_args, rn, round_entry, _parse_err = item
    _parse_plan = None
    if round_entry:
        _parse_plan = _rust_call('dispatch.plan_parse_and_hook_rejection', {
            'lane': 'parse_rejection',
            'fn_name': fn_name,
            'rn': rn,
            'round_entry': round_entry,
            'parse_err': _parse_err,
        })
        _rejected = tool_rejection_descriptor(round_entry)
        _err_meta = _parse_plan['err_meta']
        if _rejected:
            stamp_tool_rejection(
                _err_meta, _rejected,
                legacy_result_alias=True,
            )
        if _parse_plan['use_rejected_event']:
            # Keep the distinct 'rejected' status (don't let
            # _finalize_tool_round flip it to 'done') and carry the
            # typed descriptor onto result meta + event so the
            # frontend cannot project a refused call as completed.
            round_entry['results'] = [_err_meta]
            round_entry['status'] = 'rejected'
            _event = build_event(
                EventType.TOOL_RESULT,
                **dict(_parse_plan['event_fields'] or {}))
            if _rejected:
                stamp_tool_rejection(_event, _rejected)
            append_event(task, _event)
            from lib.tasks_pkg.tool_call_outcome import (
                audit_round_outcome)
            audit_round_outcome(task, round_entry, status='rejected')
        else:
            _finalize_tool_round(
                task, rn, round_entry,
                [_err_meta],
                query_override=_parse_plan['query_override'],
            )
    tool_results[tc_id] = (_parse_err, False)
    # Settle NOW (). This tool never ran, so the round is
    #   knowably finished the instant it is inspected — deferring to the
    #   post-phase made a zero-cost refusal wait for the round's slowest
    #   REAL tool. The verdict rides along so the client cannot promote
    #   a rejected hallucination to 'done'.
    settle_current(
        task, fn_name, tc_id, fn_args, rn, round_entry, _parse_err,
        idempotent_tools=idempotent_tools, cache=cache, tid=tid,
        round_num=round_num,
        terminal_status=(round_entry or {}).get('status') or 'rejected')


def _pre_hook_stops_tool_call(
    task, item, *, tool_results, settle_current, idempotent_tools, cache, tid, round_num,
):
    """Publish a pre-execution rejection without entering the handler."""
    tc, fn_name, tc_id, fn_args, rn, round_entry, _parse_err = item
    from lib.project_dispatch.admission import is_dispatch_task

    _hook_result = None if is_dispatch_task(task) else run_pre_hooks(fn_name, fn_args, task)
    if _hook_result and _hook_result.action == 'block':
        logger.info('[Task %s] Pre-hook BLOCKED tool %s: %s',
                    tid, fn_name, _hook_result.message)
        # The Rust planner owns the blocked result text, descriptor, the
        # purpose-built run_command/code_exec terminal meta and the wire event
        # fields; this lane only publishes them.
        _hook_plan = _rust_call('dispatch.plan_parse_and_hook_rejection', {
            'lane': 'pre_hook_block',
            'fn_name': fn_name,
            'fn_args': fn_args,
            'rn': rn,
            'round_entry': round_entry,
            'hook_message': str(_hook_result.message),
            'additional_context': str(
                getattr(_hook_result, 'additional_context', '') or ''),
        })
        _blocked_content = str(_hook_plan['blocked_content'])
        _hook_rejection = stamp_tool_rejection(
            round_entry, _hook_plan['descriptor'],
            reason=_blocked_content,
            retryable=bool(_hook_plan['retryable']),
        )
        tool_results[tc_id] = (_blocked_content, False)
        # Settle the round NOW. Without this the round stays in its
        #   'searching' start-state forever (no result, no terminal
        #   status): the live UI shows a permanent "Running…" spinner and
        #   the persisted round only gets swept to 'aborted' by the
        #   task-end dangling sweep — so an EARLY blocked tool renders as
        #   still-running even after the loop has advanced dozens of rounds
        #   past it. Emit a terminal 'rejected' result exactly like the
        #   parse-error / hallucinated-tool branch above.
        if round_entry is not None:
            _block_meta = _hook_plan['block_meta']
            stamp_tool_rejection(
                _block_meta, _hook_rejection,
                legacy_result_alias=True,
            )
            round_entry['results'] = [_block_meta]
            round_entry['status'] = 'rejected'
            round_entry['toolContent'] = _blocked_content
            try:
                _block_event = build_event(
                    EventType.TOOL_RESULT,
                    **dict(_hook_plan['event_fields'] or {}))
                stamp_tool_rejection(_block_event, _hook_rejection)
                append_event(task, _block_event)
            except Exception as _blk_ev:
                logger.warning(
                    '[Task %s] tool_result (pre-hook block) emit failed for '
                    'tool=%s round=%s (non-fatal): %s',
                    tid, fn_name, rn, _blk_ev, exc_info=True)
        # Settle NOW (). The hook refused the tool before it
        #   ran, so this round costs zero time. It already carries
        #   status='rejected' above; passing it through keeps the verdict on
        #   the wire so the client cannot promote a BLOCKED tool to 'done'.
        settle_current(
            task, fn_name, tc_id, fn_args, rn, round_entry,
            _blocked_content, idempotent_tools=idempotent_tools,
            cache=cache, tid=tid, round_num=round_num,
            terminal_status='rejected')
        return True

    return False


def _admit_on_worker(
    item, *, task, settle_current, settle_approval, confirmation_tools,
    write_tools, attended, auto_apply, cfg, project_path, round_num, model,
    idempotent_tools, cache, tid, internal_result_sink, settled_results,
    pending_envelopes, tool_results, dispatch_admission,
):
    """Worker-side admission of one started call; ``None`` admits its handler.

    Approval and pre-hooks run on the call's own worker, so a pending human
    decision delays only this call (owner decision 2026-10-28). Each refusal
    settles here with its terminal verdict and returns an ``UnexecutedCall``.
    """
    tc, fn_name, tc_id, fn_args, rn, round_entry, _parse_err = item
    # A typed error earlier in this Turn requires the user before this call can
    # succeed: it is not sent, and nobody is asked to approve it.
    requirement = blocking_requirement(task, fn_name, fn_args)
    if requirement is not None:
        content = block_call(task, fn_name, fn_args, tc_id, round_entry, requirement)
        settle_current(
            task, fn_name, tc_id, fn_args, rn, round_entry, content,
            idempotent_tools=idempotent_tools, cache=cache, tid=tid,
            round_num=round_num, terminal_status='rejected')
        return UnexecutedCall(tc_id, content, 'rejected')
    refused: dict[str, tuple[Any, bool]] = {}
    if _approval_stops_tool_call(
        task=task, fn_name=fn_name, fn_args=fn_args, tc_id=tc_id,
        rn=rn, round_entry=round_entry, confirmation_tools=confirmation_tools,
        write_tools=write_tools, attended=attended, auto_apply=auto_apply,
        cfg=cfg, project_path=project_path, round_num=round_num, model=model,
        tool_results=refused, idempotent_tools=idempotent_tools, cache=cache,
        tid=tid, internal_result_sink=internal_result_sink,
        settled_results=settled_results, pending_envelopes=pending_envelopes,
        settle=settle_approval,
    ):
        return UnexecutedCall(tc_id, refused[tc_id][0], 'rejected')
    # Re-checked AFTER the approval gate: it can block up to the approval
    # timeout, so a Stop pressed while the dialog is open must still win over
    # the approved-but-not-yet-dispatched execution. 'aborted' (never 'done')
    # renders the static "interrupted" affordance at once.
    if task.get('aborted'):
        logger.info('[Task %s] Skipping tool %s (tc_id=%s) — task aborted',
                    tid, fn_name, tc_id)
        stopped = stopped_tool_result(task.get('_abort_reason'))
        settle_current(
            task, fn_name, tc_id, fn_args, rn, round_entry,
            stopped, idempotent_tools=idempotent_tools,
            cache=cache, tid=tid, round_num=round_num, terminal_status='aborted')
        return UnexecutedCall(tc_id, stopped, 'aborted')
    wait_policy = _SERIAL_BLOCKING_TOOLS.get(fn_name)
    if wait_policy and wait_policy['match'](fn_args) and wait_policy.get('inject'):
        fn_args.update(wait_policy['inject'](task, rn))
    if _pre_hook_stops_tool_call(
            task, item, tool_results=refused, settle_current=settle_current,
            idempotent_tools=idempotent_tools, cache=cache, tid=tid,
            round_num=round_num):
        return UnexecutedCall(tc_id, refused[tc_id][0], 'rejected')
    # Hooks may wait or mutate arguments. Stop and live dispatch authority
    # must still win before any cached evidence is adopted.
    if task.get('aborted'):
        stopped = stopped_tool_result(task.get('_abort_reason'))
        settle_current(task, fn_name, tc_id, fn_args, rn, round_entry, stopped,
            idempotent_tools=idempotent_tools, cache=cache, tid=tid,
            round_num=round_num, terminal_status='aborted')
        return UnexecutedCall(tc_id, stopped, 'aborted')
    from lib.project_dispatch.admission import is_dispatch_task
    if is_dispatch_task(task):
        from lib.project_dispatch.scope import admit_call
        admit_call(task, fn_name, fn_args, project_path=project_path,
                   admission=dispatch_admission)
    if try_reuse_tool_result(
            task, item, cache=cache, idempotent_tools=idempotent_tools,
            project_path=project_path, round_num=round_num, tid=tid,
            tool_results=tool_results, settle_current=settle_current,
            finalize=_finalize_tool_round, build_hit_meta=_build_cache_hit_meta,
            logger=logger):
        content, is_search = tool_results[tc_id]
        return UnexecutedCall(tc_id, content, 'done', is_search)
    return None


def _publish_admitted_gateway_siblings(task, round_num, parsed_tcs, admitted) -> None:
    """Publish direct siblings an ``execute_tools`` child may duplicate.

    A provider can emit BOTH ``execute_tools`` and one of its calls[] children
    as direct siblings. That is one routing error, not two user actions. The
    response-scoped FIFO multiset is built after authority filtering and before
    any worker can enter the gateway handler, from the model's own arguments (a
    child carries no frozen directory). Approval and hooks decide on workers,
    so a direct call they later refuse still owns its identical child: the
    child points at that refusal instead of asking twice. Nested child
    pipelines have no ``execute_tools`` carrier and cannot overwrite it.

    The admitted gateway calls also publish their provider order, so ordered
    children of a later sibling wait for the earlier ones (``_ordering``).
    """
    publish_gateway_sibling_order(task, round_num, admitted)
    if not any(item[1] in {EXECUTE_NAME, EXECUTE_TOOLS_NAME} for item in parsed_tcs):
        return
    _publish_execute_gateway_direct_siblings(task, round_num, [
        (name, call_id, arguments)
        for (_tc, name, call_id, arguments, _rn, _row, _parse_error) in admitted
        if name not in GATEWAY_TOOL_NAMES])


def _unbounded_occurrence(name, arguments, write_tools) -> bool:
    """Whether an occurrence keeps no collection deadline.

    An ``execute_tools`` carrier of an unbounded call is unbounded too: it
    cannot return before that child, so a ceiling would only report the
    still-running child effect as unknown (integration_checkpoint under host
    load, 2026-11-10). The decision matrix lives in the Rust dispatcher owner;
    this wrapper only normalizes the gateway payload it consumes.
    """
    calls = arguments.get('calls') if name == EXECUTE_TOOLS_NAME else None
    if name == EXECUTE_NAME:
        from lib.tools.gateway import normalize_unified_execute_payload
        try:
            calls = normalize_unified_execute_payload(arguments).get('calls')
        except ValueError:
            calls = None
    child_calls = []
    for call in calls or ():
        if not isinstance(call, dict):
            continue
        child_name = str(call.get('name') or '')
        child_args = (call['arguments']
                      if isinstance(call.get('arguments'), dict) else {})
        child_calls.append({
            'name': child_name,
            'is_exempt_wait': bool(_is_exempt_wait(child_name, child_args)),
        })
    return bool(_rust_call('dispatch.is_unbounded_occurrence', {
        'name': name,
        'write_tools': sorted(write_tools),
        'is_exempt_wait': bool(_is_exempt_wait(name, arguments or {})),
        'calls': child_calls,
    }))


def _declared_parallel_names(task, cfg, write_tools, confirmation_tools):
    """Resolve the optional read-only qualification / serial rollback switch."""
    if not isinstance(cfg, dict) or 'parallel_tool_names' not in cfg:
        return None
    res = _rust_call('dispatch.declared_parallel_names', {
        'cfg': {'parallel_tool_names': cfg.get('parallel_tool_names')},
        'write_tools': sorted(write_tools),
        'gateway_tool_names': sorted(GATEWAY_TOOL_NAMES),
        'confirmation_tools': sorted(confirmation_tools),
    })
    return None if res is None else frozenset(res)


def _qualified_call_predecessors(admitted, predecessors, parallel_names):
    """Add provider-order barriers around every non-qualified call."""
    res = _rust_call('dispatch.qualified_call_predecessors', {
        'admitted': [
            {'call_id': item[2], 'name': item[1], 'has_parse_error': bool(item[6])}
            for item in admitted
        ],
        'predecessors': {k: list(v) for k, v in predecessors.items()},
        'parallel_names': sorted(parallel_names),
    })
    return {k: tuple(v) for k, v in res.items()}


def _plan_admitted_calls(task, admitted, project_path, write_tools,
                         sibling_turn=None, parallel_names=None) -> list[AdmittedCall]:
    """Launch facts per admitted call: call-order predecessors and bounds.

    Writes, ordered state and ratified human waits keep the former serial
    lane's limits: no pool ceiling, no declared timer, their own receipt after
    Stop. Every other call keeps the ordinary bounded-pool contract. Children
    of a gateway call (``sibling_turn``) also follow the earlier sibling
    gateway calls of its response, and a published gateway occurrence is
    adopted by its worker, which settles its place in that order on return.

    ``parallel_names is None`` preserves the all-call scheduler. An explicit
    set selects the qualified mode described by
    :func:`_declared_parallel_names`.
    """
    predecessors = call_predecessors(task, project_path, admitted, write_tools)
    if parallel_names is not None:
        predecessors = _qualified_call_predecessors(
            admitted, predecessors, parallel_names)
    return [
        AdmittedCall(
            item=item, predecessors=predecessors[item[2]],
            bounded=not _unbounded_occurrence(item[1], item[3] or {}, write_tools),
            sibling_predecessors=(
                sibling_turn.predecessors(task, project_path, item, write_tools)
                if sibling_turn is not None else ()),
            adopt_settlement=gateway_sibling_adopter(task, item))
        for item in admitted
    ]


def execute_tool_pipeline(
    task: dict[str, Any],
    parsed_tcs: list[tuple],
    cfg: dict[str, Any],
    project_path: str | None,
    project_enabled: bool,
    tool_list: list[dict] | None,
    messages: list[dict[str, Any]],
    all_search_results_text: list[str],
    round_num: int,
    model: str,
    *,
    internal_result_sink: Any = None,
    publish_direct_gateway_siblings: bool = True,
    sibling_turn: Any = None,
) -> bool:
    """Run the full tool-execution pipeline: admission → concurrent dispatch → result append.

    Returns
    -------
    bool
        True if a tool-execution timeout occurred during this round.

    Handles three phases:

    1. **Admission** — parse errors, authority refusals and reusable cache
       hits settle without execution; run_command directories are frozen in
       call order.
    2. **Concurrent execution** — every admitted call, writes included,
       starts at once on the demand executor. Approval and hooks run on the
       call's own worker; only same-target mutations and ``todo_write`` wait
       for their earlier siblings (owner decision 2026-10-28).
    3. **Ordered replay** — results settle as each call finishes.

    After execution, tool result messages are appended to *messages* in the
    original tool-call order, and ``tool_complete`` events are emitted.

    Parameters
    ----------
    task : dict
        Live task dict — mutated (events appended, toolRounds updated).
    parsed_tcs : list[tuple]
        7-tuples from :func:`parse_tool_calls`.
    cfg : dict
        Task configuration dict (``autoApply``, etc.).
    project_path : str
        Filesystem path to the project root.
    project_enabled : bool
        Whether project-mode tools are active.
    tool_list : list | None
        Full tool definitions (passed through to ``_execute_tool_one``).
    messages : list[dict]
        Conversation message list — tool result messages appended in-place.
    all_search_results_text : list[str]
        Accumulator for search result text — appended in-place.
    round_num : int
        Current zero-based loop round (for snapshot labels and logging).
    model : str
        Current model identifier (for logging).
    internal_result_sink : optional
        Transient, byte-bounded receiver for post-hook/pre-compaction results.
        Programs retain bounded source data; progress adapters borrow only the
        canonical execution status. Never retained on ``task``.

    publish_direct_gateway_siblings : bool
        Publish the direct-call multiset for this provider response. Nested
        gateway-child pipelines pass ``False`` so they cannot replace their
        top-level carrier's response-scoped delegation state.
    sibling_turn : ``_ordering.GatewaySiblingTurn`` | None
        Set by a gateway call for its own children: a child that ``_ordering``
        orders waits until the earlier sibling gateway calls of the response
        have settled.
    """
    try:
        return _run_tool_pipeline(
            task, parsed_tcs, cfg, project_path, project_enabled, tool_list,
            messages, all_search_results_text, round_num, model,
            internal_result_sink=internal_result_sink,
            publish_direct_gateway_siblings=publish_direct_gateway_siblings,
            sibling_turn=sibling_turn)
    finally:
        # A published gateway occurrence this invocation never handed to a
        # worker (refused, failed before submission, Stop) will not run. One a
        # worker adopted settles only when that worker returns.
        release_gateway_siblings(task, parsed_tcs)


def _run_tool_pipeline(
    task, parsed_tcs, cfg, project_path, project_enabled, tool_list, messages,
    all_search_results_text, round_num, model, *, internal_result_sink,
    publish_direct_gateway_siblings, sibling_turn,
) -> bool:
    tid = task_log_tag(task['id'])
    # Per-task write/result-reuse partitions and the optional read-only
    # qualification are resolved before admission, so an invalid rollback
    # selector refuses the whole round before any call can take an effect.
    _write_tools, _idempotent_tools = _task_partitions(task)
    _confirmation_tools = _task_confirmation_tools(task)
    _parallel_names = _declared_parallel_names(
        task, cfg, _write_tools, _confirmation_tools)
    # One dispatch invocation owns one settlement barrier.  In particular, a
    # nested execute_tools pipeline must not share or retain the outer call's
    # complete results through the task dict.
    _settled_results: dict[str, Any] = {}
    _pending_envelopes: dict[str, Any] = {}
    _produced_cache_entries: dict[str, Any] = {}
    task.pop('_settled_tool_results', None)  # repair pre-C234 live task state

    # Calls settle from the collector and from their own workers (approval and
    # hook refusals), so one invocation-local lock keeps settlement exactly
    # once per call and its shared carriers single-writer.
    _settle_lock = threading.RLock()

    def _settle_current(*args: Any, **kwargs: Any) -> Any:
        kwargs['internal_result_sink'] = internal_result_sink
        kwargs['context_messages'] = messages
        kwargs['unchanged_receipt_tools'] = unchanged_receipt_tools
        kwargs['settled_results'] = _settled_results
        kwargs['pending_envelopes'] = _pending_envelopes
        kwargs['produced_cache_entry'] = _produced_cache_entries.get(args[2])
        with _settle_lock:
            return _settle_tool_result(*args, **kwargs)

    def _settle_approval(*args: Any, **kwargs: Any) -> Any:
        with _settle_lock:
            return _settle_tool_result(*args, **kwargs)
    # Auto-apply default (2026-08-21 policy): writes do NOT require approval
    # unless the user explicitly switched this conversation to Manual
    # (autoApply=False then arrives via the request / conv settings). A caller
    # that omits autoApply therefore defaults to AUTO — attended or not. This
    # also closes the autonomous-dispatch deadlock: brain/queued turns ride the
    # interactive chat lane (so _attended=True) with a config that omits
    # autoApply; the old attended→Manual default made them block 120s on an
    # approval nobody was watching and then record a silent "rejected".
    # ``_attended`` stays in the gate predicate below as the headless safety:
    # an explicit Manual on an unattended task must never block either.
    _attended = bool(task.get('_attended'))
    auto_apply = cfg.get('autoApply')
    if auto_apply is None:
        auto_apply = True
    tool_results = {}  # tc_id → (tool_content, is_search)

    # Carry the read-start fence in existing future metadata, never a task
    # registry or a reference to the parent's cache for detached writers.
    # Failure VERDICTS (2026-08-06 'silent timeout' incident, conv
    #   msh9fzvo6gmuvh). A lane that failed the tool records ONLY an error
    #   string in tool_results — the tuple's second slot is is_search, NOT a
    #   success flag — so the post-phase settle shipped tool_complete with NO
    #   status, and the client promoted the round to 'done': a get_conversation
    #   that TIMED OUT rendered as a perfectly successful card, the failure
    #   visible only in the raw debug panel. Every failure lane MUST record a
    #   terminal verdict here ('error' / 'aborted'); the post-phase settle
    #   passes it as terminal_status so it is stamped on the round AND shipped
    #   on the wire, exactly like the rejected/aborted lanes ().
    tool_verdicts: dict[str, str] = {}  # tc_id → 'error' | 'aborted'
    _pipeline_timed_out = False
    unchanged_receipt_tools = compact_unchanged_tool_names()
    # ── Plan Mode read-only authority ──
    # The ban set rides the SAME per-task write partition (incl. the
    # conservative MCP classification + custom-env flags) so Plan Mode can
    # never drift from the concurrency/approval authority.
    from lib.tasks_pkg.plan_mode import plan_mode_enabled
    _plan_mode = plan_mode_enabled(cfg)
    # Native subagents use the same strict leaf-worker partition as local
    # Swarm even outside Plan Mode. ToolSpec.write_tools alone intentionally
    # excludes advisory project-brain mutations and non-mutating interaction /
    # nested-control tools, so it is not a sufficient authority.
    from lib.swarm.routing import read_only_agent_banned_names
    _multi_agent_banned = read_only_agent_banned_names(_write_tools)

    # ══════════════════════════════════════════
    #  Admission: settle what never needs a worker
    # ══════════════════════════════════════════
    # ── Per-task dedup cache for idempotent tools ──
    # Stored on the task dict so it's scoped to one task execution.
    _cache = _ensure_tool_result_cache(task)
    _call_id_receipts = _ensure_tool_call_id_receipts(task)
    _current_round_entries = tuple(
        item[5] for item in parsed_tcs if isinstance(item[5], dict))
    for round_entry in _current_round_entries:
        # Direct executor callers audit on return. Here the pipeline must
        # first resolve its deadline/cancellation verdict and canonical result.
        round_entry['_outcomeAuditOwner'] = 'pipeline'
    _historical_used_call_ids = _collect_used_tool_call_ids(
        task, messages, current_round_entries=_current_round_entries,
        exclude_trailing_assistant=True)
    # Minting mutates this working set, so every conflict in this invocation is
    # O(1) after one O(history) index build instead of re-scanning the complete
    # long-task transcript for each recycled positional id.
    _used_call_ids = set(_historical_used_call_ids)

    from lib.project_dispatch.admission import is_dispatch_task
    dispatch_admission = None
    if is_dispatch_task(task) and parsed_tcs:
        dispatch_admission = _admit_dispatch_tool_calls(task, parsed_tcs, project_path, tid)

    admitted = []
    claimed_model_call_ids: set[str] = set()
    # Each response position retains its own execution and paired result.
    # Provider flood admission occurs before parsing, never by replacing a
    # legitimate repeated action with another occurrence's result.
    for _item_idx, item in enumerate(parsed_tcs):
        original_call_id = item[2]
        item = _repair_current_tool_call_identity(
            task, messages, parsed_tcs, _item_idx, item,
            round_num=round_num, tid=tid, receipts=_call_id_receipts,
            historical_used_ids=_historical_used_call_ids,
            used_ids=_used_call_ids, claimed_ids=claimed_model_call_ids,
            settled_results=_settled_results, pending_envelopes=_pending_envelopes)
        tc, fn_name, tc_id, fn_args, rn, round_entry, _parse_err = item
        if tc_id != original_call_id:
            remap_prefetch(task, fn_name, original_call_id, tc_id, fn_args, round_entry, project_path)

        # JSON parse failure / hallucinated-tool rejection: never execute.
        if _parse_err:
            _settle_parse_rejection(
                task, item, tool_results=tool_results, settle_current=_settle_current,
                idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
                round_num=round_num,
            )
            continue

        if _authority_stops_tool_call(
            task=task, tc=tc, fn_name=fn_name, tc_id=tc_id, fn_args=fn_args,
            rn=rn, round_entry=round_entry, project_path=project_path,
            plan_mode=_plan_mode, write_tools=_write_tools,
            multi_agent_banned=_multi_agent_banned,
            tool_results=tool_results, tool_verdicts=tool_verdicts,
            settle_current=_settle_current,
            idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
            round_num=round_num,
        ):
            continue

        # Cached evidence is considered only on this occurrence's worker,
        # after its approval, Stop and pre-hook decisions.
        admitted.append(item)

    # ══════════════════════════════════════════
    #  Every admitted call starts now (owner decision 2026-10-28)
    # ══════════════════════════════════════════
    # Approval, the post-approval Stop check, human-wait argument injection and
    # pre-hooks run on each call's own worker (_admit_on_worker), so a pending
    # approval or human answer delays only that call. Only same-target file or
    # browser mutations and todo_write keep call order (_ordering).
    if publish_direct_gateway_siblings:
        _publish_admitted_gateway_siblings(task, round_num, parsed_tcs, admitted)
    batch = ToolExecutionBatch(
        task=task,
        configuration=cfg,
        project_path=project_path,
        project_enabled=project_enabled,
        tools=tool_list,
        model=model,
        round_number=round_num,
        task_label=tid,
        calls=parsed_tcs,
        write_tools=_write_tools,
        reusable_tools=_idempotent_tools,
        cache=_cache,
        results=tool_results,
        verdicts=tool_verdicts,
        produced_cache_entries=_produced_cache_entries,
        settle=_settle_current,
        admit=partial(
            _admit_on_worker, task=task, settle_current=_settle_current,
            settle_approval=_settle_approval, confirmation_tools=_confirmation_tools,
            write_tools=_write_tools, attended=_attended, auto_apply=auto_apply,
            cfg=cfg, project_path=project_path, round_num=round_num, model=model,
            idempotent_tools=_idempotent_tools, cache=_cache, tid=tid,
            internal_result_sink=internal_result_sink,
            settled_results=_settled_results, pending_envelopes=_pending_envelopes,
            tool_results=tool_results, dispatch_admission=dispatch_admission),
    )
    ports = ToolExecutionPorts(
        idle_reuse_hint=_parallel_idle_reuse_hint,
        pool_factory=InstrumentedThreadPoolExecutor,
        start_heartbeat=_start_tool_heartbeat,
        timeout_setting=_bounded_tool_env_int,
        clock=time,
        submit=_submit_tool_future,
        execute_one=(_execute_tool_one if dispatch_admission is None else
                     partial(_execute_tool_one, dispatch_admission=dispatch_admission)),
        execute_bounded=(_execute_tool_one_in_pool if dispatch_admission is None else
                         partial(_execute_tool_one_in_pool, dispatch_admission=dispatch_admission)),
        settle_content=_dispatch_settle_content,
        canonical_content=_canonical_settle_source,
        collect=_completed_tools_until_cancel,
        expire=_expire_collected_tool,
        harvest=_harvest_completed_tool_results,
        drain=_drain_cancelled_tool_workers,
        log=logger,
    )
    admitted_calls = _plan_admitted_calls(
        task, admitted, project_path, _write_tools, sibling_turn,
        parallel_names=_parallel_names)
    # A read that runs CONCURRENTLY with a sibling write may capture pre-write
    # bytes, so a round that writes never caches its write-sensitive reads.
    _pipeline_timed_out = execute_admitted_tools(
        batch, ports, admitted_calls,
        has_write=any(item[1] in _write_tools for item in admitted))

    # ══════════════════════════════════════════
    #  Post-phase: Add tool messages in original order
    # ══════════════════════════════════════════
    _round_results_for_budget: list[tuple[str, str, str]] = []  # (tc_id, content, tool_name)
    _program_messages_to_settle: list[tuple[dict, str, dict]] = []
    # Only these messages were appended THIS round; the aggregate-budget
    # apply-back below must edit them and ONLY them. Iterating the whole
    # ``messages`` list and re-binding by ``tool_call_id`` is the cache-killing
    # bug: a duplicate id in history (positional-id recycle) makes the OLD
    # already-cached tool_result get overwritten with the NEW round's content.
    _appended_tool_msgs: list[dict[str, Any]] = []
    _append_ordered_tool_replay(
        _appended_tool_msgs, _cache,
        _idempotent_tools, _program_messages_to_settle, _round_results_for_budget, _settle_current,
        messages, model, parsed_tcs, round_num, task, tid, tool_results, tool_verdicts,
    )

    _apply_round_aggregate_budget(
        task,
        parsed_tcs,
        _round_results_for_budget,
        _appended_tool_msgs,
        settled_results=_settled_results, pending_envelopes=_pending_envelopes,
    )
    _record_round_search_evidence(
        task, parsed_tcs, tool_results, tool_verdicts, all_search_results_text)

    # Measure the exact content that the next Responses request will replay.
    # Aggregate L0 compaction above can replace large results, so measuring in
    # the per-call loop would overstate bytes and report false truncations.
    if _program_messages_to_settle:
        from lib.tasks_pkg.orchestrator._programmatic import (
            settle_programmatic_call,
        )
        for _ptc, _status, _tool_message in _program_messages_to_settle:
            settle_programmatic_call(
                task, _ptc, _status, content=_tool_message.get('content'))

    _emit_post_tool_snapshot(task, messages, model, tool_list, round_num, tid)
    return _pipeline_timed_out


def _append_screenshot_message(messages, tc_id, tool_content):
    """Convert a screenshot dict into a multimodal tool message and append it."""
    messages.append(_rust_call('dispatch.build_screenshot_message', {
        'tc_id': tc_id,
        'tool_content': tool_content,
    }))

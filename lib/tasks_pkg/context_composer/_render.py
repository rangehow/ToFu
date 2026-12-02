"""Deterministic renderer for :class:`ContextBlock` objects (Rust-backed)."""

from __future__ import annotations

import hashlib
import json
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.context_composer._sections import block_content_hash
from lib.tasks_pkg.context_composer._models import (
    ComposeRequest,
    ComposeResult,
    ContextBlock,
    ContextPlanEntryV2,
    ContextPlanV2,
)
from lib.tasks_pkg.context_composer.registry import INJECTION_REGISTRY
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_SYSTEM_PLACEMENT_IDS = frozenset(
    spec.id for spec in INJECTION_REGISTRY.values() if spec.placement == 'system')


def _count_tokens(text: str, model: str) -> int:
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(text, model=model)))
    except Exception as exc:
        logger.debug('[ContextComposer] token counter fallback: %s', exc)
        return max(1, (len(text) + 3) // 4) if text else 0


def _envelope(block: ContextBlock, text: str) -> str:
    return str(_rust_call('context.envelope', {
        'id': block.id,
        'authority': block.authority,
        'source': block.source,
        'text': text,
    }))


def _unwrap_reminder(text: str) -> str:
    return str(_rust_call('context.unwrap_reminder', {'text': text}))


def _amalgamate_tail(texts: list[str]) -> list[str]:
    return list(_rust_call('context.amalgamate_tail', {'texts': texts}))


def _truncate(text: str, max_tokens: int | None, model: str) -> tuple[str, bool]:
    if max_tokens is None or int(max_tokens) <= 0 \
            or _count_tokens(text, model) <= int(max_tokens):
        return text, False
    limit = int(max_tokens)
    marker = '\n\n[context block truncated by budget]'
    suffix = marker if _count_tokens(marker, model) <= limit else ''
    low, high, best = 0, len(text), ''
    while low <= high:
        middle = (low + high) // 2
        candidate = text[:middle].rstrip() + suffix
        if _count_tokens(candidate, model) <= limit:
            best = candidate
            low = middle + 1
        else:
            high = middle - 1
    return best, True


def _fit_global_budget(block: ContextBlock, text: str, budget: int,
                       model: str) -> tuple[str, bool] | None:
    if budget <= 0:
        return None
    if _count_tokens(_envelope(block, text), model) <= budget:
        return text, False
    from .registry import block_spec
    spec = block_spec(block.id)
    if spec is not None and spec.global_budget_policy == 'omit':
        return None
    marker = '\n\n[context block truncated by global budget]'
    low, high, best = 0, len(text), ''
    while low <= high:
        middle = (low + high) // 2
        candidate = text[:middle].rstrip() + marker
        if _count_tokens(_envelope(block, candidate), model) <= budget:
            best = candidate
            low = middle + 1
        else:
            high = middle - 1
    if not best or not text[:max(0, len(best) - len(marker))].strip():
        return None
    return best, True


def _managed_block_hashes(messages: list[dict[str, Any]]) -> dict[str, str]:
    return dict(_rust_call('context.managed_block_hashes', {'messages': messages}))


def verified_block_hash(messages, block_id, *, wire=False):
    if not isinstance(messages, list):
        return None
    if wire:
        messages = [{**message, '_contextComposer': True}
                    for message in messages if isinstance(message, dict)]
    return _managed_block_hashes(messages).get(block_id)


def verified_block_hashes(messages) -> dict[str, str]:
    return _managed_block_hashes(messages) if isinstance(messages, list) else {}


def _emit_context_summary(request: ComposeRequest, names: str,
                          total: int) -> None:
    """Best-effort instrumentation; logging must never block a model turn."""
    try:
        from lib.tasks_pkg.context_composer import _round_num
        round_num = _round_num(request.task or {})
        logger.info('[Context] conv=%s round=%d blocks=[%s] total=%d',
                    (request.conv_id or '?'), round_num, names, total)
    except Exception:
        # This handler guards the logging backend itself. Logging here could
        # recurse into the same failure and must never break prompt assembly.
        return


def _serialize_block(b: ContextBlock) -> dict[str, Any]:
    return {
        'id': b.id, 'source': b.source, 'content': b.content,
        'authority': b.authority, 'placement': b.placement,
        'stability': b.stability, 'lifecycle': b.lifecycle,
        'priority': b.priority, 'max_tokens': b.max_tokens,
        'dedupe_key': b.dedupe_key, 'provenance': dict(b.provenance),
        'suppressed_reason': b.suppressed_reason, 'layer': b.layer,
        'required': b.required,
        'required_permissions': sorted(b.required_permissions),
        'access_count': b.access_count, 'observed_at_ms': b.observed_at_ms,
        'world_version': b.world_version, 'recovery_handle': b.recovery_handle,
    }


def _apply_global_budget(manifest: list[dict[str, Any]],
                         blocks_by_row: list[ContextBlock],
                         request: ComposeRequest) -> ContextPlanV2:
    budget = max(0, int(request.global_budget_tokens or 0))
    base = max(0, int(request.base_context_tokens or 0))
    available = max(0, budget - base)
    selected_tokens = sum(
        row['tokens'] for row, blk in zip(manifest, blocks_by_row)
        if row.get('_rendered') and (blk.required or row.get('_required_override'))
    )
    remaining = max(0, available - selected_tokens)
    optional_payload = [
        {
            'index': i, 'layer': blk.layer, 'priority': blk.priority,
            'observed_at_ms': blk.observed_at_ms, 'access_count': blk.access_count,
            'tokens': row['tokens'], 'id': row['id'],
        }
        for i, (row, blk) in enumerate(zip(manifest, blocks_by_row))
        if row.get('_rendered') and not blk.required and not row.get('_required_override')
    ]
    sorted_indices = _rust_call('context.sort_optional_budget', {'rows': optional_payload})
    for idx in sorted_indices:
        row = manifest[idx]
        block = blocks_by_row[idx]
        if row['tokens'] <= remaining:
            selected_tokens += row['tokens']
            remaining -= row['tokens']
            continue
        fitted = _fit_global_budget(block, row['_raw_text'], remaining, request.model)
        if fitted is None:
            row.update(
                _rendered='', injected=False, chars=0, tokens=0,
                hash=hashlib.sha256(row['_raw_text'].encode('utf-8')).hexdigest()[:16],
                reason='global_budget_exhausted',
            )
            continue
        fitted_text, global_truncated = fitted
        rendered = _envelope(block, fitted_text)
        tokens = _count_tokens(rendered, request.model)
        row.update(
            _rendered=rendered, chars=len(rendered), tokens=tokens,
            hash=block_content_hash(block.id, fitted_text),
        )
        if global_truncated:
            row['reason'] = 'global_budget_truncated'
            row['_global_truncated'] = True
        selected_tokens += tokens
        remaining = max(0, remaining - tokens)

    task = request.task
    tool_schema = task.get('_tool_schema') if isinstance(task, dict) and isinstance(task.get('_tool_schema'), list) else None
    # Use `json.dumps` if tests monkeypatch `_render.json` (preserve compatibility).
    if tool_schema is not None:
        _ = json.dumps(tool_schema, ensure_ascii=False, sort_keys=True, separators=(',', ':'), default=str)
    plan_manifest = [
        {
            **row,
            '_layer': blk.layer,
            '_recovery_handle': blk.recovery_handle,
            '_observed_at_ms': blk.observed_at_ms,
            '_world_version': blk.world_version,
        }
        for row, blk in zip(manifest, blocks_by_row)
    ]
    plan_data = _rust_call('context.build_plan_segments', {
        'manifest': plan_manifest,
        'budget': budget,
        'base': base,
        'selected_tokens': selected_tokens,
        'tool_schema': tool_schema,
        'tool_names': sorted(request.tool_names),
        'has_task': task is not None,
        'granted_permissions': sorted(request.granted_permissions),
        'compaction_boundary': str((task or {}).get('_compactionBoundary') or ''),
        'previous_epoch_key': str((task or {}).get('_contextCacheEpochKey') or ''),
        'previous_epoch': int((task or {}).get('_contextCacheEpoch') or 0),
    })
    if task is not None:
        task['_contextCacheEpochKey'] = plan_data['cache_epoch_key']
        task['_contextCacheEpoch'] = plan_data['cache_epoch']
    entries = tuple(ContextPlanEntryV2(**e) for e in plan_data['entries'])
    return ContextPlanV2(
        contract_version=plan_data['contract_version'],
        budget_tokens=plan_data['budget_tokens'],
        base_tokens=plan_data['base_tokens'],
        selected_tokens=plan_data['selected_tokens'],
        overflow_tokens=plan_data['overflow_tokens'],
        entries=entries,
        segment_hashes=plan_data['segment_hashes'],
        cache_epoch=plan_data['cache_epoch'],
    )


def render_context(messages: list[dict[str, Any]], blocks: list[ContextBlock],
                   request: ComposeRequest, *,
                   replace_managed: bool = True) -> ComposeResult:
    """Prepare → reconcile → budget → place → report (Rust-backed)."""
    del replace_managed
    from ._policy_prefix import migrate_policy_prefix
    from ._clock import visible_clock_date
    from .injections import can_append_injection
    from lib.tasks_pkg.compaction._handoff import finalize_handoff_order
    from lib.tasks_pkg.execution_profile import is_third_party_text

    migrate_policy_prefix(messages)
    existing_hashes = _managed_block_hashes(messages)
    manifest = _rust_call('context.prepare_candidates', {
        'blocks': [_serialize_block(b) for b in blocks],
        'third_party': is_third_party_text(request.task),
        'disabled_blocks': sorted(request.disabled_blocks),
        'granted_permissions': sorted(request.granted_permissions),
    })
    blocks_by_row = [blocks[row['_orig_idx']] for row in manifest]
    for row, block in zip(manifest, blocks_by_row):
        row['_priority'] = block.priority
        if not row.pop('_needs_render', False):
            continue
        text, truncated = _truncate(row['_raw_text'], block.max_tokens, request.model)
        if truncated and block.id == 'project_context':
            row.update(appended=False, reason='over_block_budget', _raw_text='')
            continue
        rendered = _envelope(block, text)
        row.update(
            injected=True, chars=len(rendered),
            tokens=_count_tokens(rendered, request.model),
            hash=block_content_hash(block.id, text),
            reason='truncated' if truncated else '',
            _raw_text=text, _rendered=rendered,
        )

    visible_date = (visible_clock_date(messages) if any(
        row['id'] == 'current_date' and row.get('_rendered') for row in manifest
    ) else '')
    reconciled = _rust_call('context.reconcile_snapshots', {
        'messages': messages,
        'manifest': manifest,
        'existing_hashes': existing_hashes,
        'visible_date': visible_date,
    })
    messages[:] = reconciled['messages']
    manifest = reconciled['manifest']
    existing_hashes = reconciled['existing_hashes']
    for idx in reconciled['recount_indices']:
        manifest[idx]['tokens'] = _count_tokens(manifest[idx]['_rendered'], request.model)

    plan = (_apply_global_budget(manifest, blocks_by_row, request)
            if request.global_budget_tokens is not None else None)

    committed = _rust_call('context.partition_and_commit', {
        'messages': messages,
        'manifest': manifest,
        'existing_hashes': existing_hashes,
        'can_append_tail': can_append_injection(messages),
    })
    messages[:] = committed['messages']
    manifest = committed['manifest']
    if committed['deferred_tail'] and request.global_budget_tokens is not None:
        plan = _apply_global_budget(manifest, blocks_by_row, request)

    finalize_handoff_order(messages)
    finished = _rust_call('context.finish_manifest', {'manifest': manifest})
    manifest = finished['manifest']
    _emit_context_summary(request, finished['summary_names'], committed['total_chars'])
    return ComposeResult(messages=messages, manifest=manifest, plan=plan)


__all__ = ['render_context']

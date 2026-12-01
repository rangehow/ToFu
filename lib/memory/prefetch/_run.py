"""High-confidence local memory prefetch (Rust-backed confidence & identifier gates)."""

from __future__ import annotations

import time

from lib.log import audit_log, get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.prefetch._config import (
    PREFETCH_BM25_TOP_N, PREFETCH_ENABLED, PREFETCH_MAX_BYTES, PREFETCH_MAX_INJECTED,
)
from lib.memory.prefetch._listing import list_prefetch_corpus
from lib.memory.prefetch._query import (
    _extract_current_user_request, _last_authored_provenance_blanked,
)
from lib.memory.prefetch._shortlist import _bm25_top_n
from lib.observability import measure_task_startup

logger = get_logger(__name__)


def _meta_payload(memory: dict) -> dict:
    return {k: memory[k] for k in ('name', 'description', 'trigger', 'tags') if k in memory}


def _metadata(memory: dict) -> str:
    return _rb.call('prefetch', {'action': 'metadata_text', 'memory': _meta_payload(memory)})


def _fits_role(memory: dict, held_tools: frozenset[str] | None) -> bool:
    """Whether the request can act on a lesson about tools (role fit)."""
    if held_tools is None:
        return True
    from lib.tools.registry._spec import tool_declared_by_registry
    identifiers = _rb.call('prefetch', {'action': 'tool_identifiers', 'memory': _meta_payload(memory)})
    named = {name for name in identifiers if tool_declared_by_registry(name)}
    return not named or bool(named & held_tools)


def _todo_identifiers(task: dict | None) -> list[str]:
    todos = (task or {}).get('_todos') or []
    if not todos:
        return []
    return _rb.call('prefetch', {'action': 'todo_identifiers', 'todos': list(todos)})


def _confidence(query: str, memory: dict) -> tuple[bool, str, int]:
    keep, reason, overlap = _rb.call('prefetch', {
        'action': 'confidence', 'query': query, 'memory': _meta_payload(memory),
    })
    return bool(keep), str(reason), int(overlap)


def run_memory_prefetch(messages: list, project_path: str | None,
                        task: dict | None = None, emit_event=None,
                        active_tools: list[str] | None = None,
                        extra_paths: list[str] | None = None,
                        usage_sink=None) -> list[dict]:
    """Select at most two local memories and stash them for the Composer."""
    del usage_sink
    held_tools = None if active_tools is None else frozenset(active_tools)
    if task is not None:
        task['_prefetchedMemories'] = []

    def emit(phase: str, **payload):
        data = {'phase': phase, **payload}
        if task is not None:
            task['_memoryPrefetch'] = dict(data)
        if emit_event:
            from lib.agent_core.events import EventContractError, EventType, build_event
            try:
                emit_event(build_event(EventType.MEMORY_PREFETCH, **data))
            except EventContractError:
                raise
            except Exception as exc:
                logger.debug('[MemPrefetch] event emit failed: %s', exc)

    if not PREFETCH_ENABLED:
        emit('skipped', reason='disabled')
        return []

    started = time.monotonic()
    query = _extract_current_user_request(messages)
    identifiers = _todo_identifiers(task)
    if identifiers:
        query += '\n' + ' '.join(identifiers)
    if not query.strip():
        emit('failed' if _last_authored_provenance_blanked(messages) else 'skipped',
             reason='query_unavailable' if _last_authored_provenance_blanked(messages) else 'empty_query')
        return []

    try:
        listing_details: dict = {}
        with measure_task_startup('memory_list', details=listing_details):
            memories = list_prefetch_corpus(project_path, extra_paths, listing_details)
    except Exception as exc:
        emit('failed', reason=f'load_error:{exc}')
        return []
    if not memories:
        emit('skipped', reason='no_memories')
        return []

    emit('started', total_memories=len(memories),
         candidate_target=PREFETCH_BM25_TOP_N, strategy='local_high_confidence')
    with measure_task_startup('memory_rank'):
        scored = _bm25_top_n(memories, query, top_n=PREFETCH_BM25_TOP_N, include_body=False)
        selected: list[dict] = []
        rejected = 0
        rejected_role_fit = 0
        for idx, score in scored:
            keep, reason, overlap = _confidence(query, memories[idx])
            if not keep:
                rejected += 1
                continue
            if not _fits_role(memories[idx], held_tools):
                rejected_role_fit += 1
                continue
            row = dict(memories[idx])
            row['_prefetch_score'] = round(float(score), 4)
            row['_prefetch_reason'] = reason
            row['_prefetch_overlap'] = overlap
            selected.append(row)
            if len(selected) >= PREFETCH_MAX_INJECTED:
                break

    if selected:
        try:
            from lib.memory.storage import load_eligible_memories
            with measure_task_startup('memory_hydrate'):
                hydrated = load_eligible_memories(
                    [row.get('id', '') for row in selected if row.get('id')],
                    project_path, extra_paths=extra_paths, body_char_limit=PREFETCH_MAX_BYTES,
                )
            hydrated_by_id = {memory['id']: memory for memory in hydrated}
            refreshed = []
            for row in selected:
                memory_id = row.get('id')
                if not memory_id:
                    refreshed.append(row)
                    continue
                loaded = hydrated_by_id.get(memory_id)
                if loaded is None:
                    continue
                keep, reason, overlap = _confidence(query, loaded)
                if not keep:
                    continue
                loaded = dict(loaded)
                loaded['_prefetch_score'] = row['_prefetch_score']
                loaded['_prefetch_reason'] = reason
                loaded['_prefetch_overlap'] = overlap
                refreshed.append(loaded)
            selected = refreshed
        except Exception as exc:
            logger.debug('[MemPrefetch] selected body hydration failed: %s', exc)

    elapsed_ms = int((time.monotonic() - started) * 1000)
    if task is not None:
        task['_prefetchedMemories'] = selected
    emit('done', selected=len(selected), candidates=len(scored),
         rejectedLowConfidence=rejected, rejectedRoleFit=rejected_role_fit, total_ms=elapsed_ms,
         strategy='local_high_confidence', auxiliaryLlmCalls=0,
         memories=[{'id': r.get('id', ''), 'name': r.get('name', ''), 'scope': r.get('scope', ''),
                    'description': r.get('description', ''), 'reason': r.get('_prefetch_reason', '')}
                   for r in selected])
    audit_log('memory_prefetch', task_id=(task or {}).get('id', ''), conv_id=(task or {}).get('convId', ''),
              injected=len(selected), candidates=len(scored), rejected_low_confidence=rejected,
              total_ms=elapsed_ms, strategy='local_high_confidence', auxiliary_llm_calls=0)
    return selected


__all__ = ['run_memory_prefetch']

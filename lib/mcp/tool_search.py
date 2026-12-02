"""Pre-request MCP catalog search with conversation-sticky native schemas.

Canonical schema hashing, term tokenization, query profiling, catalog
fingerprinting, inverted postings index building, phrase-boost scoring, and
bundle/dependency expansion delegate single-path to the pure-Rust
``tofu-mcp-and-tooling-cli`` engine via ``lib.tool_results._rust_bridge``.
Bounded process state (``_INDEX_CACHE``, ``_SELECTION_STATE``) and durable
conversation wire storage remain in Python.
"""

from __future__ import annotations

import copy
import hashlib
import re
import threading
import time
from collections import Counter, OrderedDict, defaultdict
from dataclasses import dataclass
from typing import Any

from lib.mcp.types import parse_namespaced_name
from lib.tool_results._rust_bridge import call as _rust_call


DEFAULT_ACTIVE_LIMIT = 8
MAX_DEPENDENCY_DEPTH = 8
_STATE_TTL_SECONDS = 24 * 60 * 60
_MAX_INLINE_STATE_KEY_CHARS = 256

_LOCK = threading.RLock()
_INDEX_CACHE: OrderedDict[str, 'CatalogIndex'] = OrderedDict()
_SELECTION_STATE: OrderedDict[str, dict[str, Any]] = OrderedDict()
_CACHE_METRICS = {
    'indexEvictions': 0,
    'stateExpirations': 0,
}


def _catalog_index_capacity() -> int:
    from lib.tools.resource_policy import tool_search_catalog_index_capacity
    return tool_search_catalog_index_capacity()


def canonical_schema_hash(schema: Any) -> str:
    return str(_rust_call('mcp_canonical_schema_hash', {'schema': schema}))


def _iter_terms(value: Any):
    yield from _rust_call('mcp_iter_terms', {'value': value})


def _query_profile(value: Any) -> tuple[Counter[str], bytes]:
    """Return exact term multiplicities plus a content-free sequence digest."""
    res = _rust_call('mcp_query_profile', {'value': value})
    return Counter(res['counts']), bytes.fromhex(res['digest_hex'])


def mcp_selection_scope_id(
    *, task_id: str, conv_id: str = '', owner_user_id: int = 0, storage_free: bool = False,
) -> str:
    """Return the bounded-state key for one owner's conversation or task."""
    if type(storage_free) is not bool:
        raise ValueError('MCP selector lifetime must be explicit')
    return str(_rust_call('mcp_selection_scope_id', {
        'task_id': task_id,
        'conv_id': conv_id,
        'owner_user_id': int(owner_user_id or 0),
        'storage_free': storage_free,
    }))


def release_transient_task_selection(task: dict) -> bool:
    """Retire reconstructible task wire only after its physical execution joins."""
    if (task.get('_transientRuntime') is not True or type(task.get('_userId')) is not int
            or task['_userId'] <= 0 or not isinstance(task.get('id'), str) or not task['id']):
        raise ValueError('MCP task selector disposal requires owned transient identity')
    scope = mcp_selection_scope_id(
        task_id=task['id'], owner_user_id=task['_userId'], storage_free=True)
    key = _bounded_state_key(scope)
    with _LOCK:
        return _SELECTION_STATE.pop(key, None) is not None


def recent_conversation_mcp_tool_names(
    messages: list[dict[str, Any]] | None,
    *, limit: int = DEFAULT_ACTIVE_LIMIT,
) -> list[str]:
    """Read MCP calls from the completed interaction before the latest user."""
    return list(_rust_call('mcp_recent_conversation_tool_names', {
        'messages': messages if isinstance(messages, list) else [],
        'limit': int(limit or DEFAULT_ACTIVE_LIMIT),
    }))


@dataclass(frozen=True, slots=True)
class CatalogTool:
    name: str
    server_id: str
    short_name: str
    definition: dict[str, Any]
    description: str
    schema_hash: str
    catalog_version: str
    bundle: str
    requires: tuple[str, ...]
    profiles: tuple[str, ...]
    intents: tuple[str, ...]
    aliases: tuple[str, ...]
    risk: str


@dataclass(frozen=True, slots=True)
class CatalogIndex:
    fingerprint: str
    tools: tuple[CatalogTool, ...]
    by_name: dict[str, CatalogTool]
    by_server_short: dict[tuple[str, str], str]
    term_postings: dict[str, tuple[tuple[str, int], ...]]
    fallback_names: tuple[str, ...]
    max_query_boost_chars: int
    built_at: float


def catalog_snapshot_fingerprint(
    snapshot: list[dict[str, Any]] | tuple[dict[str, Any], ...],
) -> str:
    """Return the content identity of an allowed MCP catalog snapshot."""
    return str(_rust_call('mcp_catalog_snapshot_fingerprint', {
        'snapshot': list(snapshot),
    }))


def catalog_search_text_by_name(
    snapshot: list[dict[str, Any]] | tuple[dict[str, Any], ...],
) -> dict[str, str]:
    """Project private MCP retrieval metadata into deterministic plain text."""
    return dict(_rust_call('mcp_catalog_search_text_by_name', {
        'snapshot': list(snapshot),
    }))


def _risk_fallback_priority(risk: str) -> int:
    normalized = str(risk or '').strip().casefold()
    if normalized in ('none', 'read', 'read-only', 'readonly'):
        return 0
    return 1 if not normalized else 2


def build_catalog_index(
    snapshot: list[dict[str, Any]] | tuple[dict[str, Any], ...],
    *,
    fingerprint_hint: str = '',
) -> CatalogIndex:
    """Return a content-addressed index; unchanged catalogs reuse the object."""
    hinted = str(fingerprint_hint or '').strip().lower()
    fingerprint = (
        hinted
        if re.fullmatch(r'[0-9a-f]{64}', hinted)
        else catalog_snapshot_fingerprint(snapshot)
    )
    with _LOCK:
        cached = _INDEX_CACHE.get(fingerprint)
        if cached is not None:
            _INDEX_CACHE.move_to_end(fingerprint)
            return cached

    data = _rust_call('mcp_build_catalog_index_data', {'snapshot': list(snapshot)})
    tools = tuple(
        CatalogTool(
            name=row['name'],
            server_id=row['server_id'],
            short_name=row['short_name'],
            definition=row['definition'],
            description=row['description'],
            schema_hash=row['schema_hash'],
            catalog_version=row['catalog_version'],
            bundle=row['bundle'],
            requires=tuple(row['requires']),
            profiles=tuple(row['profiles']),
            intents=tuple(row['intents']),
            aliases=tuple(row['aliases']),
            risk=row['risk'],
        )
        for row in data['tools']
    )
    by_name = {tool.name: tool for tool in tools}
    index = CatalogIndex(
        fingerprint=fingerprint,
        tools=tools,
        by_name=by_name,
        by_server_short={(srv, short): name for srv, short, name in data['by_server_short']},
        term_postings={
            term: tuple((n, int(f)) for n, f in rows)
            for term, rows in data['term_postings'].items()
        },
        fallback_names=tuple(by_name[n].name for n in data['fallback_names']),
        max_query_boost_chars=int(data['max_query_boost_chars']),
        built_at=time.time(),
    )
    with _LOCK:
        cached = _INDEX_CACHE.get(fingerprint)
        if cached is not None:
            _INDEX_CACHE.move_to_end(fingerprint)
            return cached
        _INDEX_CACHE[fingerprint] = index
        capacity = max(1, int(_catalog_index_capacity()))
        while len(_INDEX_CACHE) > capacity:
            _INDEX_CACHE.popitem(last=False)
            _CACHE_METRICS['indexEvictions'] += 1
    return index


def invalidate_server_catalog(server_id: str) -> None:
    """Invalidate indexes containing *server_id* after list_changed."""
    wanted = str(server_id or '')
    with _LOCK:
        doomed = [key for key, index in _INDEX_CACHE.items()
                  if any(tool.server_id == wanted for tool in index.tools)]
        for key in doomed:
            _INDEX_CACHE.pop(key, None)


def _prune_states(now: float) -> None:
    while _SELECTION_STATE:
        oldest_state = next(iter(_SELECTION_STATE.values()))
        if now - float(oldest_state.get('touched') or 0) <= _STATE_TTL_SECONDS:
            break
        _SELECTION_STATE.popitem(last=False)
        _CACHE_METRICS['stateExpirations'] += 1


def _bounded_state_key(value: Any) -> str:
    state_key = str(value or '')
    if len(state_key) <= _MAX_INLINE_STATE_KEY_CHARS:
        return state_key
    digest = hashlib.sha256(state_key.encode('utf-8')).hexdigest()
    return f'sha256:{digest}'


def _state_for_update_locked(state_key: str, *, now: float) -> dict[str, Any]:
    _prune_states(now)
    state = _SELECTION_STATE.pop(state_key, None)
    if state is None:
        state = {'used': [], 'touched': now}
    state['touched'] = now
    _SELECTION_STATE[state_key] = state
    return state


def _record_used_name(state: dict[str, Any], value: str) -> None:
    seen = state.get('used_set')
    if seen is None:
        seen = set(state['used'])
        state['used_set'] = seen
    if value not in seen:
        seen.add(value)
        state['used'].append(value)


def record_mcp_tool_used(
    task_id: str,
    namespaced_name: str,
    *,
    selection_scope_id: str = '',
) -> None:
    state_key = _bounded_state_key(selection_scope_id or task_id or '')
    namespaced_name = str(namespaced_name or '')
    if not state_key or parse_namespaced_name(namespaced_name) is None:
        return
    now = time.monotonic()
    with _LOCK:
        state = _state_for_update_locked(state_key, now=now)
        _record_used_name(state, namespaced_name)


def _serialize_tools_for_expand(index: CatalogIndex) -> list[dict[str, Any]]:
    return [
        {
            'name': t.name,
            'server_id': t.server_id,
            'short_name': t.short_name,
            'bundle': t.bundle,
            'requires': list(t.requires),
        }
        for t in index.tools
    ]


def _expand_dependencies(index: CatalogIndex, names: list[str]) -> list[str]:
    return list(_rust_call('mcp_expand_bundles_and_deps', {
        'tools': _serialize_tools_for_expand(index),
        'names': names,
        'expand_bundles': False,
        'expand_deps': True,
    }))


def _expand_bundles(index: CatalogIndex, names: list[str], limit: int) -> list[str]:
    return list(_rust_call('mcp_expand_bundles_and_deps', {
        'tools': _serialize_tools_for_expand(index),
        'names': names,
        'bundle_limit': int(limit),
        'expand_bundles': True,
        'expand_deps': False,
    }))


def _apply_query_phrase_boosts(
    index: CatalogIndex,
    score_by_name: dict[str, float],
    qtext: str,
    *,
    query_has_terms: bool,
) -> None:
    use_sparse_candidates = (
        query_has_terms
        and len(score_by_name) * 8 < len(index.tools) * 7
    )
    candidate_tools = (
        (index.by_name[name] for name in score_by_name)
        if use_sparse_candidates else iter(index.tools)
    )
    payload_tools = [
        {
            'name': str(tool.name),
            'short_name': str(tool.short_name),
            'aliases': [str(a) for a in tool.aliases],
            'intents': [str(i) for i in tool.intents],
        }
        for tool in candidate_tools
    ]
    updated = _rust_call('mcp_apply_query_phrase_boosts', {
        'tools': payload_tools,
        'score_by_name': dict(score_by_name),
        'qtext': qtext,
        'query_has_terms': False,
    })
    score_by_name.clear()
    score_by_name.update({k: float(v) for k, v in updated.items()})


def _conversation_identity(selection_scope_id: str) -> dict | None:
    if not selection_scope_id.startswith('conversation:'):
        return None
    from lib.agent_core.tool_errors import MCPDeclarationError
    try:
        _, owner, conversation = selection_scope_id.split(':', 2)
        return {'user_id': int(owner), 'conversation_id': conversation}
    except ValueError as exc:
        raise MCPDeclarationError('Malformed MCP conversation scope') from exc


def _freeze_and_return(state_key: str, *, now: float,
                       definitions: list[dict[str, Any]]
                       ) -> list[dict[str, Any]]:
    with _LOCK:
        state = _state_for_update_locked(state_key, now=now)
        frozen = state.get('wire')
        if frozen is None:
            frozen = copy.deepcopy(definitions)
            state['wire'] = frozen
    return copy.deepcopy(frozen)


def freeze_wire_definitions(
    selection_scope_id: str,
    definitions: list[dict[str, Any]],
    *, _now: float | None = None,
) -> list[dict[str, Any]]:
    """Idempotently freeze *definitions* as the scope's wire; return the wire."""
    identity = _conversation_identity(selection_scope_id)
    if identity is not None:
        from lib.storage.mcp_declarations import MCPDeclarationStore
        return MCPDeclarationStore().freeze(definitions, **identity)
    from lib.mcp.declarations import validate_definitions
    definitions = validate_definitions(definitions)
    state_key = _bounded_state_key(selection_scope_id)
    if not state_key:
        return definitions
    return _freeze_and_return(
        state_key, now=time.monotonic() if _now is None else _now,
        definitions=definitions)


def frozen_wire_tool_names(
    selection_scope_id: str,
) -> tuple[tuple[str, ...], bool]:
    """Return ``(names, True)`` for a frozen scope, ``((), False)`` otherwise."""
    wire = frozen_wire_definitions(selection_scope_id)
    if wire is None:
        return (), False
    names = tuple(
        str((tool.get('function') or {}).get('name') or '') for tool in wire)
    return tuple(name for name in names if name), True


def frozen_wire_definitions(selection_scope_id: str) -> list[dict] | None:
    """Read the durable conversation wire (including []); never an execution grant."""
    identity = _conversation_identity(selection_scope_id)
    if identity is not None:
        from lib.storage.mcp_declarations import MCPDeclarationStore
        return MCPDeclarationStore().get(**identity)
    state_key = _bounded_state_key(selection_scope_id)
    if not state_key:
        return None
    with _LOCK:
        wire = (_SELECTION_STATE.get(state_key) or {}).get('wire')
        return copy.deepcopy(wire) if isinstance(wire, list) else None


def select_active_mcp_tools(
    snapshot: list[dict[str, Any]] | tuple[dict[str, Any], ...],
    *,
    task_id: str,
    query: str,
    used_names: list[str] | None = None,
    limit: int = DEFAULT_ACTIVE_LIMIT,
    selection_scope_id: str = '',
    catalog_fingerprint: str = '',
) -> list[dict[str, Any]]:
    """Select stable native schemas, then expand same-server dependencies."""
    scope = selection_scope_id or task_id
    frozen = frozen_wire_definitions(scope)
    if frozen is not None:
        return frozen
    index = build_catalog_index(snapshot, fingerprint_hint=catalog_fingerprint)
    now = time.monotonic()
    state_key = _bounded_state_key(
        selection_scope_id or task_id or index.fingerprint)
    with _LOCK:
        state = _state_for_update_locked(state_key, now=now)
        for name in used_names or ():
            if name in index.by_name:
                _record_used_name(state, name)
        retained_used = [name for name in state.get('used', [])
                         if name in index.by_name]
    if len(index.tools) <= max(1, int(limit or DEFAULT_ACTIVE_LIMIT)):
        return freeze_wire_definitions(
            scope or state_key, [tool.definition for tool in index.tools], _now=now)
    wanted = max(1, min(int(limit or DEFAULT_ACTIVE_LIMIT), 8))

    query_term_counts, _query_digest = _query_profile(query)

    score_by_name: dict[str, float] = defaultdict(float)
    for term, query_frequency in query_term_counts.items():
        postings = index.term_postings.get(term)
        if not postings:
            continue
        weight = 1.0 + len(index.tools) / len(postings)
        for name, tool_frequency in postings:
            score_by_name[name] += query_frequency * tool_frequency * weight

    qtext = str(query or '').casefold().strip()
    if qtext and len(qtext) <= index.max_query_boost_chars:
        _apply_query_phrase_boosts(
            index, score_by_name, qtext,
            query_has_terms=bool(query_term_counts),
        )
    ranked = sorted(
        (-score, name) for name, score in score_by_name.items()
        if score > 0
    )

    selected = list(dict.fromkeys(retained_used))
    for _negative, name in ranked:
        if name not in selected:
            selected.append(name)
        if len(selected) >= wanted:
            break
    if not selected:
        selected = list(index.fallback_names[:min(4, wanted)])
    cap = max(wanted, len(retained_used))
    selected = selected[:cap]
    selected = list(_rust_call('mcp_expand_bundles_and_deps', {
        'tools': _serialize_tools_for_expand(index),
        'names': selected,
        'bundle_limit': int(cap),
        'expand_bundles': True,
        'expand_deps': True,
    }))

    definitions = [index.by_name[name].definition for name in selected]
    return freeze_wire_definitions(scope or state_key, definitions, _now=now)


def catalog_cache_stats() -> dict[str, int]:
    with _LOCK:
        return {
            'indexes': len(_INDEX_CACHE),
            'indexCapacity': max(1, int(_catalog_index_capacity())),
            'tasks': len(_SELECTION_STATE),
            **_CACHE_METRICS,
        }


def reclaim_tool_search_indexes() -> int:
    """Reclaim reconstructible catalog indexes without altering task state."""
    with _LOCK:
        dropped = len(_INDEX_CACHE)
        _INDEX_CACHE.clear()
        return dropped


def clear_tool_search_caches() -> int:
    """Explicit lifecycle/test reset of indexes and task state; never pressure relief."""
    with _LOCK:
        dropped = len(_INDEX_CACHE) + len(_SELECTION_STATE)
        _INDEX_CACHE.clear()
        _SELECTION_STATE.clear()
        return dropped


__all__ = [
    'build_catalog_index', 'canonical_schema_hash', 'catalog_cache_stats',
    'catalog_search_text_by_name', 'catalog_snapshot_fingerprint',
    'clear_tool_search_caches', 'freeze_wire_definitions',
    'frozen_wire_tool_names', 'frozen_wire_definitions', 'invalidate_server_catalog',
    'mcp_selection_scope_id',
    'recent_conversation_mcp_tool_names', 'record_mcp_tool_used',
    'reclaim_tool_search_indexes',
    'select_active_mcp_tools',
]

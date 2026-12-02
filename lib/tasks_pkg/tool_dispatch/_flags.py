# HOT_PATH
"""Tool partitions + result reuse and provider-response call identity (Rust-backed)."""

from __future__ import annotations

import json
import threading
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.token_counter import count_text
from lib.tools.resource_policy import (
    TOOL_RESULT_CACHE_HARD_CAPACITY,
    tool_result_cache_capacity,
)
logger = get_logger(__name__)


_TOOL_RESULT_CACHE_MIN_CAPACITY = 16
_UNCONDITIONAL_CACHE_STORE = object()


def _tool_receipt_lock(task):
    """Task-local publication lock; never held across tool execution or I/O."""
    lock = task.get('_toolResultReceiptLock')
    if lock is None:
        lock = task.setdefault('_toolResultReceiptLock', threading.RLock())
    return lock


def _json_safe_args(fn_args: Any) -> dict[str, Any]:
    if not isinstance(fn_args, dict):
        return {}
    try:
        json.dumps(fn_args, ensure_ascii=False, allow_nan=False)
        return fn_args
    except (TypeError, ValueError):
        return json.loads(json.dumps(fn_args, ensure_ascii=False, default=str))


def _call_id_signature(fn_name: str, fn_args: Any) -> str:
    """Stable name+argument identity; never trusts display metadata."""
    return str(_rust_call('dispatch.call_id_signature', {
        'fn_name': str(fn_name or ''),
        'fn_args': _json_safe_args(fn_args),
    }))


def _execute_gateway_delegation_scope(
    task: dict[str, Any], round_num: int,
) -> str:
    """Identity of one provider response for direct↔gateway delegation."""
    attempt_id = str(
        task.get('_attemptId') or task.get('attemptId') or task.get('id') or '')
    world_version = str(
        task.get('_worldVersion') or task.get('worldVersion') or '')
    return f'{attempt_id}\0{round_num}\0{world_version}'


def _publish_execute_gateway_direct_siblings(
    task: dict[str, Any],
    round_num: int,
    direct_calls: list[tuple[str, str, dict[str, Any]]],
) -> None:
    """Publish the runnable direct-call multiset for one provider response."""
    task['_execute_gateway_direct_siblings'] = _rust_call(
        'dispatch.build_gateway_direct_siblings', {
            'scope': _execute_gateway_delegation_scope(task, round_num),
            'direct_calls': [
                [str(name or ''), str(call_id or ''), _json_safe_args(arguments)]
                for name, call_id, arguments in direct_calls
            ],
        })


def _safe_count_tokens(text: str, model: str = '') -> int:
    """Count tokens for a tool result, swallowing backend failures."""
    if not text:
        return 0
    try:
        return count_text(text, model=model)
    except Exception as e:
        logger.debug('[ToolDispatch] count_text failed: %s', e)
        return 0


_CACHEABLE_TOOLS_BASE = frozenset({
    'web_search', 'fetch_url',
    'read_files', 'list_dir', 'search_files', 'grep_search', 'find_files',
})

ORDERED_STATE_TOOLS = frozenset({'todo_write', 'integration_checkpoint', 'integration_submit'})

SEARCH_EVIDENCE_TOOLS = frozenset({'web_search', 'fetch_url', 'browser_read_page'})


def _resolve_tool_result_cache_capacity(
    environment: dict[str, str] | None = None,
) -> int:
    """Resolve the per-task receipt count from the shared resource policy."""
    try:
        return tool_result_cache_capacity(environment)
    except Exception as exc:
        logger.warning(
            '[DedupCache] capacity resolution failed; using %d: %s',
            _TOOL_RESULT_CACHE_MIN_CAPACITY, exc)
        return _TOOL_RESULT_CACHE_MIN_CAPACITY


def _record_tool_result_cache_evictions(
    task: dict[str, Any], evicted: int, capacity: int,
) -> None:
    if evicted <= 0:
        return
    try:
        previous = max(0, int(task.get('_tool_result_cache_evictions') or 0))
    except (TypeError, ValueError, OverflowError):
        previous = 0
    total = min(1_000_000_000, previous + evicted)
    task['_tool_result_cache_evictions'] = total
    if total == 1 or total & (total - 1) == 0:
        logger.info(
            '[DedupCache] task=%s evicted=%d total_evictions=%d capacity=%d',
            str(task.get('id') or '') or '?', evicted, total, capacity)


def _trim_tool_result_cache(
    task: dict[str, Any], cache: dict, capacity: int,
) -> int:
    evicted = 0
    while len(cache) > capacity:
        oldest_key = next(iter(cache))
        cache.pop(oldest_key, None)
        evicted += 1
    _record_tool_result_cache_evictions(task, evicted, capacity)
    return evicted


def _ensure_tool_result_cache(task: dict[str, Any]) -> dict:
    """Return the task cache, repairing legacy shape and enforcing its cap."""
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        if not isinstance(cache, dict):
            if cache is not None:
                logger.warning(
                    '[DedupCache] task=%s replaced invalid cache type=%s',
                    str(task.get('id') or '') or '?',
                    type(cache).__name__)
            cache = {}
            task['_tool_result_cache'] = cache

        capacity = task.get('_tool_result_cache_capacity')
        try:
            capacity = int(capacity)
        except (TypeError, ValueError, OverflowError):
            capacity = 0
        if not (_TOOL_RESULT_CACHE_MIN_CAPACITY
                <= capacity <= TOOL_RESULT_CACHE_HARD_CAPACITY):
            capacity = _resolve_tool_result_cache_capacity()
            task['_tool_result_cache_capacity'] = capacity
        _trim_tool_result_cache(task, cache, capacity)
        from lib.write_freshness import project_read_cache_generation
        for key, entry in list(cache.items()):
            if (key.split('::', 1)[0] in _PROJECT_CACHEABLE_TOOLS
                    and isinstance(entry, (tuple, list))
                    and not isinstance(entry, _ToolResultCacheReceipt)):
                cache[key] = _ToolResultCacheReceipt(
                    entry, project_read_cache_generation())
        return cache


class _ToolResultCacheReceipt(tuple):
    """Generation metadata without changing legacy tuple slots/projections."""

    def __new__(cls, entry, generation):
        receipt = super().__new__(cls, entry)
        receipt.generation = generation
        return receipt


def _project_cache_entry_is_current(tool_name: str, entry: Any) -> bool:
    if tool_name not in _PROJECT_CACHEABLE_TOOLS:
        return True
    from lib.write_freshness import project_read_cache_generation
    return (getattr(entry, 'generation', None)
            is project_read_cache_generation())


def _store_tool_result_cache_entry(
    task: dict[str, Any], cache_key: str, cache_entry: Any,
    *, generation: object | None = None, expected_entry: Any = _UNCONDITIONAL_CACHE_STORE,
) -> dict:
    """Insert a bounded receipt; production reads supply their START fence."""
    with _tool_receipt_lock(task):
        cache = _ensure_tool_result_cache(task)
        if expected_entry is not _UNCONDITIONAL_CACHE_STORE and cache.get(cache_key) is not expected_entry:
            return cache
        tool_name = cache_key.split('::', 1)[0]
        if tool_name in _PROJECT_CACHEABLE_TOOLS:
            from lib.write_freshness import project_read_cache_generation
            if generation is None:
                generation = getattr(cache_entry, 'generation', None)
            if generation is None:
                generation = project_read_cache_generation()
            cache_entry = _ToolResultCacheReceipt(cache_entry, generation)
            if not _project_cache_entry_is_current(tool_name, cache_entry):
                return cache
        if cache_key in cache:
            cache.pop(cache_key, None)
        cache[cache_key] = cache_entry
        capacity = int(task['_tool_result_cache_capacity'])
        _trim_tool_result_cache(task, cache, capacity)
        return cache


def _discard_tool_result_cache_entry(task, key, expected):
    """Discard only the stale receipt observed before a concurrent publish."""
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        if isinstance(cache, dict) and cache.get(key) is expected:
            cache.pop(key, None)


def _record_tool_call_id_receipt_evictions(
    task: dict[str, Any], evicted: int, capacity: int,
) -> None:
    if evicted <= 0:
        return
    try:
        previous = max(
            0, int(task.get('_tool_call_id_receipt_evictions') or 0))
    except (TypeError, ValueError, OverflowError):
        previous = 0
    total = min(1_000_000_000, previous + evicted)
    task['_tool_call_id_receipt_evictions'] = total
    if total == 1 or total & (total - 1) == 0:
        logger.info(
            '[CallIdReceipts] task=%s evicted=%d total_evictions=%d '
            'capacity=%d',
            str(task.get('id') or '') or '?', evicted, total, capacity)


def _ensure_tool_call_id_receipts(task: dict[str, Any]) -> dict[str, dict]:
    """Return a bounded, content-free completed-call identity ledger."""
    with _tool_receipt_lock(task):
        receipts = task.get('_tool_call_id_receipts')
        if not isinstance(receipts, dict):
            if receipts is not None:
                logger.warning(
                    '[CallIdReceipts] task=%s replaced invalid ledger type=%s',
                    str(task.get('id') or '') or '?',
                    type(receipts).__name__)
            receipts = {}
            task['_tool_call_id_receipts'] = receipts
        _ensure_tool_result_cache(task)
        capacity = int(task['_tool_result_cache_capacity'])
        sanitized = {
            str(k): (
                {'signature': str(v.get('signature') or ''),
                 'name': str(v.get('name') or ''),
                 'status': str(v.get('status') or 'done')}
                if isinstance(v, dict) else None
            )
            for k, v in receipts.items()
        }
        res = _rust_call('dispatch.normalize_call_id_receipts', {
            'receipts': sanitized,
            'capacity': capacity,
        })
        receipts.clear()
        receipts.update(res['receipts'])
        _record_tool_call_id_receipt_evictions(task, int(res['evicted']), capacity)
        return receipts


def _store_tool_call_id_receipt(
    task: dict[str, Any], call_id: str, receipt: dict[str, Any],
) -> dict[str, dict]:
    """Store one newest call identity without retaining model/tool content."""
    with _tool_receipt_lock(task):
        receipts = _ensure_tool_call_id_receipts(task)
        cid = str(call_id or '')
        if not cid:
            return receipts
        capacity = int(task['_tool_result_cache_capacity'])
        res = _rust_call('dispatch.normalize_call_id_receipts', {
            'receipts': receipts,
            'capacity': capacity,
            'insert': {
                'call_id': cid,
                'receipt': {
                    'signature': str(receipt.get('signature') or ''),
                    'name': str(receipt.get('name') or ''),
                    'status': str(receipt.get('status') or 'done'),
                },
            },
        })
        receipts.clear()
        receipts.update(res['receipts'])
        _record_tool_call_id_receipt_evictions(task, int(res['evicted']), capacity)
        return receipts


_WRITE_TOOLS_BASE = frozenset({
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents',
    'run_command',
    'create_memory', 'update_memory', 'delete_memory', 'merge_memories',
})


def _registry_tool_flags() -> tuple[frozenset, frozenset]:
    """Union the literal base sets with ToolSpec-declared flags."""
    write = set(_WRITE_TOOLS_BASE)
    cacheable = set(_CACHEABLE_TOOLS_BASE)
    try:
        from lib.tools.registry import all_specs
        for spec in all_specs():
            write |= set(spec.write_tools)
            declared = spec.cacheable_tools
            cacheable |= set(
                spec.idempotent_tools if declared is None else declared)
    except Exception as e:
        logger.warning('[tool_dispatch] write-tool set incomplete: the registry flag union failed '
                       '(%s: %s); registered write tools may run unserialized as non-writes',
                       type(e).__name__, e, exc_info=True)
    return frozenset(write), frozenset(cacheable)


def _registry_confirmation_tools() -> frozenset[str]:
    names: set[str] = set()
    try:
        from lib.tools.registry import all_specs
        for spec in all_specs():
            names |= set(spec.confirmation_tools)
    except Exception as exc:
        logger.warning('[tool_dispatch] confirmation-tool set incomplete: the registry flag union failed '
                       '(%s: %s); tools that declare confirmation may run without approval',
                       type(exc).__name__, exc, exc_info=True)
    return frozenset(names)


def _registry_idempotent_tools() -> frozenset[str]:
    names = set(_CACHEABLE_TOOLS_BASE)
    try:
        from lib.tools.registry import all_specs
        for spec in all_specs():
            names.update(spec.idempotent_tools)
    except Exception as exc:
        logger.debug('[tool_dispatch] registry idempotency union skipped: %s', exc)
    return frozenset(names)


def _task_confirmation_tools(task: dict[str, Any]) -> frozenset[str]:
    names = set(_registry_confirmation_tools())
    env = task.get('_tool_env')
    if env is not None:
        try:
            names |= set(getattr(env, 'confirmation_names', ()))
        except Exception as exc:
            logger.warning('[tool_dispatch] confirmation-tool set incomplete: the task tool env union '
                           'failed (%s: %s); its custom tools may run without approval',
                           type(exc).__name__, exc, exc_info=True)
    return frozenset(names)


_WRITE_TOOLS, _CACHEABLE_TOOLS = _registry_tool_flags()
_IDEMPOTENT_TOOLS = _CACHEABLE_TOOLS
_INITIAL_WRITE_TOOLS = _WRITE_TOOLS
_INITIAL_IDEMPOTENT_TOOLS = _IDEMPOTENT_TOOLS
_ROUND_PARTITIONS_KEY = '_roundToolPartitions'


def _task_partitions(task: dict[str, Any]) -> tuple[frozenset, frozenset]:
    round_num = task.get('_activeRoundNum') if isinstance(task, dict) else None
    if not isinstance(round_num, int):
        return _resolve_task_partitions(task)
    key = (round_num, id(task.get('_tool_env')), id(_WRITE_TOOLS), id(_IDEMPOTENT_TOOLS))
    memo = task.get(_ROUND_PARTITIONS_KEY)
    if memo is not None and memo[0] == key:
        return memo[1]
    partitions = _resolve_task_partitions(task)
    task[_ROUND_PARTITIONS_KEY] = (key, partitions)
    return partitions


def batch_is_effect_free(task: dict[str, Any], tool_calls: list) -> bool:
    """True when every call of a response is in the result-reuse partition."""
    if not tool_calls:
        return False
    write, reusable = _task_partitions(task)
    projected = [
        {'function': {'name': call['function'].get('name')}}
        if isinstance(call, dict) and isinstance(call.get('function'), dict)
        else {}
        for call in tool_calls
    ]
    return bool(_rust_call('dispatch.batch_is_effect_free', {
        'tool_calls': projected,
        'write_tools': sorted(write),
        'reusable_tools': sorted(reusable),
    }))


def _resolve_task_partitions(task: dict[str, Any]) -> tuple[frozenset, frozenset]:
    live_write, live_idem = _registry_tool_flags()
    write = set(
        live_write if _WRITE_TOOLS is _INITIAL_WRITE_TOOLS else _WRITE_TOOLS)
    idem = set(
        live_idem if _IDEMPOTENT_TOOLS is _INITIAL_IDEMPOTENT_TOOLS
        else _IDEMPOTENT_TOOLS)
    try:
        from lib.mcp import get_bridge
        from lib.tasks_pkg.manager import task_user_id
        bridge = get_bridge(task_user_id(task))
        if bridge.connected:
            for ns_name, read_only in bridge.get_tool_safety().items():
                if not read_only:
                    write.add(ns_name)
    except Exception as e:
        logger.warning('[tool_dispatch] write-tool set incomplete: MCP tool classification failed '
                       '(%s: %s); MCP tools may run unserialized as non-writes',
                       type(e).__name__, e, exc_info=True)
    env = task.get('_tool_env')
    if env is not None:
        try:
            write |= getattr(env, 'write_names', frozenset())
            idem |= getattr(env, 'idempotent_names', frozenset())
        except Exception as e:
            logger.warning('[tool_dispatch] write-tool set incomplete: the task tool env union failed '
                           '(%s: %s); its custom write tools may run unserialized as non-writes',
                           type(e).__name__, e, exc_info=True)
    return frozenset(write), frozenset(idem)


def _task_idempotent_tools(task: dict[str, Any]) -> frozenset[str]:
    names = set(_registry_idempotent_tools())
    env = task.get('_tool_env')
    if env is not None:
        try:
            names.update(env.idempotent_names)
        except Exception as exc:
            logger.debug('[tool_dispatch] task idempotency union skipped: %s', exc)
    return frozenset(names)


def _make_cache_key(fn_name: str, fn_args: dict[str, Any]) -> str:
    """Build a deterministic cache key from tool name + arguments."""
    try:
        return str(_rust_call('dispatch.make_cache_key', {
            'fn_name': fn_name,
            'fn_args': fn_args,
        }))
    except (TypeError, ValueError) as _e_audit:
        logger.debug('[tool_dispatch] _make_cache_key caught %s: %s',
                     type(_e_audit).__name__, _e_audit)
        return f'{fn_name}::{fn_args}'


_PROJECT_CACHEABLE_TOOLS = frozenset({
    'read_files', 'list_dir', 'search_files', 'grep_search', 'find_files',
    'inspect_image',
})


def _invalidate_project_cache(task: dict, trigger: str = 'write_op') -> None:
    """Remove all project-tool cache entries after a write operation."""
    with _tool_receipt_lock(task):
        cache = _ensure_tool_result_cache(task)
        stale_keys = [k for k in cache if k.split('::', 1)[0] in _PROJECT_CACHEABLE_TOOLS]
        for k in stale_keys:
            del cache[k]
        if stale_keys:
            tool_counts: dict[str, int] = {}
            for k in stale_keys:
                tool_name = k.split('::', 1)[0]
                tool_counts[tool_name] = tool_counts.get(tool_name, 0) + 1
            breakdown = ', '.join(f'{n}={c}' for n, c in sorted(tool_counts.items()))
            logger.info('[DedupInvalidate] %d entries invalidated by %s: %s',
                        len(stale_keys), trigger, breakdown)


def _unpack_cache_entry(cached) -> tuple:
    """Unpack a dedup cache entry into 7 slots."""
    if not isinstance(cached, (tuple, list)):
        if isinstance(cached, (str, dict)):
            logger.debug('[Dedup] cache value is %s not tuple — wrapping', type(cached).__name__)
        else:
            logger.warning('[Dedup] cache value is unexpected type %s (not tuple/str/dict) '
                           '— wrapping; model will see str() of it', type(cached).__name__)
        return (cached, False, 'dedup', None, None, None, None)
    defaults = (None, False, 'dedup', None, None, None, None)
    padded = tuple(cached) + defaults[len(cached):]
    if len(cached) < 2 or len(cached) > 9:
        logger.warning('[Dedup] cache entry has unexpected length %d', len(cached))
    return padded[:7]


def _cache_entry_projection_items(cached):
    if isinstance(cached, (tuple, list)) and len(cached) >= 8:
        items = cached[7]
        return items if isinstance(items, list) else None
    return None


def _cache_entry_producer_metadata(cached):
    if isinstance(cached, (tuple, list)) and len(cached) >= 9:
        metadata = cached[8]
        return metadata if isinstance(metadata, dict) else None
    return None


def _build_cache_hit_meta(
    fn_name: str,
    fn_args: dict[str, Any],
    cached_content,
    is_prefetch: bool,
    cached_display=None,
) -> dict[str, Any]:
    """Build tool-specific display metadata for a cache/prefetch hit."""
    is_screenshot = isinstance(cached_content, dict) and bool(cached_content.get('__screenshot__'))
    content_str = (
        '' if is_screenshot
        else (cached_content if isinstance(cached_content, str) else str(cached_content))
    )
    short_url = ''
    if fn_name == 'fetch_url' and isinstance(fn_args, dict) and fn_args.get('url'):
        from lib.tasks_pkg.tool_display import _short_url
        short_url = _short_url(fn_args.get('url', ''))
    res = _rust_call('dispatch.build_cache_hit_meta', {
        'fn_name': fn_name,
        'fn_args': _json_safe_args(fn_args),
        'is_prefetch': bool(is_prefetch),
        'cached_content': cached_content if (is_screenshot or isinstance(cached_content, str)) else None,
        'content_str': content_str,
        'cached_display': cached_display if isinstance(cached_display, list) else None,
        'short_url': short_url,
    })
    if res.get('handled'):
        return res['meta']

    from lib.tasks_pkg.executor import _build_simple_meta
    source_label = 'Prefetch' if is_prefetch else 'Cache'
    if is_prefetch:
        return _build_simple_meta(
            fn_name, cached_content, source=source_label,
            title=fn_name,
            snippet='Pre-executed during streaming',
        )
    return _build_simple_meta(
        fn_name, cached_content, source=source_label,
        title=f'{fn_name} (cached)',
        snippet='Duplicate call — returning cached result',
        badge='cached',
    )

"""Hashing & diffing helpers for cache-break detection (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_PREFIX_FIELD_NAMES = (
    'content',
    'reasoning_content',
    'reasoning_details',
    'role',
    'thinking_signature',
    'tool_call_id',
    'tool_calls',
)
_PREFIX_FIELD_WIDTH = len(_PREFIX_FIELD_NAMES)
PrefixFieldRow = tuple[int | None, ...]


def _md5(text: str) -> str:
    """Fast 16-hex MD5 hash for comparison (not security)."""
    return str(_rust_call('cache.md5', {'text': str(text)}))


_LAST_SYSTEM_HASH: tuple[str, str] = ('', 'd41d8cd98f00b204')


def _hash_system_prompt(messages: list) -> str:
    """Hash the system message content."""
    global _LAST_SYSTEM_HASH
    for msg in messages:
        if isinstance(msg, dict) and msg.get('role') == 'system':
            content = msg.get('content', '')
            if isinstance(content, list):
                text = ''.join(
                    b.get('text', '') for b in content
                    if isinstance(b, dict) and b.get('type') == 'text'
                )
            else:
                text = str(content)
            last = _LAST_SYSTEM_HASH
            if last[0] == text:
                return last[1]
            digest = _md5(text)
            _LAST_SYSTEM_HASH = (text, digest)
            return digest
    return ''


def _hash_tools(tools: list | None) -> str:
    """Hash the tool definitions (aggregate)."""
    if not tools:
        return ''
    try:
        return str(_rust_call('cache.hash_tools', {'tools': tools}, strict_json=True))
    except (TypeError, ValueError) as e:
        logger.debug('[CacheTracking] Tool definitions not JSON-serializable, using str: %s', e)
        return _md5(str(tools))


def _hash_tools_per_tool(tools: list | None) -> dict[str, str]:
    """Hash each tool individually for per-tool diff reporting."""
    if not tools:
        return {}
    try:
        return dict(_rust_call('cache.hash_tools_per_tool', {'tools': tools}, strict_json=True))
    except (TypeError, ValueError):
        result: dict[str, str] = {}
        for tool in tools:
            fn = tool.get('function', {}) if isinstance(tool, dict) else {}
            name = fn.get('name', 'unknown') if isinstance(fn, dict) else 'unknown'
            try:
                result[name] = str(_rust_call('cache.hash_tools', {'tools': [tool]}, strict_json=True))
                # Per-tool hashes the single tool object, not a 1-element list.
                per = _rust_call('cache.hash_tools_per_tool', {'tools': [tool]}, strict_json=True)
                result[name] = per[name]
            except (TypeError, ValueError) as exc:
                logger.debug('[cache_tracking] _hash_tools_per_tool caught %s: %s', type(exc).__name__, exc)
                result[name] = _md5(str(tool))
        return result


def _diff_tool_hashes(
    old_hashes: dict[str, str],
    new_hashes: dict[str, str],
) -> list[str]:
    return list(_rust_call('cache.diff_tool_hashes', {
        'old_hashes': old_hashes,
        'new_hashes': new_hashes,
    }))


def _hash_prefix_fields(
    messages: list,
    prefix_count: int,
) -> list[PrefixFieldRow]:
    if prefix_count <= 0 or not messages:
        return []
    rows = _rust_call('cache.hash_prefix_fields', {
        'messages': messages[:prefix_count],
        'prefix_count': int(prefix_count),
    })
    return [tuple(row) for row in rows]


def _is_current_prefix_field_snapshot(snapshot: list) -> bool:
    if not snapshot:
        return True
    first = snapshot[0]
    return isinstance(first, tuple) and len(first) == _PREFIX_FIELD_WIDTH


def _diff_prefix_fields(old: list, new: list, max_report: int = 6) -> list:
    return list(_rust_call('cache.diff_prefix_fields', {
        'old': [list(r) if isinstance(r, tuple) else r for r in old],
        'new': [list(r) if isinstance(r, tuple) else r for r in new],
        'max_report': int(max_report),
    }))


def _first_changed_prefix_index(old: list, new: list) -> int:
    if not old and not new:
        return -1
    if (not _is_current_prefix_field_snapshot(old)
            or not _is_current_prefix_field_snapshot(new)):
        return -1
    return int(_rust_call('cache.first_changed_prefix_index', {
        'old': [list(r) for r in old],
        'new': [list(r) for r in new],
    }))

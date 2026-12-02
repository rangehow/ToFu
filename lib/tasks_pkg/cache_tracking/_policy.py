"""Pure cache-break thresholds, cause precedence and shared verdict buckets (Rust-backed)."""
from __future__ import annotations

from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

_MIN_CACHE_MISS_TOKENS = 2000
EDITABLE_TAIL_COUNT = 2
_MIN_NO_REUSE_TOKENS = 20000
MIN_CACHEABLE_PROMPT_TOKENS = 4096
BUCKET_NAMESPACE = 'cache_namespace_switch'
BUCKET_TURN_BOUNDARY = 'turn_boundary_rebill'
BUCKET_TTL_FLIP = 'ttl_flip'
BUCKET_TTL_EXPIRY = 'ttl_expiry'
_TTL_EXPIRY_CAUSE = 'ttl expiry (>'
DEFAULT_CACHE_TTL_S = 300
_MARKER_TTL_S = {'': 300, '5m': 300, '1h': 3600}
BUCKET_BREAKPOINT_LOST = 'breakpoint_lost'
BUCKET_MID_WINDOW = 'cache_mid_out_of_window'
BUCKET_WRITE_UNSETTLED = 'cache_write_unsettled'
BUCKET_TOOL_NAME_BUDGET = 'tool_name_budget'
BUCKET_UPSTREAM = 'upstream_identical'
BUCKET_BODY_CHANGE = 'body_change'
BUCKET_NO_BREAK = 'no_break'
BUCKET_INDETERMINATE = 'indeterminate'
BUCKET_UNCACHED = 'uncached'
BUCKET_OTHER = 'other'


def _classify_break(
    *, call_count: int, was_compaction: bool,
    prev_cache_read: int, cache_read: int,
    prev_cache_write: int, cache_write: int,
    prev_prefix_tokens: int,
) -> tuple[bool, bool, bool]:
    a, b, c = _rust_call('cache.classify_break', {
        'call_count': int(call_count),
        'was_compaction': bool(was_compaction),
        'prev_cache_read': int(prev_cache_read),
        'cache_read': int(cache_read),
        'prev_cache_write': int(prev_cache_write),
        'cache_write': int(cache_write),
        'prev_prefix_tokens': int(prev_prefix_tokens),
    })
    return bool(a), bool(b), bool(c)


def uncached_round(*, claude: bool, call_count: int, cache_read: int,
                   cache_write: int, prompt_tokens: int) -> bool:
    return bool(_rust_call('cache.uncached_round', {
        'claude': bool(claude),
        'call_count': int(call_count),
        'cache_read': int(cache_read),
        'cache_write': int(cache_write),
        'prompt_tokens': int(prompt_tokens),
    }))


def cache_ttl_window_s(markers) -> int:
    return int(_rust_call('cache.ttl_window_s', {'markers': markers}))


def _resolve_break_cause(
    *, client_changes: dict, prefix_mutation_break: bool,
    elapsed: float, cache_read: int, cache_write: int, prefix_mutated: bool,
    prefix_culprits: list | None = None,
    wire_proven_identical: bool = False,
    namespace_switch: list | None = None,
    namespace_verified_same: bool = False,
    ttl_window_s: int = DEFAULT_CACHE_TTL_S,
) -> str:
    return str(_rust_call('cache.resolve_break_cause', {
        'client_changes': dict(client_changes or {}),
        'prefix_mutation_break': bool(prefix_mutation_break),
        'elapsed': float(elapsed),
        'cache_read': int(cache_read),
        'cache_write': int(cache_write),
        'prefix_mutated': bool(prefix_mutated),
        'prefix_culprits': list(prefix_culprits or []),
        'wire_proven_identical': bool(wire_proven_identical),
        'namespace_switch': list(namespace_switch or []),
        'namespace_verified_same': bool(namespace_verified_same),
        'ttl_window_s': int(ttl_window_s),
    }))


def classify_verdict(verdict: dict | None) -> str:
    return str(_rust_call('cache.classify_verdict', {
        'verdict': dict(verdict) if isinstance(verdict, dict) else None,
    }))

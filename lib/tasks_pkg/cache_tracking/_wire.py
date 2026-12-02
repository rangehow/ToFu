"""Provider-bound cache evidence comparison, separate from token accounting (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.cache_tracking._state import CacheState
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)
_NON_MESSAGE_WIRE_CULPRITS = (
    '<hoisted>', '<bytes>system', '<bytes>tools', '<bytes>controls',
    '<breakpoint-lost>', '<ttl-flip>', '<mid-out-of-window>',
)


@dataclass(frozen=True)
class _WireEvidence:
    """Provider-bound evidence captured after final request translation."""

    fingerprint: Any = None
    static_prefix: str = ''
    system: Any = None
    markers: Any = None
    message_bytes: Any = None
    field_bytes: Any = None
    region: Any = None
    controls: Any = None
    routing: Any = None
    tool_count: int | None = None
    tool_name_bytes: int | None = None
    tool_name_budget_bytes: int | None = None


def _emit_logs(logs: list[dict[str, Any]]) -> None:
    for entry in logs:
        level = entry.get('level')
        msg = entry.get('message', '')
        if level == 'warning':
            logger.warning('%s', msg)
        elif level == 'debug':
            logger.debug('%s', msg)
        else:
            logger.info('%s', msg)


def _evidence_dict(ev: _WireEvidence) -> dict[str, Any]:
    return {
        'fingerprint': ev.fingerprint,
        'static_prefix': ev.static_prefix,
        'system': ev.system,
        'markers': ev.markers,
        'message_bytes': ev.message_bytes,
        'field_bytes': ev.field_bytes,
        'region': ev.region,
        'controls': ev.controls,
        'routing': ev.routing,
        'tool_count': ev.tool_count,
        'tool_name_bytes': ev.tool_name_bytes,
        'tool_name_budget_bytes': ev.tool_name_budget_bytes,
    }


def _wire_evidence_from_usage(usage: dict | None) -> _WireEvidence:
    if not usage:
        return _WireEvidence()
    d = _rust_call('cache.wire_evidence_from_usage', {'usage': usage})
    return _WireEvidence(**d)


def _detect_namespace_switch(
    *,
    current_routing: Any,
    previous_state: CacheState,
    was_compaction: bool,
    conv_id: str,
) -> tuple[list[str], bool]:
    res = _rust_call('cache.detect_namespace_switch', {
        'current_routing': current_routing,
        'previous_routing': previous_state.wire_routing,
        'previous_call_count': int(previous_state.call_count),
        'was_compaction': bool(was_compaction),
        'conv_id': str(conv_id or ''),
    })
    _emit_logs(res.get('logs') or [])
    return list(res['namespace_switch']), bool(res['namespace_verified_same'])


def describe_control_change(previous: Any, current: Any,
                            model_change: Any = None) -> str:
    return str(_rust_call('cache.describe_control_change', {
        'previous': previous,
        'current': current,
        'model_change': model_change,
    }))


@dataclass(frozen=True)
class DurableComparison:
    """Round 1 of a cold invocation against the persisted predecessor."""

    culprits: list[str]
    routing_diff: list[str]


def compare_durable_baseline(
    baseline: dict, evidence: _WireEvidence, *, conv_id: str, model: str,
    cache_read: int | None,
) -> DurableComparison:
    res = _rust_call('cache.compare_durable_baseline', {
        'baseline': baseline,
        'evidence': _evidence_dict(evidence),
        'conv_id': str(conv_id or ''),
        'model': str(model or ''),
        'cache_read': cache_read,
    })
    _emit_logs(res.get('logs') or [])
    return DurableComparison(
        culprits=list(res['culprits']),
        routing_diff=list(res['routing_diff']),
    )


@dataclass(frozen=True)
class WireComparison:
    comparable: bool
    bytes_comparable: bool
    prefix_changed: bool
    culprits: list[str]
    first_changed_index: int
    mutation_inside_prior_prefix: bool
    advertised_rewrite: bool
    ttl_window_s: int


def compare_wire_evidence(
    prev: CacheState, evidence: _WireEvidence, *, conv_id: str,
    was_compaction: bool, expected_covers: bool, expected_rewrite_index: int,
    api_first_changed: int, client_changes: dict, message_count: int,
    cache_read: int | None,
) -> WireComparison:
    res = _rust_call('cache.compare_wire_evidence', {
        'prev': {
            'call_count': int(prev.call_count),
            'message_count': int(prev.message_count),
            'last_cache_read_tokens': int(prev.last_cache_read_tokens),
            'last_cache_write_tokens': int(prev.last_cache_write_tokens),
            'wire_fp': prev.wire_fp,
            'wire_system': prev.wire_system,
            'wire_markers': prev.wire_markers,
            'wire_bytes': prev.wire_bytes,
            'wire_field_bytes': prev.wire_field_bytes,
            'wire_region': prev.wire_region,
            'wire_controls': prev.wire_controls,
        },
        'evidence': _evidence_dict(evidence),
        'conv_id': str(conv_id or ''),
        'was_compaction': bool(was_compaction),
        'expected_covers': bool(expected_covers),
        'expected_rewrite_index': int(expected_rewrite_index),
        'api_first_changed': int(api_first_changed),
        'client_changes': dict(client_changes or {}),
        'message_count': int(message_count),
        'cache_read': cache_read,
    })
    _emit_logs(res.get('logs') or [])
    return WireComparison(
        comparable=bool(res['comparable']),
        bytes_comparable=bool(res['bytes_comparable']),
        prefix_changed=bool(res['prefix_changed']),
        culprits=list(res['culprits']),
        first_changed_index=int(res['first_changed_index']),
        mutation_inside_prior_prefix=bool(res['mutation_inside_prior_prefix']),
        advertised_rewrite=bool(res['advertised_rewrite']),
        ttl_window_s=int(res['ttl_window_s']),
    )

"""Render confirmed cache-break diagnostics from one captured round (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger
from lib.tasks_pkg.cache_tracking._policy import DEFAULT_CACHE_TTL_S
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True)
class BreakReport:
    call_count: int
    conv_id: str
    cache_read: int
    cache_write: int
    previous_read: int
    previous_write: int
    elapsed: float
    usage: dict | None
    client_changes: dict
    prefix_mutation_break: bool
    turn_boundary_break: bool
    previous_turn_read: int
    prefix_mutated: bool
    prefix_culprits: list
    wire_proven_identical: bool
    namespace_switch: list
    namespace_verified_same: bool
    wire_culprits: list
    no_reuse: bool
    api_break: bool
    partial_no_reuse: bool
    previous_prefix_tokens: int
    cold_group: str = ''
    ttl_window_s: int = DEFAULT_CACHE_TTL_S
    round_baseline: object = None


def report_confirmed_break(report: BreakReport) -> dict:
    """Keep budget, boundary, routing and content cause precedence."""
    rb = report.round_baseline
    rb_payload = None
    if rb is not None:
        rb_payload = {
            'kind': getattr(rb, 'kind', 'none'),
            'culprits': list(getattr(rb, 'culprits', ()) or ()),
            'routing_diff': list(getattr(rb, 'routing_diff', ()) or ()),
        }
    res = _rust_call('cache.report_confirmed_break', {
        'call_count': int(report.call_count),
        'conv_id': str(report.conv_id or ''),
        'cache_read': int(report.cache_read),
        'cache_write': int(report.cache_write),
        'previous_read': int(report.previous_read),
        'previous_write': int(report.previous_write),
        'elapsed': float(report.elapsed or 0.0),
        'usage': report.usage,
        'client_changes': dict(report.client_changes or {}),
        'prefix_mutation_break': bool(report.prefix_mutation_break),
        'turn_boundary_break': bool(report.turn_boundary_break),
        'previous_turn_read': int(report.previous_turn_read),
        'prefix_mutated': bool(report.prefix_mutated),
        'prefix_culprits': list(report.prefix_culprits or []),
        'wire_proven_identical': bool(report.wire_proven_identical),
        'namespace_switch': list(report.namespace_switch or []),
        'namespace_verified_same': bool(report.namespace_verified_same),
        'wire_culprits': list(report.wire_culprits or []),
        'no_reuse': bool(report.no_reuse),
        'api_break': bool(report.api_break),
        'partial_no_reuse': bool(report.partial_no_reuse),
        'previous_prefix_tokens': int(report.previous_prefix_tokens),
        'cold_group': str(report.cold_group or ''),
        'ttl_window_s': int(report.ttl_window_s),
        'round_baseline': rb_payload,
    })
    level = res.get('log_level')
    msg = res.get('log_message')
    if msg:
        if level == 'warning':
            logger.warning('%s', msg)
        else:
            logger.info('%s', msg)
    return dict(res['verdict'])

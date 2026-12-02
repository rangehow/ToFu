"""Expose fixed delivery anchors as Prometheus histograms, without task labels.

Single-path Rust implementation backed by `tofu-tasks-core::delivery_and_events`.
"""
from lib.agent_core.generated_task_event_delivery_profile import DELIVERY_PROFILE_POLICY
from lib.tasks_pkg import _core_rust_bridge as _bridge


def emit_delivery_profile(out, profile, emit_counter, emit_gauge):
    plan = _bridge.call(
        'delivery_and_events.build_delivery_profile_metrics',
        {
            'profile': dict(profile or {}),
            'anchors': list(DELIVERY_PROFILE_POLICY['anchors']),
            'attempt_outcomes': list(DELIVERY_PROFILE_POLICY['attemptOutcomes']),
        },
        sanitize=True,
    )
    for g in plan['enabled_gauges']:
        emit_gauge(out, g['name'], g['help'], [(s['labels'], s['value']) for s in g['samples']])
    for c in plan['counters']:
        emit_counter(out, c['name'], c['help'], [(s['labels'], s['value']) for s in c['samples']])
    for g in plan['gauges']:
        emit_gauge(out, g['name'], g['help'], [(s['labels'], s['value']) for s in g['samples']])
    for c in plan['attempt_counters']:
        emit_counter(out, c['name'], c['help'], [(s['labels'], s['value']) for s in c['samples']])
    if plan['attempt_max_gauge'] is not None:
        g = plan['attempt_max_gauge']
        emit_gauge(out, g['name'], g['help'], [(s['labels'], s['value']) for s in g['samples']])
    if plan['histogram_lines']:
        out.extend(plan['histogram_lines'])
    if plan['stage_max_gauge'] is not None:
        g = plan['stage_max_gauge']
        emit_gauge(out, g['name'], g['help'], [(s['labels'], s['value']) for s in g['samples']])

"""Construct and converge the detached L2 continuation projection (Rust-backed)."""
from __future__ import annotations

from typing import Callable

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._constants import _SUMMARY_TRIGGER_RATIO
from lib.tasks_pkg.compaction._history import (
    coalesce_history_carriers, is_request_message,
)

logger = get_logger('lib.tasks_pkg.compaction._layer2._compact')


def _retained_projection(old_messages, recent_messages, anchor_msg, retained_entries, *, task=None):
    """Build the same attributed policy/user/execution shell for planning and adoption."""
    plan = _rust_bridge.call('projection_retained_plan', {
        'old_roles': [str(m.get('role') or '') if isinstance(m, dict) else '' for m in old_messages],
        'recent_is_request': [bool(is_request_message(m)) for m in recent_messages],
        'recent_is_anchor': [m is anchor_msg for m in recent_messages],
        'recent_contents': [
            m.get('content', '') if isinstance(m, dict) and is_request_message(m) else ''
            for m in recent_messages
        ],
        'retained_entries': list(retained_entries or ()),
    })
    result = []
    for step in plan:
        kind = step['kind']
        if kind == 'old':
            result.append(old_messages[int(step['index'])])
        elif kind == 'recent':
            result.append(recent_messages[int(step['index'])])
        else:
            result.append(step['message'])
    from lib.tasks_pkg.context_composer import compact_context_snapshots
    from lib.tasks_pkg.project_guidance import compact_project_guidance
    return compact_project_guidance(
        compact_context_snapshots(coalesce_history_carriers(result)), task)


def _with_restoration_reserve(candidate, source, *, task=None):
    """Account existing managed carriers that recomposition would restore."""
    from lib.tasks_pkg.context_composer import compact_context_snapshots
    from lib.tasks_pkg.project_guidance import compact_project_guidance
    kept = {id(m) for m in candidate}
    return compact_project_guidance(compact_context_snapshots([
        m for m in compact_context_snapshots(source)
        if m.get('_contextComposer') and id(m) not in kept] + candidate), task)


def converge_compaction_candidate(
    messages: list, task: dict | None, *, usable: int, proactive: bool,
    options: dict, log_prefix: str, log_id: str, estimate_tokens: Callable,
    trigger_threshold: Callable, is_bounded: Callable,
) -> None:
    """Remeasure the complete candidate and apply existing window policy."""
    def _project_tokens() -> tuple[int, str]:
        try:
            from lib.tasks_pkg.compaction._tokens import _count_tokens_authoritative
            return _count_tokens_authoritative(messages, task)
        except Exception as _pe:
            logger.debug('%s [Compact] convergence projection count failed '
                         '(%s) — using heuristic', log_prefix, _pe)
            return estimate_tokens(messages), 'heuristic'

    effective_trigger, _window_trigger, _working_set_trigger = trigger_threshold(task)
    admission_target = None
    if options.get('_compaction_trigger') in {'working_set', 'window', 'dispatch_guard'}:
        from lib.tasks_pkg.compaction._admission_budget import resolve_admission_budget
        _, admission_target = resolve_admission_budget(
            task, round_num=int(options.get('_compaction_round') or 0))
    c_info = _rust_bridge.call('projection_convergence_ceiling', {
        'usable': int(usable),
        'summary_trigger_ratio': float(_SUMMARY_TRIGGER_RATIO),
        'effective_trigger': int(effective_trigger),
        'proactive': bool(proactive),
        'admission_target': int(admission_target) if admission_target is not None else None,
    })
    ceiling = int(c_info['ceiling'])
    ceiling_kind = str(c_info['ceilingKind'])
    proj_tokens, proj_method = _project_tokens()
    if proj_tokens > ceiling and is_bounded(task):
        logger.warning('%s [Compact] Complete candidate exceeds safety target; '
                       'retaining hot tail for final admission', log_prefix)
    elif proj_tokens > ceiling:
        logger.warning(
            '%s [Compact] Post-fold STILL over ceiling: projected=%d (via %s) '
            '> ceiling=%d (%s; usable=%d) — preserved hot-tail rounds are '
            'oversized; converging with pairing-safe head-truncate',
            log_prefix, proj_tokens, proj_method, ceiling, ceiling_kind, usable)
        from lib.tasks_pkg.compaction._reactive import _head_truncate
        _tok_pre = estimate_tokens(messages)
        _dropped = _head_truncate(
            messages, task,
            token_target=max(1, ceiling - max(0, proj_tokens - _tok_pre)),
            event_name='post_compact_converge')
        _tok_post = estimate_tokens(messages)
        logger.warning(
            '%s [Compact] Post-fold head-truncate dropped %d message(s): '
            'preserved-region tokens %d → %d (conv=%s round=%s)',
            log_prefix, _dropped, _tok_pre, _tok_post, log_id,
            (task.get('round_num') if task else '?'))
        proj_after, _ = _project_tokens()
        if proj_after > ceiling:
            logger.error(
                '%s [Compact] Post-fold convergence INCOMPLETE — projected still '
                '%d > ceiling=%d after head-truncate (dropped=%d; only the system '
                'prefix + an oversized hot round remain). Passing through; the '
                'reactive 413 net must bound this request. conv=%s round=%s',
                log_prefix, proj_after, ceiling, _dropped, log_id,
                (task.get('round_num') if task else '?'))

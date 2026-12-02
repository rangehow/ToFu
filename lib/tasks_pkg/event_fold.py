"""Fold the persisted per-delta event log into authoritative live state.

Single-path Rust implementation backed by `tofu-tasks-core::delivery_and_events`.
"""

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)


def fold_text_from_events(events):
    """Reconstruct ``(content, thinking)`` from an ordered event list."""
    normalized = []
    for ev in events or []:
        payload = ev.get('payload', ev) if isinstance(ev, dict) else None
        if not isinstance(payload, dict):
            continue
        etype = payload.get('type')
        if etype == 'delta':
            c = payload.get('content')
            normalized.append({
                'type': 'delta',
                'content': c,
                'thinking': payload.get('thinking'),
            })
        elif etype in ('delta_reset', 'retry_reset'):
            normalized.append({'type': etype})
    res = _bridge.call(
        'delivery_and_events.fold_text_from_events',
        {'events': normalized},
        sanitize=True,
    )
    return res['content'], res['thinking']


def fold_cold_state(task_id, checkpoint_content='', checkpoint_thinking='',
                    checkpoint_epoch=0):
    """Return authoritative cold text plus its effective generation."""
    checkpoint_epoch = int(checkpoint_epoch or 0)
    event_limit = 10000
    try:
        from lib.agent_core.events import assert_registered_event_types
        from lib.tasks_pkg.event_log import read_events
        events = read_events(task_id, since_event_id=None, limit=event_limit)
        assert_registered_event_types(events, consumer='event_fold')
        folded_c, folded_t = fold_text_from_events(events)
        slim_events = [
            {
                'event_id': ev.get('event_id') if isinstance(ev, dict) else None,
                'payload': {
                    'contentEpoch': (
                        (ev.get('payload', ev) if isinstance(ev, dict) else {}).get('contentEpoch')
                        if isinstance((ev.get('payload', ev) if isinstance(ev, dict) else None), dict)
                        else None
                    ),
                },
            }
            for ev in (events or [])
        ]
        res = _bridge.call(
            'delivery_and_events.fold_cold_state_resolve',
            {
                'events': slim_events,
                'folded_c': folded_c or '',
                'folded_t': folded_t or '',
                'checkpoint_content': checkpoint_content or '',
                'checkpoint_thinking': checkpoint_thinking or '',
                'checkpoint_epoch': checkpoint_epoch,
                'event_limit': event_limit,
            },
            sanitize=True,
        )
    except Exception as e:
        logger.warning('[EventFold] fold failed for task=%s: %s — using checkpoint',
                       (task_id or ''), e)
        return (checkpoint_content or '', checkpoint_thinking or '',
                checkpoint_epoch)
    if res.get('incomplete_newer_epoch'):
        logger.warning(
            '[EventFold] newer content epoch ignored for task=%s because the '
            'event log is incomplete (checkpoint_epoch=%d event_epoch=%d '
            'rows=%d first=%s last=%s)',
            (task_id or ''), checkpoint_epoch, int(res.get('event_epoch') or 0),
            len(events or []), res.get('first_event_id'), res.get('last_event_id'))
    return res['content'], res['thinking'], int(res['epoch'])


def fold_cold_state_text(task_id, checkpoint_content='', checkpoint_thinking='',
                         checkpoint_epoch=0):
    """Compatibility facade returning only ``(content, thinking)``."""
    content, thinking, _epoch = fold_cold_state(
        task_id, checkpoint_content, checkpoint_thinking, checkpoint_epoch)
    return content, thinking

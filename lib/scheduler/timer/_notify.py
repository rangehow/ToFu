"""Best-effort timer-list invalidation over the shared push socket."""
from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)


def notify_timer_changed(change: str, *, user_id: int) -> None:
    try:
        from lib.agent_core.push import push_event
        push_event('timer', '*', {'type': 'timer_changed', 'change': str(change or 'updated')[:40]}, user_id=user_id)
    except Exception as exc:
        logger.debug('[Timer] push invalidation failed (%s): %s', change, exc)

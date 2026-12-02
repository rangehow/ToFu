"""Goal-run close-out machinery (Rust-backed record merge & retention pruning)."""

from __future__ import annotations

import time
import uuid

from lib.agent_core.events import EventType, build_event
from lib.billing import _rust_bridge
from lib.goal_runs.run_pins import clear_run_id, resolve_recent_run_id, resolve_run_anchor_turn_id
from lib.log import get_logger

logger = get_logger(__name__)


def store_run_record(conv_id: str, run_id: str, *, user_id: int, reason: str, text: str = '', unsent: bool = False, translated: str = '', has_full_report: bool = False) -> dict | None:
    try:
        from lib.agent_verdict import INCOMPLETE_STOP_REASONS, autopilot_summary_retention
        from lib.conversations import update_conversation_settings
    except Exception:
        return None
    anchor_turn_id = resolve_run_anchor_turn_id(conv_id, run_id, user_id=user_id)
    try:
        out = {'record': None}

        def _mut(settings):
            summaries = settings.get('autopilotSummaries')
            merged = _rust_bridge.call('goal_closeout_merge_record', {
                'summaries': summaries if isinstance(summaries, dict) else {}, 'run_id': run_id, 'reason': reason,
                'text': text or '', 'translated': translated or '', 'unsent': bool(unsent),
                'has_full_report': bool(has_full_report), 'anchor_turn_id': anchor_turn_id or '',
                'now_ms': int(time.time() * 1000), 'new_summary_id': str(uuid.uuid4()),
                'incomplete_reasons': list(INCOMPLETE_STOP_REASONS), 'retain': int(autopilot_summary_retention() or 0),
            }, sanitize=True, strict=False)
            settings['autopilotSummaries'] = merged['summaries']
            out['record'] = merged['record']
            return None

        return out['record'] if update_conversation_settings(conv_id, _mut, user_id=user_id) is not None else None
    except Exception as e:
        logger.error('[Autopilot] conv=%s run record store failed: %s', conv_id, e, exc_info=True)
        return None


def emit_run_concluded(conv_id: str, run_id: str, text: str, config: dict | None, *, user_id: int) -> None:
    try:
        proj = ((config or {}).get('projectPath') or '').strip()
        if not proj or not conv_id:
            return
        from lib.conversations.project_brain import add_narrative
        summary = (text or '').strip().splitlines()[0] if text else ''
        add_narrative(proj, kind='run_concluded', text=summary or 'Autopilot run concluded', user_id=user_id, conversation_id=conv_id, command_id=f'autopilot-run-concluded:{run_id}')
    except Exception:
        pass


def conclude_run(conv_id: str, *, user_id: int, reason: str = 'stopped', run_id: str = '') -> dict | None:
    if not conv_id:
        return None
    run_id = run_id or resolve_recent_run_id(conv_id, user_id=user_id)
    if not run_id:
        return None
    record = store_run_record(conv_id, run_id, user_id=user_id, reason=reason)
    clear_run_id(conv_id, user_id=user_id)
    return record


def emit_run_concluded_event(task: dict, conv_id: str, run_id: str, reason: str = 'task_done', report: str = '', has_full_report: bool = False) -> dict | None:
    from lib.tasks_pkg.manager import append_event, task_user_id
    owner_user_id = int(task_user_id(task))
    record = store_run_record(conv_id, run_id, user_id=owner_user_id, reason=reason, text=report, has_full_report=has_full_report)
    if record is None:
        return None
    emit_run_concluded(conv_id, run_id, report, task.get('config'), user_id=owner_user_id)
    try:
        append_event(task, build_event(EventType.AUTOPILOT_RUN_CONCLUDED, runId=run_id, record=record))
    except Exception:
        pass
    return record


__all__ = ['conclude_run', 'emit_run_concluded', 'emit_run_concluded_event', 'store_run_record']

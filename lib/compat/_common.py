"""lib/compat/_common.py — shared compat helpers backed by `tofu-core-utils`."""

from __future__ import annotations

from contextlib import nullcontext

from lib.error_envelope import BadRequest, _rust_bridge as _bridge
from lib.ids import short_id  # noqa: F401 — re-exported for back-compat
from lib.log import get_logger
from lib.turn_verdict import TerminalTaskFailure, TurnVerdict, require_deliverable_task

logger = get_logger(__name__)

CompatTerminalFailure = TerminalTaskFailure
_EFFORT_RUNGS = frozenset({'low', 'medium', 'high', 'xhigh', 'max'})
_EFFORT_ALIASES = {'minimal': 'low'}


class CompatModelAttributionUnknown(RuntimeError):
    """A model switch happened but the paid ledger names no answering model."""

    cause = 'model_attribution_unknown'


_bridge.register_error_type(
    'BadRequest', lambda resp, msg: BadRequest(msg, field=str(resp.get('field') or '')),
)
_bridge.register_error_type(
    'CompatModelAttributionUnknown', lambda _resp, msg: CompatModelAttributionUnknown(msg),
)


def require_deliverable_terminal(task: dict, terminal_event: dict | None = None) -> TurnVerdict:
    """Return one canonical terminal verdict or reject a false success."""
    return require_deliverable_task(task, terminal_event)


def _snapshot_event_types(task: dict) -> list[object]:
    lock = task.get('events_lock')
    with (lock if lock is not None else nullcontext()):
        events = list(task.get('events') or ())
    return [ev.get('type') for ev in events if isinstance(ev, dict)]


def _attribution_payload(task: dict, requested_model: str, terminal_event: dict | None = None) -> dict:
    event = terminal_event or {}
    return {
        'task_id': task.get('id'), 'requested_model': requested_model,
        'fallback_model': task.get('_fallback_model'),
        'terminal_fallback_model': event.get('fallbackModel'),
        'event_rounds': event.get('apiRounds'), 'task_rounds': task.get('apiRounds'),
        'event_types': _snapshot_event_types(task),
    }


def _claude_family_flags(body: dict) -> tuple[bool, bool]:
    from lib.model_info import is_claude, is_claude_opus_47
    model = body.get('model') or ''
    return bool(is_claude_opus_47(model)), bool(is_claude(model))


def _translate_request(op: str, body: dict) -> tuple[list[dict], dict, dict]:
    is_opus47, is_cl = _claude_family_flags(body)
    res = _bridge.call(
        op, {'body': body, 'is_claude_opus_47': is_opus47, 'is_claude': is_cl}, strict=False,
    )
    if res.get('ignored_effort') is not None:
        logger.debug('[compat] ignoring unrecognised effort rung %r', res['ignored_effort'])
    cfg = res['cfg']
    from lib.agent_core.personal_scope import apply_headless_personal_defaults
    apply_headless_personal_defaults(cfg)
    return res['messages'], cfg, res['options']


def _answer_rows(task: dict, rounds) -> list[dict]:
    return _bridge.call('cmp_answer_rows', {'task_id': task.get('id'), 'rounds': rounds}, strict=False)


def _attribution_unknowable(task: dict, terminal_event: dict, rounds) -> bool:
    return bool(_bridge.call('cmp_attribution_unknowable', {
        'fallback_model': task.get('_fallback_model'),
        'terminal_fallback_model': terminal_event.get('fallbackModel'),
        'rounds': rounds, 'event_types': _snapshot_event_types(task),
    }, strict=False))


def responding_models(
    task: dict, requested_model: str, terminal_event: dict | None = None,
) -> tuple[str, list[str]]:
    """Return ``(answering_model, served_models)`` for a delivered turn."""
    res = _bridge.call('cmp_responding_models', _attribution_payload(task, requested_model, terminal_event), strict=False)
    return res['model'], res['served_models']


def apply_common_cfg(cfg: dict, body: dict) -> None:
    """Map the fields common to both compat request shapes onto ``cfg`` in place."""
    cfg.update(_bridge.call('cmp_apply_common_cfg', {'body': body}, strict=False))


def _extract_effort(body: dict) -> str:
    res = _bridge.call('cmp_extract_effort', {'body': body}, strict=False)
    if res.get('ignored_effort') is not None:
        logger.debug('[compat] ignoring unrecognised effort rung %r', res['ignored_effort'])
    return res['rung']


def apply_thinking_cfg(cfg: dict, body: dict) -> None:
    """Map an inbound request's thinking and effort intent onto ``cfg`` in place."""
    is_opus47, is_cl = _claude_family_flags(body)
    res = _bridge.call('cmp_apply_thinking_cfg', {
        'body': body, 'is_claude_opus_47': is_opus47,
        'is_claude': is_cl, 'has_thinking_enabled': 'thinkingEnabled' in cfg,
    }, strict=False)
    if res.get('ignored_effort') is not None:
        logger.debug('[compat] ignoring unrecognised effort rung %r', res['ignored_effort'])
    cfg.update(res['updates'])


def apply_tools_and_personal_defaults(cfg: dict, body: dict) -> None:
    """Disable auto-tools with explicit tools[] and fail personal defaults closed."""
    existing = {k: cfg[k] for k in ('searchMode', 'fetchEnabled', 'mcpEnabled') if k in cfg}
    cfg.update(_bridge.call('cmp_apply_tools_defaults', {'cfg': existing, 'body': body}, strict=False))
    from lib.agent_core.personal_scope import apply_headless_personal_defaults
    apply_headless_personal_defaults(cfg)


__all__ = [
    'CompatTerminalFailure', 'apply_common_cfg', 'apply_thinking_cfg',
    'apply_tools_and_personal_defaults', 'require_deliverable_terminal', 'short_id',
]

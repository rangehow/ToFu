# HOT_PATH — called once per stream round to sanitize any malformed
# tool_call.arguments payload the model just emitted.
"""Sanitize malformed ``tool_call.arguments`` JSON before the next gateway roundtrip (Rust-backed)."""

from __future__ import annotations

from typing import Any, Iterable

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def sanitize_malformed_tool_call_args(
    parsed_tcs: Iterable[tuple],
    messages: list[dict[str, Any]],
    *,
    tid: str,
    conv_id: str,
    model: str,
) -> None:
    """Rewrite malformed ``tool_call.arguments`` to ``'{}'`` in place."""
    last_msg = messages[-1] if messages else {}
    live_calls = [
        call for call in (last_msg.get('tool_calls', []) or [])
        if isinstance(call, dict)
    ] if isinstance(last_msg, dict) else []
    live_index_by_obj = {id(call): idx for idx, call in enumerate(live_calls)}
    live_projected = []
    for call in live_calls:
        fn = call.get('function')
        has_fn_dict = isinstance(fn, dict)
        raw_args = fn.get('arguments', '') if has_fn_dict else ''
        live_projected.append({
            'id': str(call.get('id') or ''),
            'has_fn_dict': has_fn_dict,
            'args_is_dict': isinstance(raw_args, dict),
            'raw_args': raw_args if isinstance(raw_args, str) else None,
        })
    parsed_projected = [
        {
            'exact_live_index': live_index_by_obj.get(id(tc)) if isinstance(tc, dict) else None,
            'fn_name': str(fn_name or ''),
            'tc_id': str(tc_id or ''),
            'has_parse_error': bool(args_parse_err),
        }
        for tc, fn_name, tc_id, _fn_args, _rn, _round_entry, args_parse_err in parsed_tcs
    ]
    actions = _rust_call('orchestrator.plan_sanitize_tool_call_args', {
        'live_calls': live_projected,
        'parsed_entries': parsed_projected,
    })
    for act in actions:
        kind = act['kind']
        tc_id_short = str(act.get('tc_id') or '')[:12]
        fn_name = str(act.get('fn_name') or '')
        if kind == 'unmatched':
            logger.warning(
                '[%s] conv=%s Could not occurrence-pair malformed tool args '
                'for tool=%s tc_id=%s; refusing to guess a live call',
                tid, conv_id, fn_name, tc_id_short)
        elif kind == 'keep_valid_json':
            logger.info(
                '[%s] conv=%s Keeping valid-JSON tool_call args for '
                'tool=%s tc_id=%s (%d chars) — rejection was '
                'contract-level; payload preserved as evidence for the recovery round',
                tid, conv_id, fn_name, tc_id_short, act['chars'])
        elif kind == 'sanitize':
            live_tc = live_calls[int(act['live_index'])]
            live_tc['function']['arguments'] = '{}'
            logger.info(
                '[%s] conv=%s Sanitized malformed tool_call args for '
                'tool=%s tc_id=%s (was %d chars) — error fed back to '
                'model in matching tool_result; gateway sees valid JSON',
                tid, conv_id, fn_name, tc_id_short, act['was_chars'])
            preview = act.get('raw_preview')
            if preview:
                logger.info(
                    '[%s] conv=%s   ↳ raw malformed args for tc_id=%s model=%s: %r%s',
                    tid, conv_id, tc_id_short, model, preview,
                    '…(truncated)' if act.get('raw_truncated') else '')

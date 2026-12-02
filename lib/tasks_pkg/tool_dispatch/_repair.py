# HOT_PATH
"""Harness self-repair UI surfacing — Rust-backed repair-summary + stale-round patching."""

from __future__ import annotations

import json

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tool_input_repair import LOCAL_FILE_TOOL_REDIRECT
from lib.tasks_pkg.tool_display import _build_tool_round_entry

logger = get_logger(__name__)


def _build_repair_summary(json_repaired: bool, repair_log, tool_name_aliased: str | None = None,
                          resolved_tool_name: str | None = None, warnings=()) -> dict | None:
    """Build a UI-facing repair descriptor, or None when nothing was fixed."""
    clean_log = []
    for entry in (repair_log or []):
        try:
            path, pattern = entry
        except (ValueError, TypeError) as e:
            logger.debug('[tool_dispatch] skipping malformed repair_log entry %r: %s', entry, e)
            continue
        clean_log.append([str(path), str(pattern)])
    return _rust_call('dispatch.build_repair_summary', {
        'json_repaired': bool(json_repaired),
        'repair_log': clean_log,
        'tool_name_aliased': tool_name_aliased,
        'resolved_tool_name': resolved_tool_name,
        'warnings': [str(w) for w in (warnings or ())],
        'local_redirect_key': LOCAL_FILE_TOOL_REDIRECT,
    })


def _apply_repair_to_round(round_entry: dict, fn_name: str, fn_args: dict,
                           repair_summary: dict, project_enabled: bool,
                           conv_id, task=None) -> str | None:
    """Patch a stale (early-announced) round entry after a late repair."""
    round_entry['_repaired'] = repair_summary
    if round_entry.get('toolName') != fn_name:
        round_entry['toolName'] = fn_name
    try:
        tc_args_str = json.dumps(fn_args, ensure_ascii=False) if fn_args else '{}'
        _, fresh_entry, _ = _build_tool_round_entry(
            fn_name, fn_args, round_entry.get('toolCallId', ''), tc_args_str,
            round_entry.get('roundNum', 1) - 1, project_enabled, conv_id=conv_id,
            task=task,
        )
        fresh_query = fresh_entry.get('query')
        changed = bool(fresh_query) and fresh_query != round_entry.get('query')
        if fresh_query:
            round_entry['query'] = fresh_query
        round_entry['toolArgs'] = tc_args_str
        return fresh_query if changed else None
    except Exception as e:
        logger.debug('[ToolDispatch] repair display refresh failed for %s: %s',
                     fn_name, e)
        return None

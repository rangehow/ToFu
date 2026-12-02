"""Causal replay rules for persisted tool-round occurrences (pure-Rust backed)."""

from __future__ import annotations

import copy
import json
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.tool_results import _rust_bridge as _bridge

SUPERSEDED_PROVIDER_ATTEMPT_FIELD = '_providerAttemptDiscarded'
TOOL_REPLAY_PROJECTION_VERSION = 3
_DELEGATED_EXECUTION_SOURCES = frozenset({'execute_calls', 'execute_program'})

UNRECORDED_TOOL_RESULT_TEXT = (
    "Result not recorded: this call's execution was interrupted before its "
    "result was durably saved, so its effect is unknown. Check its effect "
    "before relying on it or repeating it."
)
UNRECORDED_TOOL_RESULT_FIELD = '_resultNotRecorded'


def is_delegated_execution_receipt(row: Mapping[str, Any]) -> bool:
    source = row.get('source')
    return isinstance(source, str) and source in _DELEGATED_EXECUTION_SOURCES


def model_tool_content(round_entry: Mapping[str, Any]) -> Any:
    if (isinstance(round_entry.get('toolModelContent'), list)
            and not round_entry.get('_persistCompacted')
            and round_entry.get('compactionLayer') != 'L1'):
        return copy.deepcopy(round_entry['toolModelContent'])
    return round_entry.get('toolContent') or ''


def _extract_container_children_map(rows: list[Any]) -> dict[str, Any]:
    children_map: dict[str, Any] = {}
    for pos, row in enumerate(rows):
        if not isinstance(row, Mapping) or row.get('_hiddenToolAdapter') is not True:
            continue
        from lib.tools.gateway_result_projection import gateway_result_children
        content = row.get('toolContent')
        children = gateway_result_children(content)
        if children is None and isinstance(content, str):
            from lib.tools.result_projection_text import load_text_field
            envelope = load_text_field(content, 'summary')
            if isinstance(envelope, dict) and envelope.get('truncated') is not True:
                children = gateway_result_children(envelope['summary'])
        if children is not None:
            children_map[str(pos)] = children
    return children_map


def normalize_replay_tool_arguments(value: Any) -> tuple[str | None, bool]:
    if isinstance(value, Mapping):
        try:
            json.dumps(dict(value), ensure_ascii=False, allow_nan=False)
        except (TypeError, ValueError, OverflowError):
            return None, False
        payload_val: Any = dict(value)
    elif isinstance(value, str) or value is None:
        payload_val = value
    else:
        return None, False
    res = _bridge.call('tr_normalize_replay_args', {'value': payload_val})
    return res.get('arguments'), bool(res.get('repaired'))


def is_superseded_provider_attempt_round(value: Any) -> bool:
    if not isinstance(value, Mapping):
        return False
    return bool(
        _bridge.call('tr_is_superseded_round', {'value': value}, sanitize=True, strict=False)
    )


@dataclass(frozen=True)
class ToolRoundReplayPrefix:
    rounds: tuple[dict[str, Any], ...]
    positions: tuple[int, ...]
    raw_prefix_length: int
    ignored_count: int
    blocked_position: int | None = None
    blocked_reason: str = ''
    delegated_receipt_count: int = 0


def _prepare_replay_rows(raw_values: list[Any]) -> list[Any]:
    out: list[Any] = []
    for row in raw_values:
        if isinstance(row, Mapping) and 'toolArgs' in row and isinstance(row['toolArgs'], Mapping):
            try:
                json.dumps(dict(row['toolArgs']), ensure_ascii=False, allow_nan=False)
            except (TypeError, ValueError, OverflowError):
                copied = dict(row)
                copied['toolArgs'] = 0  # non-protocol sentinel -> invalid_tool_arguments
                out.append(copied)
                continue
        out.append(row)
    return out


def scan_replayable_tool_round_prefix(values: Any) -> ToolRoundReplayPrefix:
    raw_values = list(values) if isinstance(values, (list, tuple)) else []
    prepared = _prepare_replay_rows(raw_values)
    children_map = _extract_container_children_map(raw_values)
    res = _bridge.call(
        'tr_scan_replayable_prefix',
        {'values': prepared, 'container_children': children_map},
        sanitize=True,
        strict=False,
    )
    return ToolRoundReplayPrefix(
        rounds=tuple(res['rounds']),
        positions=tuple(res['positions']),
        raw_prefix_length=int(res['raw_prefix_length']),
        ignored_count=int(res['ignored_count']),
        blocked_position=res['blocked_position'],
        blocked_reason=str(res['blocked_reason']),
        delegated_receipt_count=int(res['delegated_receipt_count']),
    )


def pair_announced_tool_calls(values: Any) -> list[Any]:
    rows = list(values) if isinstance(values, (list, tuple)) else []
    if not any(isinstance(row, Mapping) and row.get('_anthropicContentBlocks') for row in rows):
        return rows
    return list(
        _bridge.call('tr_pair_announced_calls', {'values': rows}, sanitize=True, strict=False)
    )


def checkpoint_retention_positions(
    values: Any,
    prefix: ToolRoundReplayPrefix,
) -> tuple[int, list[int]]:
    raw_values = list(values) if isinstance(values, (list, tuple)) else []
    res = _bridge.call(
        'tr_checkpoint_retention_positions',
        {'values': raw_values, 'blocked_position': prefix.blocked_position},
        sanitize=True,
        strict=False,
    )
    return int(res['boundary']), [int(p) for p in res['positions']]


def canonical_resume_anchor(
    operation: str,
    requested: Any,
    stored: Any,
) -> dict[str, Any] | None:
    if not isinstance(stored, Mapping):
        return None
    res = _bridge.call(
        'tr_canonical_resume_anchor',
        {'operation': str(operation), 'requested': requested, 'stored': dict(stored)},
        sanitize=True,
        strict=False,
    )
    return dict(res) if isinstance(res, dict) else None


__all__ = [
    'TOOL_REPLAY_PROJECTION_VERSION',
    'SUPERSEDED_PROVIDER_ATTEMPT_FIELD',
    'UNRECORDED_TOOL_RESULT_FIELD',
    'UNRECORDED_TOOL_RESULT_TEXT',
    'canonical_resume_anchor',
    'checkpoint_retention_positions',
    'ToolRoundReplayPrefix',
    'is_superseded_provider_attempt_round',
    'normalize_replay_tool_arguments',
    'pair_announced_tool_calls',
    'scan_replayable_tool_round_prefix',
]

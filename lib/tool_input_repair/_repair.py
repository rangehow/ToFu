"""Repair primitives + the public validate-then-repair orchestrators (pure-Rust backed)."""

from __future__ import annotations

import json
from typing import Any

from lib.log import audit_log, get_logger
from lib.tool_input_repair._schema import RepairLog, _schemas
from lib.tool_input_repair._transform import (
    _STRUCTURAL_TRANSFORMS,
    _apply_structural_transform,
    _resolve_spawn_role,
)
from lib.tool_results import _rust_bridge as _bridge
from lib.tools.contracts import (
    DISPLAY_TEXT_PARAMS,
    NEVER_CLAMP_PARAMS,
    clamp_arguments_to_schema,
)
from lib.tools.project import retired_edit_operation_error

logger = get_logger(__name__)

_DELETE_KEY = object()


def _try_parse_json(s: str) -> tuple[bool, Any]:
    ok, val = _bridge.call('tir_try_parse_json', {'s': str(s)})
    return bool(ok), val


def _lenient_json(s: str) -> Any:
    from lib.utils import repair_json
    return repair_json(s)


def _coerce_primitive(value: str, target: str) -> tuple[bool, Any]:
    ok, val = _bridge.call(
        'tir_coerce_primitive', {'value': str(value), 'target': str(target)}
    )
    return bool(ok), val


def _strip_leaked_tool_call_syntax(value: str) -> tuple[bool, str]:
    changed, cleaned = _bridge.call(
        'tir_strip_leaked_tool_call_syntax', {'value': str(value)}
    )
    return bool(changed), str(cleaned)


def _json_type_of(value: Any) -> str:
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'boolean'
    if isinstance(value, int):
        return 'integer'
    if isinstance(value, float):
        return 'number'
    if isinstance(value, str):
        return 'string'
    if isinstance(value, list):
        return 'array'
    if isinstance(value, dict):
        return 'object'
    return 'unknown'


def _repair_one_value(
    value: Any,
    expected: str,
    *,
    is_required: bool,
) -> tuple[bool, Any, str | None]:
    res = _bridge.call(
        'tir_repair_one_value',
        {'value': value, 'expected': str(expected), 'is_required': bool(is_required)},
        sanitize=True,
        strict=False,
    )
    if not res.get('changed'):
        return False, value, None
    if res.get('delete'):
        return True, _DELETE_KEY, res.get('pattern')
    return True, res.get('value'), res.get('pattern')


def _apply_value_bounds(
    tool_name: str, repaired: dict[str, Any],
) -> tuple[dict[str, Any], RepairLog]:
    params = _schemas().get(tool_name)
    if not isinstance(params, dict):
        return repaired, []
    try:
        out, log = clamp_arguments_to_schema(
            repaired,
            params,
            truncatable=DISPLAY_TEXT_PARAMS.get(tool_name, frozenset()),
            clamp_exempt=NEVER_CLAMP_PARAMS.get(tool_name, frozenset()),
        )
    except Exception as e:
        logger.warning('[ToolRepair] bounds pass failed for %s: %s', tool_name, e)
        return repaired, []
    return (out if isinstance(out, dict) else repaired), log


def validate_then_repair(
    tool_name: str,
    fn_args: Any,
    *,
    model: str = '',
) -> tuple[dict[str, Any], RepairLog]:
    if not isinstance(fn_args, dict):
        return {}, []
    schema = _schemas().get(tool_name)
    pre_log: RepairLog = []
    pre_args = fn_args
    pre_changed = False
    if tool_name in _STRUCTURAL_TRANSFORMS:
        pre_args, shape_changed = _apply_structural_transform(tool_name, dict(fn_args))
        pre_changed = pre_args != fn_args
        if shape_changed:
            pre_log.append((tool_name, 'structural_transform'))
    role = _resolve_spawn_role(tool_name, pre_args)
    res = _bridge.call(
        'tir_validate_then_repair',
        {
            'tool_name': str(tool_name),
            'fn_args': pre_args,
            'schema': schema if isinstance(schema, dict) else None,
            'resolved_spawnable_role': role,
            'skip_structural': tool_name in _STRUCTURAL_TRANSFORMS,
        },
        sanitize=True,
        strict=False,
    )
    log: RepairLog = pre_log + [(str(p), str(k)) for p, k in (res.get('log') or ())]
    repaired = (
        dict(res['args'])
        if (pre_changed or res.get('changed_any') or log) and isinstance(res.get('args'), dict)
        else dict(fn_args)
    )
    if isinstance(schema, dict) and (schema.get('properties') or {}):
        repaired, bounds_log = _apply_value_bounds(tool_name, repaired)
        log.extend(bounds_log)

    if log:
        for path, pattern in log:
            audit_log(
                'tool_input_repaired',
                tool=tool_name,
                model=model,
                path=path,
                pattern=pattern,
            )
        logger.info('[ToolRepair] %s: applied %d repair(s) %s', tool_name, len(log), log)
    return repaired, log


def parse_and_repair_tool_args(
    tool_name: str,
    args_raw: Any,
    *,
    model: str = '',
) -> tuple[dict[str, Any], RepairLog]:
    try:
        fn_args = (
            json.loads(args_raw) if isinstance(args_raw, str) else (args_raw or {})
        )
    except (json.JSONDecodeError, TypeError) as e:
        logger.warning('[ToolRepair] Bad JSON args for %s: %s', tool_name, e)
        return {}, []
    if not isinstance(fn_args, dict):
        return {}, []
    try:
        return validate_then_repair(tool_name, fn_args, model=model)
    except Exception as e:
        logger.warning(
            '[ToolRepair] repair pass failed for %s (passing through): %s',
            tool_name,
            e,
        )
        return fn_args, []


def edit_batch_path_gap(tool_name: str, fn_args: Any) -> str:
    if tool_name != 'edit_file' or not isinstance(fn_args, dict):
        return ''
    return str(
        _bridge.call(
            'tir_edit_batch_path_gap',
            {'tool_name': tool_name, 'fn_args': fn_args},
            sanitize=True,
            strict=False,
        )
    )


def edit_batch_operation_refusal(tool_name: str, fn_args: Any) -> str:
    if tool_name != 'edit_file' or not isinstance(fn_args, dict):
        return ''
    edits = fn_args.get('edits')
    if not isinstance(edits, list):
        return ''
    refusals: dict[str, list[int]] = {}
    for index, edit in enumerate(edits):
        if isinstance(edit, dict):
            refusal = retired_edit_operation_error(edit.get('operation'))
            if refusal:
                refusals.setdefault(refusal, []).append(index)
    return ' '.join(
        f'edits[{",".join(str(i) for i in indices)}]: {refusal}'
        for refusal, indices in refusals.items()
    )


def schema_hint(tool_name: str) -> str:
    schema = _schemas().get(tool_name)
    if not isinstance(schema, dict):
        return ''
    return str(
        _bridge.call(
            'tir_schema_hint',
            {'tool_name': str(tool_name), 'schema': schema},
            sanitize=True,
            strict=False,
        )
    )

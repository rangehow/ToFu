"""Cross-harness shape repair: parameter-KEY aliases and structural transforms (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tool_input_repair._schema import RepairLog, _array_item_schema
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)

# Built-in structural transforms execute in pure Rust (`tir_apply_structural_transform`);
# this registry holds any runtime/test-injected overrides keyed by tool name.
_STRUCTURAL_TRANSFORMS: dict[str, Any] = {}


def _resolve_spawn_role(tool_name: str, args: dict[str, Any]) -> str | None:
    if tool_name != 'spawn_agents':
        return None
    subagent_type = args.get('subagent_type')
    if isinstance(subagent_type, str) and subagent_type.strip():
        from lib.swarm.registry import resolve_spawnable_role
        return resolve_spawnable_role(subagent_type)
    return None


def _apply_item_param_aliases(
    tool_name: str, args: dict[str, Any],
) -> tuple[dict[str, Any], RepairLog]:
    item_schemas: dict[str, dict[str, str]] = {}
    if tool_name == 'edit_file':
        item = _array_item_schema(tool_name, 'edits')
        if item is not None:
            item_schemas['edits'] = item[0]
    if not item_schemas:
        return args, []
    out, log = _bridge.call(
        'tir_apply_item_param_aliases',
        {'tool_name': tool_name, 'args': args, 'item_schemas': item_schemas},
        sanitize=True,
        strict=False,
    )
    return (dict(out) if isinstance(out, dict) else args), [
        (str(p), str(k)) for p, k in (log or ())
    ]


def _apply_param_aliases(
    tool_name: str, args: dict[str, Any], expected: dict[str, str],
) -> tuple[dict[str, Any], RepairLog]:
    out, log = _bridge.call(
        'tir_apply_param_aliases',
        {'tool_name': tool_name, 'args': args, 'expected': dict(expected)},
        sanitize=True,
        strict=False,
    )
    return (dict(out) if isinstance(out, dict) else args), [
        (str(p), str(k)) for p, k in (log or ())
    ]


def _transform_multiedit_to_apply_diffs(
    args: dict[str, Any],
) -> tuple[dict[str, Any], bool]:
    out, changed = _bridge.call(
        'tir_transform_multiedit', {'args': args}, sanitize=True, strict=False
    )
    return (dict(out) if changed else args), bool(changed)


def _transform_askuserquestion_to_ask_human(
    args: dict[str, Any],
) -> tuple[dict[str, Any], bool]:
    out, changed = _bridge.call(
        'tir_transform_askuserquestion', {'args': args}, sanitize=True, strict=False
    )
    return (dict(out) if changed else args), bool(changed)


def _apply_structural_transform(
    tool_name: str, args: dict[str, Any],
) -> tuple[dict[str, Any], bool]:
    override = _STRUCTURAL_TRANSFORMS.get(tool_name)
    if override is not None:
        try:
            return override(args)
        except Exception as e:
            logger.warning(
                '[ToolRepair] structural transform for %s failed (passing through): %s',
                tool_name,
                e,
            )
            return args, False
    try:
        role = _resolve_spawn_role(tool_name, args)
        out, changed = _bridge.call(
            'tir_apply_structural_transform',
            {'tool_name': tool_name, 'args': args, 'resolved_spawnable_role': role},
            sanitize=True,
            strict=False,
        )
        return (dict(out) if isinstance(out, dict) else args), bool(changed)
    except Exception as e:
        logger.warning(
            '[ToolRepair] structural transform for %s failed (passing through): %s',
            tool_name,
            e,
        )
        return args, False

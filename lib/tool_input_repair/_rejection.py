"""Hallucinated-tool rejection circuit breaker, messages, and audit reporters (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib.log import audit_log, get_logger
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)

REJECTION_ESCALATE_THRESHOLD = 2
HALLUCINATION_ABORT_THRESHOLD = 4
_REJECTION_TOOL_LIST_CAP = 60

_REJECT_COUNTS: dict[tuple[str, str], int] = {}
_REJECT_COUNTS_MAX = 4096
_CONTRACT_REJECTIONS: dict[tuple[str, str, str, str], int] = {}


def record_rejection(conv_id: str, tool_name: str) -> int:
    if not tool_name:
        return 0
    key = (conv_id or '', tool_name)
    n = _REJECT_COUNTS.get(key, 0) + 1
    _REJECT_COUNTS[key] = n
    if len(_REJECT_COUNTS) > _REJECT_COUNTS_MAX:
        for _k in list(_REJECT_COUNTS.keys())[: _REJECT_COUNTS_MAX // 2]:
            _REJECT_COUNTS.pop(_k, None)
    return n


def clear_rejection(conv_id: str, tool_name: str) -> None:
    if tool_name:
        _REJECT_COUNTS.pop((conv_id or '', tool_name), None)


def _arguments_digest(tool_name: str, arguments: Any) -> str:
    return str(
        _bridge.call(
            'tir_arguments_digest',
            {'tool_name': str(tool_name or ''), 'arguments': arguments},
            sanitize=True,
            strict=False,
        )
    )


def record_contract_rejection(
    conv_id: str, tool_name: str, code: str, arguments: Any
) -> tuple[int, str]:
    digest = _arguments_digest(tool_name, arguments)
    key = (conv_id or '', str(tool_name or ''), str(code or ''), digest)
    n = _CONTRACT_REJECTIONS.get(key, 0) + 1
    _CONTRACT_REJECTIONS[key] = n
    if len(_CONTRACT_REJECTIONS) > _REJECT_COUNTS_MAX:
        for _k in list(_CONTRACT_REJECTIONS.keys())[: _REJECT_COUNTS_MAX // 2]:
            _CONTRACT_REJECTIONS.pop(_k, None)
    return n, digest


def build_repeat_notice(tool_name: str, code: str, *, next_action: str = '') -> str:
    return str(
        _bridge.call(
            'tir_build_repeat_notice',
            {
                'tool_name': str(tool_name),
                'code': str(code),
                'next_action': str(next_action or ''),
            },
        )
    )


def report_repeated_rejection(
    tool_name: str,
    code: str,
    *,
    path: str = '',
    digest: str = '',
    has_correction: bool = True,
    model: str = '',
    conv_id: str = '',
) -> None:
    audit_log(
        'tool_rejection_repeated',
        tool=tool_name,
        code=code,
        path=path,
        args_sha256=digest,
        diagnosis=('model_ignored_correction' if has_correction else 'contract_gap'),
        model=model,
        conv_id=conv_id,
    )


def build_rejection_message(
    descriptor: dict[str, Any],
    *,
    repeat_count: int = 1,
    known_tools: set[str] | None = None,
) -> str:
    return str(
        _bridge.call(
            'tir_build_rejection_message',
            {
                'descriptor': dict(descriptor),
                'repeat_count': int(repeat_count),
                'known_tools': list(known_tools) if known_tools else None,
            },
            sanitize=True,
            strict=False,
        )
    )


def report_hallucinated(name: str, descriptor: dict[str, Any], *, model: str = '') -> None:
    audit_log(
        'tool_hallucinated',
        tool=name,
        model=model,
        suggestions=descriptor.get('suggestions') or [],
    )


def report_tool_name_aliased(
    attempted: str, resolved: str, alias_kind: str, *, model: str = ''
) -> None:
    audit_log(
        'tool_name_aliased',
        attempted=attempted,
        resolved=resolved,
        kind=alias_kind,
        model=model,
    )


def report_invalid(tool_name: str, fn_args: Any, *, reason: str, model: str = '') -> None:
    audit_log(
        'tool_input_invalid',
        tool=tool_name,
        model=model,
        reason=reason,
        keys=list(fn_args.keys()) if isinstance(fn_args, dict) else None,
    )

"""Validated, request-local switches for context-efficiency policy (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call

DEFAULT_CONTEXT_EXPERIMENT_FLAGS = {
    'cache': {'gpt56BreakpointMode': 'explicit'},
    'tools': {
        'nativeExposure': 'routed',
        'programmaticCalling': 'on',
        'programmaticExposure': 'additive',
        'toolSearch': 'local',
        'executionScope': 'available',
        'schemaBudgetTokens': 0,
        'resultEnvelope': 'v2',
    },
    'responses': {
        'transport': 'sse',
        'reasoningMode': 'standard',
        'verbosity': 'medium',
        'imageDetail': 'auto',
        'promptProfile': 'auto',
    },
    'orchestration': {
        'multiAgent': 'full',
        'policy': 'v1',
    },
    'context': {'globalBudgetTokens': 0, 'programmaticInputs': False},
    'compaction': {'evidenceLedger': False, 'strategy': 'unified'},
}


def normalize_context_experiment_flags(
    request_config: Any,
    *,
    strict: bool = False,
) -> dict:
    """Return the complete experiment switch set for one request."""
    try:
        return dict(
            _rust_call(
                'exp_flags.normalize',
                {
                    'request_config': request_config if isinstance(request_config, dict) else {},
                    'strict': bool(strict),
                },
                sanitize=True,
                strict=False,
            )
        )
    except RustRpcError as exc:
        raise ValueError(exc.message) from None


def context_experiment_arm(request_config: Any) -> dict:
    """Flatten the normalized switches for compact telemetry/JSONL records."""
    return dict(
        _rust_call(
            'exp_flags.arm',
            {'request_config': request_config if isinstance(request_config, dict) else {}},
            sanitize=True,
            strict=False,
        )
    )


__all__ = [
    'DEFAULT_CONTEXT_EXPERIMENT_FLAGS',
    'context_experiment_arm',
    'normalize_context_experiment_flags',
]

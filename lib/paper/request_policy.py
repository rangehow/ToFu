"""Paper request-policy identity and cache-isolation decisions — Rust-backed single path."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.paper._rust_bridge import call as _rust_call


def _json_default_str(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Mapping):
        return {str(k): _json_default_str(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_json_default_str(v) for v in value]
    return str(value)


def _normalize_config(config: Any) -> Any:
    if not isinstance(config, Mapping):
        return None
    return _json_default_str(config)


def paper_runtime_policy_projection(config: Any) -> dict[str, Any]:
    """Return only explicitly supplied long-agent experiment policy fields."""
    if not isinstance(config, Mapping):
        return {}
    return _rust_call(
        'paper_runtime_policy_projection',
        {'config': _normalize_config(config)},
    )


def paper_runtime_policy_isolated(config: Any) -> bool:
    """Whether this request must bypass canonical result reads and writes."""
    if not isinstance(config, Mapping):
        return False
    return bool(_rust_call(
        'paper_runtime_policy_isolated',
        {'config': _normalize_config(config)},
    ))


def paper_execution_fingerprint(*, model: Any, config: Any) -> str:
    """Hash every output-affecting request value for exact in-flight dedup."""
    return _rust_call(
        'paper_execution_fingerprint',
        {
            'model': str(model or ''),
            'config': _normalize_config(config) if isinstance(config, Mapping) else {},
        },
    )


def paper_request_policy_telemetry(*, model: Any, config: Any) -> dict[str, Any]:
    """Return the bounded task/benchmark projection for one request policy."""
    return _rust_call(
        'paper_request_policy_telemetry',
        {
            'model': str(model or ''),
            'config': _normalize_config(config) if isinstance(config, Mapping) else None,
        },
    )


__all__ = [
    'paper_execution_fingerprint',
    'paper_request_policy_telemetry',
    'paper_runtime_policy_isolated',
    'paper_runtime_policy_projection',
]

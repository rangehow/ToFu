"""Conservative identity matching for external model-score datasets (pure-Rust backed)."""

from __future__ import annotations

from typing import Any, Mapping

from lib.error_envelope import _rust_bridge as _bridge


def normalize_name(value: Any) -> str:
    """Return a lowercase alphanumeric identity projection."""
    return str(_bridge.call(
        'mc_normalize_name',
        {'value': value if isinstance(value, str) else None},
    ))


def match_model(
    model: Mapping[str, Any],
    rows: list[dict[str, Any]],
) -> dict[str, Any] | None:
    """Match one canonical Model to one external row without guessing."""
    idx = _bridge.call(
        'mc_match_model_index',
        {
            'model': {
                'model_id': model.get('model_id'),
                'display_name': model.get('display_name'),
                'creator_id': model.get('creator_id'),
            },
            'rows': [
                {'_keys': row.get('_keys'), '_creator_keys': row.get('_creator_keys')}
                for row in rows
            ],
        },
        sanitize=True,
    )
    return rows[idx] if isinstance(idx, int) else None


__all__ = ['match_model', 'normalize_name']

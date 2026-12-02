"""Shared length-labelled text framing for model-only result projections (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge
from lib.tools.result_projection_json import dump_projection_json


def text_section(field: str, body: str) -> str:
    return str(_bridge.call('text_section', {'field': str(field), 'body': str(body)}))


def compact_text_field(value: dict, field: str, *, original: str | None = None) -> str:
    """Render one opaque string only when the complete view uses fewer bytes."""
    try:
        value_json = dump_projection_json(value)
    except (ValueError, TypeError, RecursionError, OverflowError):
        return original if original is not None else dump_projection_json(value)
    orig = original if original is not None else value_json
    out = str(
        _bridge.call(
            'compact_text_field',
            {
                'value_json': value_json,
                'field': str(field),
                'original': orig,
            },
        )
    )
    return orig if out == orig else out


def load_text_field(text: str, field: str) -> dict | None:
    """Read an exact framed view, never a clipped or ambiguous body."""
    if not isinstance(text, str):
        return None
    res = _bridge.call('load_text_field', {'text': text, 'field': str(field)})
    return dict(res) if isinstance(res, dict) else None

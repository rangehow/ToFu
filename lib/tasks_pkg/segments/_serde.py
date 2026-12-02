"""lib/tasks_pkg/segments/_serde.py — persistable ("thin") form + rehydration (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def segments_to_json(segments: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Return the persistable ("thin") form of the segment list."""
    if not segments or not isinstance(segments, (list, tuple)):
        return []
    return _rust_bridge.call('segments.to_json', {'segments': list(segments)}, sanitize=True)


def _segment_round_compatible(
    segment: dict[str, Any],
    round_entry: dict[str, Any],
) -> bool:
    """Whether two occurrence carriers can be the same assembled tool use."""
    return bool(
        _rust_bridge.call(
            'segments.round_compatible',
            {'segment': segment, 'round_entry': round_entry},
            sanitize=True,
        )
    )


def rehydrate_segments(
    thin_segments: list[dict[str, Any]],
    tool_rounds: list,
) -> list[dict[str, Any]]:
    """Re-attach the ``_round`` mirror to a thin (persisted) segment list."""
    if not isinstance(thin_segments, (list, tuple)):
        return []
    rounds_list = list(tool_rounds) if isinstance(tool_rounds, (list, tuple)) else []
    res = _rust_bridge.call(
        'segments.rehydrate',
        {'thin_segments': list(thin_segments), 'tool_rounds': rounds_list},
        sanitize=True,
    )
    unmatched = int(res.get('matched') or 0)
    if unmatched:
        logger.warning(
            '[segments] Left %d tool_use segment(s) thin because no '
            'identity-compatible durable round occurrence exists',
            unmatched,
        )
    out = list(res.get('segments') or [])
    remaining = list(rounds_list)
    for seg in out:
        if isinstance(seg, dict) and '_round' in seg:
            target = seg['_round']
            for idx, orig in enumerate(remaining):
                if isinstance(orig, dict) and orig == target:
                    seg['_round'] = remaining.pop(idx)
                    break
    return out

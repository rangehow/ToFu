"""Overfull-box records from a TeX compile log — Rust-backed single path."""
from __future__ import annotations

from lib.paper._rust_bridge import call as _rust_call

__all__ = ['overfull_boxes']


def overfull_boxes(log_text: str) -> list[dict]:
    """``[{box, amount_pt, where, lines, file, record}]`` in log order."""
    boxes = _rust_call('overfull_boxes', {'log_text': log_text})
    for box in boxes:
        if isinstance(box.get('lines'), list):
            box['lines'] = tuple(box['lines'])
    return boxes

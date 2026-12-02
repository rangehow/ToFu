"""lib/motion_video/_srt.py — SubRip (SRT) parsing utilities (single-path pure Rust)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['SrtEntry', 'parse_srt', 'parse_timestamp', 'format_timestamp',
           'total_span']


@dataclass
class SrtEntry:
    """One subtitle cue. Times are float seconds (millisecond precision)."""
    index: int
    start: float
    end: float
    text: str


def parse_timestamp(ts: str) -> float:
    """Parse ``HH:MM:SS,mmm`` (or ``.mmm``) to float seconds."""
    return float(_rust_call('motion_srt_parse_timestamp', {'ts': str(ts)}))


def format_timestamp(seconds: float) -> str:
    """Format float seconds as ``HH:MM:SS,mmm`` (round-half-up on ms)."""
    return str(_rust_call(
        'motion_srt_format_timestamp', {'seconds': float(seconds)}))


def parse_srt(text: str) -> list[SrtEntry]:
    """Parse SRT content into a list of :class:`SrtEntry`."""
    res = _rust_call('motion_srt_parse', {'text': str(text or '')})
    dropped = int(res.get('dropped') or 0)
    if dropped:
        logger.warning('[MotionVideo] parse_srt skipped %d malformed block(s)', dropped)
    return [
        SrtEntry(
            index=int(e['index']),
            start=float(e['start']),
            end=float(e['end']),
            text=str(e['text']),
        )
        for e in (res.get('entries') or [])
    ]


def total_span(entries: list[SrtEntry]) -> tuple[float, float]:
    """``(first_start, last_end)`` in seconds; ``(0.0, 0.0)`` when empty."""
    payload = [
        {'index': e.index, 'start': e.start, 'end': e.end, 'text': e.text}
        if isinstance(e, SrtEntry) else dict(e)
        for e in (entries or [])
    ]
    res = _rust_call('motion_srt_total_span', {'entries': payload})
    return (float(res[0]), float(res[1]))

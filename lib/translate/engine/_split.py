"""Sentence-completeness helpers for the translation engine."""

from lib.knowledge import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)

_SENTENCE_END_CHARS = frozenset(
    '。．.！!？?…～~：:；;、,，)）]】》」』”"\'`’*_>⟧')


def _ends_in_open_link(text: str) -> bool:
    """True when ``text`` ends inside an unclosed Markdown link/image."""
    return bool(_rust_bridge.call('translate_ends_in_open_link', {'text': text or ''}))


def _ends_midsentence(text: str) -> bool:
    """True when ``text`` does NOT end on a sentence terminator/closer."""
    return bool(_rust_bridge.call('translate_ends_midsentence', {'text': text or ''}))

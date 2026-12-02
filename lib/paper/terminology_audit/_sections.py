"""H2-section splitting + heading regexes + section-scoped suppressors — Rust-backed single path."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_H2_RE = re.compile(r'^##\s+(.*)$', re.MULTILINE)
_GLOSSARY_HDR_RE = re.compile(
    r'core\s+terminology|核心术语|术语表|glossary', re.IGNORECASE)
_CARD_HDR_RE = re.compile(r'paper\s+card|论文信息卡|信息卡', re.IGNORECASE)
_RELATED_HDR_RE = re.compile(
    r'research\s+landscape|related\s+work|研究全景|相关工作|研究图景', re.IGNORECASE)


def _is_inline_defined(term: str, body: str) -> bool:
    """True if ``body`` expands ``term`` inline, giving the reader its meaning."""
    return bool(_rust_call('is_inline_defined', {'term': term, 'body': body}))


def _only_in_related_work(term: str, sections) -> bool:
    """True if ``term`` occurs ONLY inside the Research-Landscape section."""
    pairs = [[header, body] for header, body in sections]
    return bool(_rust_call('only_in_related_work', {'term': term, 'sections': pairs}))


def _split_sections(report_text: str) -> list[tuple[str, str]]:
    """Split the report into ``(header, body)`` H2 sections in document order."""
    rows = _rust_call('terminology_split_sections', {'report_text': report_text})
    return [(header, body) for header, body in rows]

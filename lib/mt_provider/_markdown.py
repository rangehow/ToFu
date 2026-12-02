"""lib/mt_provider/_markdown.py — Markdown structure preservation via Rust."""

import re

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_CODE_BLOCK_RE = re.compile(r'(```[\w]*\n[\s\S]*?```)', re.MULTILINE)
_INLINE_CODE_RE = re.compile(r'(`[^`\n]+`)')
_MD_PREFIX_RE = re.compile(r'^(#{1,6}\s+|[-*+]\s+|\d+\.\s+|>\s*)', re.MULTILINE)
_MD_STRUCTURAL_LINE_RE = re.compile(
    r'^(\s*[-*_]{3,}\s*|\s*\|[-:\s|]+\|\s*|\s*)$')


def _extract_code_blocks(text):
    res = _tail_call('mt_provider.extract_code_blocks', {'text': text})
    return res['text'], res['blocks']


def _restore_code_blocks(text, blocks):
    return _tail_call('mt_provider.restore_code_blocks', {'text': text, 'blocks': blocks})


def _extract_md_structure(text):
    res = _tail_call('mt_provider.extract_md_structure', {'text': text})
    return res['text'], [tuple(p) for p in res['prefixes']]


def _restore_md_structure(text, prefixes):
    return _tail_call('mt_provider.restore_md_structure', {
        'text': text,
        'prefixes': [list(p) for p in prefixes],
    })

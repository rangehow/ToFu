"""<notranslate>/<nt> block extraction + re-attachment."""

import re

from lib.knowledge import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
_call = _rust_bridge.call

_NOTRANSLATE_RE = re.compile(r'<notranslate>(.*?)</notranslate>', re.DOTALL | re.IGNORECASE)
_NOTRANSLATE_ALIAS_RE = re.compile(r'<nt>(.*?)</nt>', re.DOTALL | re.IGNORECASE)
_NT_PLACEHOLDER_FMT = '⟦NT_{}⟧'
_NT_PLACEHOLDER_RE = re.compile(r'⟦NT_(\d+)⟧')
_NT_PLACEHOLDER_LOOSE_RE = re.compile(r'[⟦\[\(\{【〔《「『]\s*N\s*T\s*_\s*[\d０-９]+\s*[⟧\]\)\}】〕》」』]', re.IGNORECASE)


def _extract_notranslate_blocks(text):
    res = _call('translate_extract_notranslate_blocks', {'text': text})
    return res['text'], res['blocks']


def _has_translatable_text(text):
    return bool(_call('translate_has_translatable_text', {'text': str(text)})) if text else False


def _reattach_notranslate_blocks_partial(translated, blocks):
    if not blocks:
        return translated
    return _call('translate_reattach_notranslate_blocks_partial', {'translated': str(translated or ''), 'blocks': list(blocks)})


def _reattach_notranslate_blocks(translated, blocks):
    if not blocks:
        return translated
    res = _call('translate_reattach_notranslate_blocks', {'translated': str(translated or ''), 'blocks': list(blocks)})
    for msg in res['warnings']:
        logger.warning('%s', msg)
    return res['text']

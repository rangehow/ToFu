"""lib/mt_provider/_translate.py — Public MT translate entrypoints."""

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._config import _get_mt_config
from ._niutrans import _niutrans_translate

logger = get_logger(__name__)


def mt_translate(text, source='', target='zh'):
    cfg = _get_mt_config()
    prep = _tail_call('mt_provider.prepare_translate', {
        'text': text, 'source': source or '', 'target': target or 'zh', 'cfg': cfg,
    }, sanitize=True)
    if prep['short_circuit']:
        return prep['text']
    translated = _niutrans_translate(prep['clean_text'], source, target, cfg)
    return _tail_call('mt_provider.finalize_translate', {
        'translated': translated,
        'md_prefixes': prep['md_prefixes'],
        'code_blocks': prep['code_blocks'],
    })


def mt_translate_chunked(text, source='', target='zh', max_chunk=4500):
    chunks = _tail_call('mt_provider.split_chunks', {'text': text, 'max_chunk': max_chunk})
    if len(chunks) <= 1:
        return mt_translate(text, source, target)
    logger.info('[MT] Chunked translation: %d chars → %d chunks', len(text), len(chunks))
    translated_parts = []
    for i, chunk in enumerate(chunks):
        try:
            translated_parts.append(mt_translate(chunk, source, target))
        except Exception as e:
            logger.error('[MT] Chunk %d/%d failed: %s', i + 1, len(chunks), e)
            raise
    return '\n\n'.join(translated_parts)

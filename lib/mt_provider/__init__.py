"""lib/mt_provider — Machine Translation provider adapters backed by Rust."""

from lib.log import get_logger

from ._config import (
    _LANG_MAP,
    _NIUTRANS_MAX_CHARS,
    _REQUEST_TIMEOUT,
    _normalize_lang,
    _get_mt_config,
    is_mt_configured,
)
from ._markdown import (
    _CODE_BLOCK_RE,
    _INLINE_CODE_RE,
    _extract_code_blocks,
    _restore_code_blocks,
    _MD_PREFIX_RE,
    _MD_STRUCTURAL_LINE_RE,
    _extract_md_structure,
    _restore_md_structure,
)
from ._niutrans import (
    MtProviderError,
    _niutrans_translate,
    _niutrans_v1,
    _niutrans_v2,
)
from ._translate import mt_translate, mt_translate_chunked

logger = get_logger(__name__)

__all__ = [
    'mt_translate', 'mt_translate_chunked', 'is_mt_configured',
    'MtProviderError',
    '_get_mt_config', '_normalize_lang',
    '_LANG_MAP', '_NIUTRANS_MAX_CHARS', '_REQUEST_TIMEOUT',
    '_CODE_BLOCK_RE', '_INLINE_CODE_RE',
    '_extract_code_blocks', '_restore_code_blocks',
    '_MD_PREFIX_RE', '_MD_STRUCTURAL_LINE_RE',
    '_extract_md_structure', '_restore_md_structure',
    '_niutrans_translate', '_niutrans_v1', '_niutrans_v2',
]

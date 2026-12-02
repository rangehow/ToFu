"""lib/mt_provider/_config.py — MT provider config and language mapping."""

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_LANG_MAP = {
    '中文': 'zh', 'chinese': 'zh', 'simplified chinese': 'zh', '简体中文': 'zh',
    '繁体中文': 'cht', 'traditional chinese': 'cht',
    'english': 'en', '英文': 'en', '英语': 'en',
    '日文': 'ja', '日语': 'ja', 'japanese': 'ja',
    '韩文': 'ko', '韩语': 'ko', 'korean': 'ko',
    'french': 'fr', '法语': 'fr', '法文': 'fr',
    'german': 'de', '德语': 'de', '德文': 'de',
    'spanish': 'es', '西班牙语': 'es',
    'russian': 'ru', '俄语': 'ru', '俄文': 'ru',
    'portuguese': 'pt', '葡萄牙语': 'pt',
    'italian': 'it', '意大利语': 'it',
    'arabic': 'ar', '阿拉伯语': 'ar',
    'thai': 'th', '泰语': 'th',
    'vietnamese': 'vi', '越南语': 'vi',
    'auto': 'auto', '': 'auto',
}
_NIUTRANS_MAX_CHARS = 5000
_REQUEST_TIMEOUT = 30


def _normalize_lang(lang_name):
    return _tail_call('mt_provider.normalize_lang', {'lang': lang_name or ''})


def _get_mt_config():
    import lib as _lib
    cfg = getattr(_lib, 'MT_PROVIDER_CONFIG', None)
    return _tail_call('mt_provider.resolve_config', {
        'cfg': cfg if isinstance(cfg, dict) else None,
    }, sanitize=True)


def is_mt_configured():
    return bool(_tail_call('mt_provider.is_configured', {'cfg': _get_mt_config()}))

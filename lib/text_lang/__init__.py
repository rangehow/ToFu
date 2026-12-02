"""lib/text_lang — Lightweight text-language facade backed by Rust media_lang."""

from lib.text_lang._ratios import (  # noqa: F401
    CHINESE_RATIO_THRESHOLD,
    ENGLISH_RATIO_THRESHOLD,
    MIN_CHARS_FOR_DETECTION,
    STALE_TRANSLATION_FRAC,
    STALE_TRANSLATION_MIN_SOURCE_CHARS,
    DetectionResult,
    cjk_ratio,
    latin_ratio,
    is_predominantly_chinese,
    is_predominantly_english,
    is_stale_partial_translation,
    guess_language,
    _CJK_RE,
    _LATIN_RE,
    _WHITESPACE_RE,
)
from lib.text_lang._fasttext import (  # noqa: F401
    detect_script,
    reset_for_test,
    _fasttext_available,
    _get_ft_detector,
    _fasttext_result,
    _SCRIPT_RANGES,
    _SCRIPT_RES,
    _SCRIPT_FASTPATH_RATIO,
    _ft_lock,
)
from lib.text_lang._policy import (  # noqa: F401
    LANG_CONFIDENCE_THRESHOLD,
    LANG_HIGH_CONFIDENCE,
    LANG_SHORT_TEXT_CHARS,
    LANG_THIN_LATIN_MARGIN,
    detect_language_policy,
    stale_translation_policy,
)
from lib.text_lang._detect import (  # noqa: F401
    detect_language,
    _heuristic_result,
    _heuristic_en_is_unreliable,
    _needs_llm_correction,
    _run_llm_corrector,
)

__all__ = [
    'CHINESE_RATIO_THRESHOLD', 'ENGLISH_RATIO_THRESHOLD',
    'MIN_CHARS_FOR_DETECTION',
    'STALE_TRANSLATION_FRAC', 'STALE_TRANSLATION_MIN_SOURCE_CHARS',
    'LANG_CONFIDENCE_THRESHOLD', 'LANG_HIGH_CONFIDENCE',
    'LANG_SHORT_TEXT_CHARS', 'LANG_THIN_LATIN_MARGIN',
    'cjk_ratio', 'latin_ratio', 'is_predominantly_chinese',
    'is_predominantly_english',
    'is_stale_partial_translation', 'stale_translation_policy',
    'guess_language',
    'DetectionResult', 'detect_language', 'detect_script',
    'detect_language_policy', 'reset_for_test',
]

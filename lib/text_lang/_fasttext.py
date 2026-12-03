"""lib/text_lang/_fasttext.py — Tier-0 script fast-path and Tier-1 fastText cache."""

from __future__ import annotations

import os
import re
import threading
from typing import Optional

from lib.log import get_logger
from lib.text_lang._ratios import DetectionResult
from lib.text_lang._rust_bridge import call as _tail_call

logger = get_logger(__name__)

_SCRIPT_RANGES: tuple[tuple[str, str], ...] = (
    ('ja', r'\u3040-\u309f\u30a0-\u30ff'),
    ('ko', r'\uac00-\ud7a3\u1100-\u11ff'),
    ('zh', r'\u4e00-\u9fff\u3400-\u4dbf'),
    ('ar', r'\u0600-\u06ff\u0750-\u077f'),
    ('he', r'\u0590-\u05ff'),
    ('el', r'\u0370-\u03ff'),
    ('ru', r'\u0400-\u04ff'),
    ('th', r'\u0e00-\u0e7f'),
    ('hi', r'\u0900-\u097f'),
)
_SCRIPT_RES: tuple[tuple[str, "re.Pattern"], ...] = tuple(
    (code, re.compile(f'[{rng}]')) for code, rng in _SCRIPT_RANGES)
_SCRIPT_FASTPATH_RATIO = 0.50

_ft_lock = threading.Lock()
_ft_detect = None
_ft_backend: str = ''
_ft_detect_forced = None


def _fasttext_available() -> bool:
    return _get_ft_detector() is not None


def _get_ft_detector(force: bool = False):
    global _ft_detect, _ft_backend, _ft_detect_forced
    if force:
        with _ft_lock:
            if _ft_detect_forced is None:
                try:
                    from fast_langdetect import detect as _detect
                    _ft_detect_forced = _detect
                    logger.info('[LangDetect] fastText backend force-built')
                except Exception as e:
                    _ft_detect_forced = False
                    logger.warning('[LangDetect] forced fastText unavailable (%s)', e)
            return _ft_detect_forced or None
    desired = (os.environ.get('TOFU_LANGDETECT_BACKEND') or 'script').strip().lower()
    with _ft_lock:
        if _ft_detect is not None and _ft_backend == desired:
            return _ft_detect or None
        _ft_backend = desired
        if desired != 'fasttext':
            _ft_detect = False
            return None
        try:
            from fast_langdetect import detect as _detect
            _ft_detect = _detect
            logger.info('[LangDetect] fastText backend active (lid.176 lite)')
        except Exception as e:
            _ft_detect = False
            logger.warning('[LangDetect] fastText unavailable (%s)', e)
    return _ft_detect or None


def reset_for_test():
    global _ft_detect, _ft_backend, _ft_detect_forced
    with _ft_lock:
        _ft_detect = None
        _ft_backend = ''
        _ft_detect_forced = None


def _custom_scripts_payload():
    import lib.text_lang as _pkg
    if _pkg._SCRIPT_RES is _SCRIPT_RES:
        return None
    return [{'code': c, 'pattern': p.pattern} for c, p in _pkg._SCRIPT_RES]


def detect_script(text: str) -> Optional[str]:
    payload: dict = {'text': text if isinstance(text, str) else None}
    custom = _custom_scripts_payload()
    if custom is not None:
        payload['custom_scripts'] = custom
    return _tail_call('text_lang.detect_script', payload)


def _fasttext_result(text: str) -> Optional[DetectionResult]:
    detect = _get_ft_detector()
    if detect is None:
        return None
    sample = _tail_call('text_lang.prepare_fasttext_sample', {
        'text': text if isinstance(text, str) else '',
    })
    if not sample:
        return None
    try:
        cands = detect(sample, model='lite', k=2)
    except Exception as e:
        logger.warning('[LangDetect] fastText detect failed: %s', e)
        return None
    parsed = _tail_call('text_lang.parse_fasttext_candidates', {'candidates': cands or []})
    if parsed is None:
        return None
    return DetectionResult(parsed['code'], float(parsed['confidence']), parsed['source'])

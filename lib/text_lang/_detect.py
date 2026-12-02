"""lib/text_lang/_detect.py — cascade detector (Tiers 0→2 orchestration)."""

from __future__ import annotations

from typing import Optional

from lib.log import get_logger
from lib.text_lang._fasttext import _custom_scripts_payload
from lib.text_lang._policy import LANG_CONFIDENCE_THRESHOLD
from lib.text_lang._ratios import DetectionResult
from lib.text_lang._rust_bridge import call as _tail_call

logger = get_logger(__name__)


def _heuristic_result(text: str) -> DetectionResult:
    r = _tail_call('text_lang.heuristic_result', {
        'text': text if isinstance(text, str) else None,
    })
    return DetectionResult(r['code'], float(r['confidence']), r['source'])


def _heuristic_en_is_unreliable(text: str) -> bool:
    return bool(_tail_call('text_lang.heuristic_en_is_unreliable', {
        'text': text if isinstance(text, str) else None,
    }))


def _needs_llm_correction(res: DetectionResult, text: str,
                          candidates: Optional[list] = None) -> bool:
    payload: dict = {
        'code': res.code,
        'confidence': float(res.confidence),
        'source': res.source,
        'text': text if isinstance(text, str) else '',
        'candidates': candidates,
    }
    custom = _custom_scripts_payload()
    if custom is not None:
        payload['custom_scripts'] = custom
    return bool(_tail_call('text_lang.needs_llm_correction', payload))


def detect_language(text: str, *, allow_llm: bool = False,
                    llm_corrector=None,
                    force_fasttext: bool = False) -> DetectionResult:
    import lib.text_lang as _pkg

    tier0_payload: dict = {'text': text if isinstance(text, str) else None}
    custom = _custom_scripts_payload()
    if custom is not None:
        tier0_payload['custom_scripts'] = custom
    t0 = _tail_call('text_lang.cascade_tier0', tier0_payload)
    if t0['resolved']:
        r = t0['result']
        return DetectionResult(r['code'], float(r['confidence']), r['source'])

    detector = _pkg._get_ft_detector(force=True) if force_fasttext else _pkg._get_ft_detector()
    if detector is None:
        nf = _tail_call('text_lang.cascade_no_fasttext', {
            'text': text, 'allow_llm': bool(allow_llm),
            'has_corrector': llm_corrector is not None,
        })
        r = nf['result']
        res = DetectionResult(r['code'], float(r['confidence']), r['source'])
        if nf['should_escalate']:
            corrected = _run_llm_corrector(llm_corrector, text, res)
            if corrected and corrected != res.code:
                return DetectionResult(corrected, LANG_CONFIDENCE_THRESHOLD, 'llm')
        return res

    sample = t0.get('sample', '')
    cands = []
    if sample:
        try:
            cands = detector(sample, model='lite', k=2) or []
        except Exception as e:
            logger.warning('[LangDetect] fastText detect failed: %s', e)
    parsed = _tail_call('text_lang.parse_fasttext_candidates', {'candidates': cands})
    if parsed is None:
        return _heuristic_result(text)
    res = DetectionResult(parsed['code'], float(parsed['confidence']), parsed['source'])
    if allow_llm and llm_corrector is not None and _pkg._needs_llm_correction(res, text, cands):
        corrected = _run_llm_corrector(llm_corrector, text, res)
        if corrected:
            return DetectionResult(corrected, LANG_CONFIDENCE_THRESHOLD, 'llm')
    return res


def _run_llm_corrector(llm_corrector, text: str,
                       tier1: DetectionResult) -> Optional[str]:
    try:
        code = llm_corrector(text, tier1)
    except Exception as e:
        logger.warning('[LangDetect] LLM corrector failed: %s', e)
        return None
    if not code or not isinstance(code, str):
        return None
    return code.strip().lower() or None

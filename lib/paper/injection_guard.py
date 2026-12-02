"""Prompt-injection hardening for paper text fed into Review/Report Mode — Rust-backed single path."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_CONST_NAMES = (
    '_INVISIBLE_CHARS',
    '_CONTROL_OR_FORMAT_TO_SPACE_RANGES',
    '_CONTROL_OR_FORMAT_TO_SPACE',
    '_FENCE_OPEN',
    '_FENCE_CLOSE',
    '_MAX_FINDINGS',
)


def _load_constants() -> dict:
    raw = _rust_call('injection_guard_constants', {})
    ranges = tuple((int(a), int(b)) for a, b in raw['control_or_format_ranges'])
    mapping = {
        codepoint: 0x20
        for first, last in ranges
        for codepoint in range(first, last + 1)
    }
    return {
        '_INVISIBLE_CHARS': str(raw['invisible_chars']),
        '_CONTROL_OR_FORMAT_TO_SPACE_RANGES': ranges,
        '_CONTROL_OR_FORMAT_TO_SPACE': mapping,
        '_FENCE_OPEN': str(raw['fence_open']),
        '_FENCE_CLOSE': str(raw['fence_close']),
        '_MAX_FINDINGS': int(raw['max_findings']),
    }


def __getattr__(name: str):
    if name in _CONST_NAMES:
        loaded = _load_constants()
        globals().update(loaded)
        return loaded[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def sanitize_paper_text(text: str) -> tuple[str, list[str]]:
    """Neutralize mechanical prompt-injection vectors in untrusted paper text."""
    if not text:
        return text, []
    res = _rust_call('sanitize_paper_text', {'text': text})
    clean = res['text']
    findings = list(res['findings'])
    if findings:
        logger.warning('[Paper:InjectionGuard] Neutralized %d injection vector(s): %s',
                       len(findings), ', '.join(findings))
    return clean, findings


def wrap_untrusted(text: str) -> str:
    """Fence paper text in an explicit untrusted-data block."""
    return _rust_call('wrap_untrusted', {'text': text})


def injection_notice(ui_lang: str, findings: list[str] | None = None) -> str:
    """A hardening clause for the reviewer instructions."""
    return _rust_call(
        'injection_notice',
        {'ui_lang': ui_lang, 'findings': list(findings or [])},
    )

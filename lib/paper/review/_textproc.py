"""Review Mode — deterministic text-cleaning pipeline (Rust-backed)."""

from lib.paper._rust_bridge import call as _rust_call

_SCORECARD_SEPARATOR_EN = '--- FOR THE REVIEW FORM (do not paste into the review text) ---'
_SCORECARD_SEPARATOR_ZH = '--- 供评审表单填写（请勿粘贴进评审正文） ---'
_REBUTTAL_DECISION_MARKER = '<<<SCORE DECISION>>>'


def smarten_quotes(text: str) -> str:
    """Educate straight quotes to smart quotes, preserving math/code/URLs."""
    return _rust_call('smarten_quotes', {'text': str(text or '')})


def strip_slop_dashes(text: str) -> str:
    """Rewrite LLM-slop dashes (em-dash / separator en-dash) to commas."""
    return _rust_call('strip_slop_dashes', {'text': str(text or '')})


def _strip_md_tables(text: str) -> str:
    return _rust_call('strip_md_tables', {'text': str(text or '')})


_DEFAULT_STRIP_MD_TABLES = _strip_md_tables


def _collapse_dangling_emphasis(text: str) -> str:
    return _rust_call('collapse_dangling_emphasis', {'text': str(text or '')})


def _split_scorecard(text: str):
    res = _rust_call('split_scorecard', {'text': str(text or '')})
    return res['body'], res['scorecard']


def scorecard_separator(ui_lang: str) -> str:
    """The literal, non-submittable separator that precedes the scorecard."""
    return _rust_call('scorecard_separator', {'ui_lang': str(ui_lang or 'en')})


def finalize_review_body(text: str, ui_lang: str) -> str:
    """Make a review body directly submittable to a venue's review box."""
    if not text:
        return text or ''
    if _strip_md_tables is _DEFAULT_STRIP_MD_TABLES:
        return _rust_call('finalize_review_body', {'text': str(text), 'ui_lang': str(ui_lang or 'en')})
    # Support negative-control monkeypatching of `_strip_md_tables` while keeping Rust for all other steps.
    sep = scorecard_separator(ui_lang)
    existing_body, _, existing_footer = text.partition(sep)
    target = existing_body if existing_footer else text
    body, scorecard = _split_scorecard(target)
    body = _collapse_dangling_emphasis(_strip_md_tables(body)).rstrip()
    scorecard = scorecard.strip()
    if existing_footer:
        footer = (scorecard + '\n\n' if scorecard else '') + existing_footer.strip()
        return f'{body}\n\n{sep}\n\n{footer.strip()}\n'
    if not scorecard:
        return f'{body}\n' if body != target.rstrip() else text
    return f'{body}\n\n{sep}\n\n{scorecard}\n'


def rebuttal_decision_marker() -> str:
    """The literal sentinel that precedes the structured score decision."""
    return _REBUTTAL_DECISION_MARKER


def parse_rebuttal_decision(text: str) -> dict:
    """Parse the structured score decision from a finished rebuttal body."""
    return _rust_call('parse_rebuttal_decision', {'text': str(text or '')})


def finalize_rebuttal_body(text: str, ui_lang: str) -> str:
    """Make a rebuttal reply pasteable + relocate the score decision block."""
    return _rust_call('finalize_rebuttal_body', {'text': str(text or ''), 'ui_lang': str(ui_lang or 'en')})

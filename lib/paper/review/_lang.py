"""Review Mode — venue registry + composite-key language helpers (Rust-backed)."""

from lib.paper._rust_bridge import call as _rust_call

REVIEW_LANG_PREFIX = 'review'
REBUTTAL_LANG_PREFIX = 'rebuttal'
DEFAULT_VENUE = 'generic'


def _venues_override():
    return globals().get('REVIEW_VENUES')


def __getattr__(name: str):
    if name == 'REVIEW_VENUES':
        venues = _rust_call('review_venues')
        globals()['REVIEW_VENUES'] = venues
        return venues
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def is_review_lang(lang_key: str) -> bool:
    """True when ``lang_key`` is a Review-Mode composite key (``review:…``)."""
    return bool(_rust_call('is_review_lang', {'lang_key': str(lang_key or '')}))


def is_rebuttal_lang(lang_key: str) -> bool:
    """True when ``lang_key`` is an author-rebuttal composite key (``rebuttal:…``)."""
    return bool(_rust_call('is_rebuttal_lang', {'lang_key': str(lang_key or '')}))


def is_review_family(lang_key: str) -> bool:
    """True for both Review Mode and its rebuttal follow-up."""
    return bool(_rust_call('is_review_family', {'lang_key': str(lang_key or '')}))


def parse_report_lang(lang_key: str) -> dict:
    """Decode a report ``lang`` cache key into its components."""
    payload = {'lang_key': str(lang_key or '')}
    ov = _venues_override()
    if isinstance(ov, dict):
        payload['venues'] = ov
    return _rust_call('parse_report_lang', payload)


def make_review_lang(venue: str, ui_lang: str) -> str:
    """Build the composite cache key for a (venue, ui_lang) review."""
    payload = {'venue': str(venue or ''), 'ui_lang': str(ui_lang or '')}
    ov = _venues_override()
    if isinstance(ov, dict):
        payload['venues'] = ov
    return _rust_call('make_review_lang', payload)


def make_rebuttal_lang(venue: str, ui_lang: str) -> str:
    """Build the sibling composite cache key for a (venue, ui_lang) rebuttal."""
    payload = {'venue': str(venue or ''), 'ui_lang': str(ui_lang or '')}
    ov = _venues_override()
    if isinstance(ov, dict):
        payload['venues'] = ov
    return _rust_call('make_rebuttal_lang', payload)


def list_venues() -> list[dict]:
    """Public, frontend-friendly venue list: [{key, name}], registry order."""
    payload = {}
    ov = _venues_override()
    if isinstance(ov, dict):
        payload['venues'] = ov
    return _rust_call('list_venues', payload)

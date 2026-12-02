"""Review Mode — venue-aware prompt builders (Rust-backed)."""

from lib.paper._rust_bridge import call as _rust_call
from lib.paper.review import _lang as _review_lang

REBUTTAL_DECISION_MARKER = '<<<SCORE DECISION>>>'

_RAW_PLACEHOLDER_VENUES = {
    '__raw__': {
        'name': '__raw__',
        'label_en': '{venue_label}',
        'label_zh': '{venue_label}',
        'scorecard_en': '{venue_scorecard}',
        'scorecard_zh': '{venue_scorecard}',
    },
}
_LOADED_DEFAULTS: dict[str, str] = {}


def __getattr__(name: str):
    if name in ('_REVIEW_PROMPT_EN', '_REVIEW_PROMPT_ZH'):
        lang = 'zh' if name.endswith('_ZH') else 'en'
        tpl = _rust_call('build_review_prompt', {
            'venue': '__raw__', 'ui_lang': lang, 'venues': _RAW_PLACEHOLDER_VENUES,
        })
        _LOADED_DEFAULTS[name] = tpl
        globals()[name] = tpl
        return tpl
    if name in ('_REBUTTAL_PROMPT_EN', '_REBUTTAL_PROMPT_ZH'):
        lang = 'zh' if name.endswith('_ZH') else 'en'
        tpl = _rust_call('build_rebuttal_prompt', {
            'venue': '__raw__', 'ui_lang': lang, 'venues': _RAW_PLACEHOLDER_VENUES,
        }).replace(REBUTTAL_DECISION_MARKER, '{decision_marker}')
        _LOADED_DEFAULTS[name] = tpl
        globals()[name] = tpl
        return tpl
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _venues_payload(venue: str, ui_lang: str) -> dict:
    payload = {'venue': str(venue or ''), 'ui_lang': str(ui_lang or 'en')}
    ov = _review_lang._venues_override()
    if isinstance(ov, dict):
        payload['venues'] = ov
    return payload


def build_review_prompt(venue: str, ui_lang: str) -> str:
    """Return the full review prompt template (with a ``{paper_text}`` slot)."""
    key = '_REVIEW_PROMPT_ZH' if ui_lang == 'zh' else '_REVIEW_PROMPT_EN'
    if key in globals() and globals()[key] != _LOADED_DEFAULTS.get(key):
        venues = _review_lang._venues_override() or _rust_call('review_venues')
        v = (venue or _review_lang.DEFAULT_VENUE).lower()
        spec = venues.get(v) or venues[_review_lang.DEFAULT_VENUE]
        label = spec['label_zh'] if ui_lang == 'zh' else spec['label_en']
        scorecard = spec['scorecard_zh'] if ui_lang == 'zh' else spec['scorecard_en']
        return globals()[key].replace('{venue_label}', label).replace('{venue_scorecard}', scorecard)
    return _rust_call('build_review_prompt', _venues_payload(venue, ui_lang))


def build_review_tool_instruction(ui_lang: str) -> str:
    """System message: how the reviewer should use web_search / fetch_url."""
    return _rust_call('build_review_tool_instruction', {'ui_lang': str(ui_lang or 'en')})


def build_rebuttal_prompt(venue: str, ui_lang: str) -> str:
    """Return the rebuttal follow-up prompt template."""
    key = '_REBUTTAL_PROMPT_ZH' if ui_lang == 'zh' else '_REBUTTAL_PROMPT_EN'
    if key in globals() and globals()[key] != _LOADED_DEFAULTS.get(key):
        venues = _review_lang._venues_override() or _rust_call('review_venues')
        v = (venue or _review_lang.DEFAULT_VENUE).lower()
        spec = venues.get(v) or venues[_review_lang.DEFAULT_VENUE]
        label = spec['label_zh'] if ui_lang == 'zh' else spec['label_en']
        return globals()[key].replace('{venue_label}', label).replace('{decision_marker}', REBUTTAL_DECISION_MARKER)
    return _rust_call('build_rebuttal_prompt', _venues_payload(venue, ui_lang))


def build_rebuttal_tool_instruction(ui_lang: str) -> str:
    """System message for the rebuttal pass: verify the authors' claims."""
    return _rust_call('build_rebuttal_tool_instruction', {'ui_lang': str(ui_lang or 'en')})

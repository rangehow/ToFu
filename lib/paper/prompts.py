"""Paper-report system prompts (EN + ZH) — Rust-backed single path."""

from lib.paper._rust_bridge import call as _rust_call

_PROMPT_TEMPLATES = {
    '_REPORT_PROMPT_EN': 'en',
    '_REPORT_PROMPT_ZH': 'zh',
}


def __getattr__(name: str):
    if name in _PROMPT_TEMPLATES:
        val = _rust_call('report_prompt_template', {'lang': _PROMPT_TEMPLATES[name]})
        globals()[name] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def date_anchor_clause(ui_lang: str) -> str:
    """Return a system-message clause stating TODAY's UTC date."""
    return _rust_call('date_anchor_clause', {'ui_lang': ui_lang})


def length_continuation_prompt(ui_lang: str) -> str:
    """User turn that resumes an answer cut off by the model's output-token cap."""
    return _rust_call('length_continuation_prompt', {'ui_lang': ui_lang})

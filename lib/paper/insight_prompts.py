"""Insight-pass prompts (EN + ZH) + the rubric-critic prompt — Rust-backed single path."""

from lib.paper._rust_bridge import call as _rust_call

RUBRIC_AXES = (
    'thesis_strength',
    'novelty_of_idea',
    'defensible_grounded_opinion',
    'transfer_concreteness',
)


def __getattr__(name: str):
    if name == '_INSIGHT_SYSTEM_EN':
        val = _rust_call('insight_system_prompt', {'ui_lang': 'en'})
        globals()[name] = val
        return val
    if name == '_INSIGHT_SYSTEM_ZH':
        val = _rust_call('insight_system_prompt', {'ui_lang': 'zh'})
        globals()[name] = val
        return val
    if name == '_RUBRIC_PROMPT':
        val = _rust_call('rubric_prompt', {'report_md': '{report}'})
        globals()[name] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def insight_system_prompt(ui_lang: str) -> str:
    """Return the insight-pass system prompt for the given UI language."""
    return _rust_call('insight_system_prompt', {'ui_lang': ui_lang})


def rubric_prompt(report_md: str) -> str:
    """Return the rubric-critic user prompt for a given report body."""
    return _rust_call('rubric_prompt', {'report_md': report_md or ''})

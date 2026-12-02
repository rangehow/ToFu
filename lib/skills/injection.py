"""Deterministic, token-bounded index of installed skill packages (Rust-backed)."""

from __future__ import annotations

from lib.knowledge import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['build_skills_index']
_DEFAULT_INDEX_TOKEN_BUDGET = 1200


def _count_tokens(text: str, model: str) -> int:
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(text, model=model or '')))
    except Exception as exc:
        logger.debug('[Skills] index token counter fallback: %s', exc)
        return max(1, (len(text) + 3) // 4) if text else 0


def _render_index(skills: list[dict], *, description_chars: int,
                  hidden_count: int, omitted_count: int) -> str:
    return str(_rb.call('skills_injection_render', {
        'skills': skills, 'description_chars': description_chars,
        'hidden_count': hidden_count, 'omitted_count': omitted_count}, sanitize=True))


def build_skills_index(project_path: str | None = None, extra_paths: list[str] | None = None,
                       *, owner_user_id: int | None = None, model: str = '',
                       max_tokens: int = _DEFAULT_INDEX_TOKEN_BUDGET) -> str:
    from lib.skills.registry import list_skills
    try:
        skills = list_skills(project_path, extra_paths=extra_paths, owner_user_id=owner_user_id)
    except Exception as exc:
        logger.warning('[Skills] index build failed: %s', exc)
        return ''
    prep = _rb.call('skills_injection_prepare', {'skills': skills, 'max_tokens': max_tokens}, sanitize=True)
    visible, hidden, budget = prep['visible'], prep['hidden'], prep['budget']
    if not visible:
        return ''
    low, high, included = 0, len(visible), 0
    while low <= high:
        mid = (low + high) // 2
        cand = _render_index(visible[:mid], description_chars=0,
                             hidden_count=hidden, omitted_count=len(visible) - mid)
        if _count_tokens(cand, model) <= budget:
            included, low = mid, mid + 1
        else:
            high = mid - 1
    if included == 0:
        return prep['compact'] if _count_tokens(prep['compact'], model) <= budget else ''
    selected, omitted = visible[:included], len(visible) - included
    low, high, desc_chars = 0, prep['desc_cap'], 0
    while low <= high:
        mid = (low + high) // 2
        cand = _render_index(selected, description_chars=mid,
                             hidden_count=hidden, omitted_count=omitted)
        if _count_tokens(cand, model) <= budget:
            desc_chars, low = mid, mid + 1
        else:
            high = mid - 1
    return _render_index(selected, description_chars=desc_chars,
                         hidden_count=hidden, omitted_count=omitted)

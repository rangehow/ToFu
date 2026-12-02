"""Pure OpenAI wire projections backed by `tofu-core-utils`."""

from __future__ import annotations

from lib.error_envelope import _rust_bridge as _bridge


def openai_finish_reason(raw_finish: str, *, aborted: bool = False) -> str:
    """Map one validated Tofu reason to OpenAI's closed finish enum."""
    return _bridge.call('cmp_openai_finish_reason', {'raw_finish': raw_finish, 'aborted': bool(aborted)})


def project_completion_usage(usage: dict) -> dict:
    """Preserve provider counters without exporting private dispatch metadata."""
    return _bridge.call('cmp_project_completion_usage', {'usage': usage}, strict=False)


def openai_completion_chunk(
    completion_id: str, model: str, *, created: int,
    delta: dict | None = None, finish_reason: str | None = None,
) -> dict:
    """Build one fresh wire value; callers own content, clocks and settlement."""
    return _bridge.call('cmp_openai_completion_chunk', {
        'completion_id': completion_id, 'model': model, 'created': created,
        'delta': delta, 'finish_reason': finish_reason,
    }, strict=False)

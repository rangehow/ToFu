"""Static-prompt assembler + user-context reminder builder (single-path Rust)."""
from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.tasks_pkg.compaction._constants import (
    MICRO_HOT_TAIL,
    MICRO_HOT_TAIL_TOKENS,
)
from lib.tasks_pkg.system_prompt_base._environment import (
    section_current_date,
    section_environment,
)

logger = get_logger(__name__)

_CONSTANTS = _rust_call('system_prompt.constants', {})
BLOCK_META: dict[str, dict] = dict(_CONSTANTS['block_meta'])


def resolve_static_prompt_profile(model: str, profile: str = 'auto') -> str:
    from lib.model_info._openai_gpt56 import is_official_gpt56_model
    return _rust_call('system_prompt.resolve_profile', {
        'profile': str(profile or 'auto'),
        'is_official_gpt56': bool(is_official_gpt56_model(model)),
    })


def build_static_blocks(
    *,
    cwd: str,
    is_git: bool,
    model: str,
    extra_roots: list[str] | None = None,
    has_real_tools: bool = True,
    is_code_context: bool = True,
    include_date: bool = True,
    include_environment: bool = True,
    tool_names: set[str] | None = None,
    tool_search_available: bool = False,
    profile: str = 'full',
) -> list[dict]:
    env_text = (
        section_environment(
            cwd=cwd,
            is_git=is_git,
            model=model,
            extra_roots=extra_roots,
            has_real_tools=has_real_tools,
        )
        if include_environment else None
    )
    date_text = section_current_date() if include_date else None
    return _rust_call('system_prompt.build_static_blocks', {
        'cwd': cwd or '',
        'is_git': bool(is_git),
        'extra_roots': list(extra_roots) if extra_roots else [],
        'has_real_tools': bool(has_real_tools),
        'is_code_context': bool(is_code_context),
        'include_date': bool(include_date),
        'include_environment': bool(include_environment),
        'tool_names': sorted(tool_names) if tool_names is not None else None,
        'tool_search_available': bool(tool_search_available),
        'profile': str(profile or 'full'),
        'micro_hot_tail': int(MICRO_HOT_TAIL),
        'micro_hot_tail_tokens': int(MICRO_HOT_TAIL_TOKENS),
        'environment_text': env_text,
        'current_date_text': date_text,
    })


def build_static_prompt(
    *,
    cwd: str,
    is_git: bool,
    model: str,
    extra_roots: list[str] | None = None,
    has_real_tools: bool = True,
    is_code_context: bool = True,
    include_date: bool = True,
    include_environment: bool = True,
    tool_names: set[str] | None = None,
    tool_search_available: bool = False,
    disabled_blocks: set[str] | None = None,
    profile: str = 'auto',
) -> str:
    normalized_profile = resolve_static_prompt_profile(model, profile)
    disabled = disabled_blocks or set()
    blocks = build_static_blocks(
        cwd=cwd,
        is_git=is_git,
        model=model,
        extra_roots=extra_roots,
        has_real_tools=has_real_tools,
        is_code_context=is_code_context,
        include_date=include_date,
        include_environment=include_environment,
        tool_names=tool_names,
        tool_search_available=tool_search_available,
        profile=normalized_profile,
    )
    return '\n\n'.join(b['text'] for b in blocks if b['id'] not in disabled)


def build_user_context_reminder(
    project_context_md: str | None,
    current_date: str | None = None,
) -> str | None:
    return _rust_call('system_prompt.build_user_context_reminder', {
        'project_context_md': project_context_md,
        'current_date': current_date,
    })

"""Built-in prose sections (single-path Rust delegation to `tofu-tasks-core`)."""
from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.tasks_pkg.compaction._constants import (
    MICRO_HOT_TAIL,
    MICRO_HOT_TAIL_TOKENS,
)

logger = get_logger(__name__)

_CONSTANTS = _rust_call('system_prompt.constants', {})
_TOOL_DISCOVERY_GUIDANCE: str = _CONSTANTS['tool_discovery_guidance']
_TOOL_DISCOVERY_GUIDANCE_FULL: str = _CONSTANTS['tool_discovery_guidance_full']
_DOING_TASKS_GENERAL: list[str] = list(_CONSTANTS['doing_tasks_general'])
_DOING_TASKS_CODE_ONLY: list[str] = list(_CONSTANTS['doing_tasks_code_only'])
_ACTIONS_PRINCIPLE: str = _CONSTANTS['actions_principle']
_ACTIONS_EXAMPLES_CODE: str = _CONSTANTS['actions_examples_code']
_ACTIONS_EXAMPLES_GENERIC: str = _CONSTANTS['actions_examples_generic']
_ACTIONS_OBSTACLE: str = _CONSTANTS['actions_obstacle']


def _with_heading(heading: str, items: list) -> str:
    return _rust_call('system_prompt.with_heading', {'heading': heading, 'items': items})


def section_intro(is_code_context: bool = True) -> str:
    return _rust_call('system_prompt.section_intro', {'is_code_context': bool(is_code_context)})


def section_gpt56_lean(
    is_code_context: bool = True,
    tool_names: set[str] | None = None,
    web_tools: bool = False,
    tool_search_available: bool = False,
    omit_sections: frozenset[str] = frozenset(),
) -> str:
    return _rust_call('system_prompt.section_gpt56_lean', {
        'is_code_context': bool(is_code_context),
        'tool_names': sorted(tool_names) if tool_names is not None else None,
        'web_tools': bool(web_tools),
        'tool_search_available': bool(tool_search_available),
        'omit_sections': sorted(str(value) for value in omit_sections),
    })


def section_system() -> str:
    return _rust_call('system_prompt.section_system', {})


def section_doing_tasks(is_code_context: bool = True) -> str:
    return _rust_call(
        'system_prompt.section_doing_tasks',
        {'is_code_context': bool(is_code_context)},
    )


def section_actions(is_code_context: bool = True) -> str:
    return _rust_call(
        'system_prompt.section_actions',
        {'is_code_context': bool(is_code_context)},
    )


def section_using_tools(
    tool_names: set[str] | None = None,
    *,
    tool_search_available: bool = False,
) -> str:
    return _rust_call('system_prompt.section_using_tools', {
        'tool_names': sorted(tool_names) if tool_names is not None else None,
        'tool_search_available': bool(tool_search_available),
    })


def section_tone_and_style(
    is_code_context: bool = True,
    web_tools: bool = False,
) -> str:
    return _rust_call('system_prompt.section_tone_and_style', {
        'is_code_context': bool(is_code_context),
        'web_tools': bool(web_tools),
    })


def section_output_efficiency() -> str:
    return _rust_call('system_prompt.section_output_efficiency', {})


def section_system_reminders() -> str:
    return _rust_call('system_prompt.section_system_reminders', {})


def section_function_result_clearing() -> str:
    return _rust_call('system_prompt.section_function_result_clearing', {
        'micro_hot_tail': int(MICRO_HOT_TAIL),
        'micro_hot_tail_tokens': int(MICRO_HOT_TAIL_TOKENS),
    })


def section_summarize_tool_results() -> str:
    return _rust_call('system_prompt.section_summarize_tool_results', {})

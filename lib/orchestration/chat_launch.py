"""Build the immutable launch specification for Flow-backed chat runs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from lib.goal_runs.contract import GOAL_WORKER_CONTEXT_POLICY
from lib.log import get_logger
from lib.orchestration._chat_projection import chat_projection_for_flow
from lib.orchestration._execution_projection import initial_phase_for_flow
from lib.orchestration._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True)
class OrchestrationChatHistoryPorts:
    format_messages: Callable

    @classmethod
    def defaults(cls) -> 'OrchestrationChatHistoryPorts':
        from lib.tasks_pkg.compaction._layer2._prompt import _format_messages_for_summary
        return cls(format_messages=_format_messages_for_summary)


@dataclass(frozen=True)
class OrchestrationChatToolAssemblyPorts:
    resolve_model_config: Callable
    assemble_tools: Callable

    @classmethod
    def defaults(cls) -> 'OrchestrationChatToolAssemblyPorts':
        from lib.tasks_pkg.model_config import _assemble_tool_list, _resolve_model_config
        return cls(resolve_model_config=_resolve_model_config, assemble_tools=_assemble_tool_list)


def extract_user_request(task: dict) -> str:
    return _rust_call('chat.extract_user_request', {'messages': task.get('messages') or []})


def extract_system_prompt(task: dict) -> str:
    return _rust_call('chat.extract_system_prompt', {'messages': task.get('messages') or []})


def build_flow_initial_context(task: dict, *, ports: OrchestrationChatHistoryPorts | None = None) -> str:
    messages = task.get('messages') or []
    try:
        ports = ports or OrchestrationChatHistoryPorts.defaults()
        rendered = ports.format_messages(messages, char_budget=48_000)
        if rendered.strip():
            return rendered
    except Exception as exc:
        logger.debug('[FlowChat] full-history render failed, using latest user: %s', exc)
    return extract_user_request(task)


def build_tools_for_chat_task(task: dict, *, ports: OrchestrationChatToolAssemblyPorts | None = None) -> tuple[list, str, str]:
    try:
        ports = ports or OrchestrationChatToolAssemblyPorts.defaults()
        config = task.get('config') or {}
        mc = ports.resolve_model_config(config, task['id'])
        tools, _has_real = ports.assemble_tools(
            config, mc['project_path'], mc['project_enabled'], task['id'],
            mc['search_mode'], mc['search_enabled'], mc['fetch_enabled'],
            mc['code_exec_enabled'], mc['browser_enabled'], mc['desktop_enabled'],
            image_gen_enabled=mc['image_gen_enabled'], human_guidance_enabled=mc['human_guidance_enabled'],
            scheduler_enabled=mc['scheduler_enabled'], messages=task.get('messages'), conv_id=task.get('convId', ''),
        )
        return tools, str(mc.get('model') or ''), str(mc.get('project_path') or '')
    except Exception as exc:
        logger.error('[FlowChat] tool assembly failed: %s', exc, exc_info=True)
        return [], '', ''


@dataclass(frozen=True)
class OrchestrationChatFlowLaunchSpec:
    projection: str
    initial_phase: str
    initial_context: str
    system_prompt_base: str
    tools: tuple[Any, ...]
    model: str
    project_path: str
    thinking_enabled: bool | None
    max_iterations: int

    def apply_task_projection(self, task: dict, *, label: str) -> None:
        task.update(_rust_call('chat.launch_task_projection', {
            'projection': self.projection, 'initial_phase': self.initial_phase, 'label': label,
        }))

    def execution_kwargs(self, task: dict, *, subflow_resolver: Callable[[str], dict | None]) -> dict:
        abort_event = task.get('abort_event')
        policy = _rust_call('chat.launch_executor_policy', {
            'projection': self.projection, 'goal_worker_policy': GOAL_WORKER_CONTEXT_POLICY,
        })
        return {
            'initial_context': self.initial_context,
            'abort_check': abort_event.is_set if abort_event else None,
            'executor_options': {
                'agent_runner': None, 'max_iterations': self.max_iterations,
                'parent_task': task, 'all_tools': list(self.tools), 'model': self.model,
                'project_path': self.project_path, 'system_prompt_base': self.system_prompt_base,
                'thinking_enabled': self.thinking_enabled, 'subflow_resolver': subflow_resolver,
                **policy,
            },
        }


def build_orchestration_chat_flow_launch(
    task: dict, definition: dict, *, max_iterations: int,
    tool_builder: Callable[[dict], tuple[list, str, str]] | None = None,
    context_builder: Callable[[dict], str] | None = None,
    system_prompt_builder: Callable[[dict], str] | None = None,
) -> OrchestrationChatFlowLaunchSpec:
    tools, model, project_path = (tool_builder or build_tools_for_chat_task)(task)
    return OrchestrationChatFlowLaunchSpec(
        projection=chat_projection_for_flow(definition),
        initial_phase=initial_phase_for_flow(definition),
        initial_context=(context_builder or build_flow_initial_context)(task),
        system_prompt_base=(system_prompt_builder or extract_system_prompt)(task),
        tools=tuple(tools or ()), model=str(model or ''), project_path=str(project_path or ''),
        thinking_enabled=(task.get('config') or {}).get('thinkingEnabled'),
        max_iterations=max(1, int(max_iterations)),
    )


__all__ = [
    'OrchestrationChatHistoryPorts', 'OrchestrationChatFlowLaunchSpec',
    'OrchestrationChatToolAssemblyPorts', 'build_flow_initial_context',
    'build_orchestration_chat_flow_launch', 'build_tools_for_chat_task',
    'extract_system_prompt', 'extract_user_request',
]

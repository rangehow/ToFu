"""Typed result contract for orchestration agent-runner ports (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any, Protocol, TypeAlias

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.tool_usage import OrchestrationToolUsage


@dataclass(frozen=True)
class OrchestrationModelRoute:
    selected_model: str = ''
    resolved_model: str = ''
    role: str = ''
    tier: str = ''
    kind: str = 'selected'

    @property
    def switched(self) -> bool:
        return bool(self.selected_model and self.resolved_model and self.selected_model != self.resolved_model)

    def to_projection(self) -> dict[str, str]:
        return {
            'selectedModel': self.selected_model, 'resolvedModel': self.resolved_model,
            'role': self.role, 'tier': self.tier, 'kind': self.kind,
        }


@dataclass(frozen=True)
class OrchestrationAgentResult:
    output: str = ''
    status: str = 'completed'
    error: str = ''
    thinking: str = ''
    model_route: OrchestrationModelRoute = field(default_factory=OrchestrationModelRoute)
    tool_usage: OrchestrationToolUsage = field(default_factory=OrchestrationToolUsage)
    tool_log: tuple = ()
    output_projection: dict = field(default_factory=dict)


AgentRunnerResultLike: TypeAlias = OrchestrationAgentResult | Mapping[str, Any] | None


class OrchestrationAgentRunnerPort(Protocol):
    def __call__(self, node: dict, context: str, iteration: int) -> AgentRunnerResultLike: ...


def _safe_mapping(value: Any) -> Any:
    if isinstance(value, OrchestrationModelRoute):
        return value.to_projection()
    if isinstance(value, Mapping):
        out = {}
        for k, v in value.items():
            try:
                out[str(k)] = _safe_mapping(v)
            except Exception:
                out[str(k)] = ''
        return out
    return value


def normalize_orchestration_model_route(value: Any) -> OrchestrationModelRoute:
    if isinstance(value, OrchestrationModelRoute):
        return value
    return OrchestrationModelRoute(**_rust_call('runtime.normalize_model_route', {
        'value': _safe_mapping(value) if isinstance(value, Mapping) else None,
    }))


def normalize_orchestration_agent_result(value: AgentRunnerResultLike | Any) -> OrchestrationAgentResult:
    if isinstance(value, OrchestrationAgentResult):
        return value
    if value is None:
        return OrchestrationAgentResult()
    if not isinstance(value, Mapping):
        res = _rust_call('runtime.normalize_agent_result', {'value': 0, 'raw_type_name': type(value).__name__})
    else:
        safe = {}
        for k, v in value.items():
            if k in ('output', 'status', 'error', 'thinking') and v is not None:
                try:
                    safe[k] = str(v)
                except Exception:
                    safe[k] = ''
            else:
                safe[k] = _safe_mapping(v)
        res = _rust_call('runtime.normalize_agent_result', {'value': safe})
    u = res['tool_usage']
    return OrchestrationAgentResult(
        output=res['output'], status=res['status'], error=res['error'], thinking=res['thinking'],
        model_route=OrchestrationModelRoute(**res['model_route']),
        tool_usage=OrchestrationToolUsage(
            state_changing_tools=tuple(u['state_changing_tools']),
            exploratory_tools=tuple(u['exploratory_tools']), reported=bool(u['reported']),
        ),
        tool_log=tuple(res['tool_log']), output_projection=dict(res['output_projection']),
    )


__all__ = [
    'AgentRunnerResultLike', 'OrchestrationAgentResult', 'OrchestrationModelRoute',
    'OrchestrationAgentRunnerPort', 'normalize_orchestration_agent_result',
    'normalize_orchestration_model_route',
]

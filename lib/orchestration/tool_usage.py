"""Normalize agent-runner tool usage for orchestration execution (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class OrchestrationToolUsage:
    """Detached classification of one runner result's tool activity."""

    state_changing_tools: tuple[str, ...] = ()
    exploratory_tools: tuple[str, ...] = ()
    reported: bool = False

    @property
    def state_changing_count(self) -> int:
        return len(self.state_changing_tools)

    @property
    def exploratory_count(self) -> int:
        return len(self.exploratory_tools)

    def engine_tuple(self) -> tuple[int, int, list[str], bool]:
        return (
            self.state_changing_count,
            self.exploratory_count,
            list(self.state_changing_tools),
            self.reported,
        )


def classify_orchestration_tool_usage(
    result: Mapping[str, Any] | None,
) -> OrchestrationToolUsage:
    """Project supported runner result shapes into one safe usage contract."""
    if not isinstance(result, Mapping):
        return OrchestrationToolUsage()
    slim = {k: result[k] for k in ('tool_log', 'tool_names') if k in result}
    res = _rust_call('runtime.classify_tool_usage', {'result': slim})
    return OrchestrationToolUsage(
        state_changing_tools=tuple(res['state_changing_tools']),
        exploratory_tools=tuple(res['exploratory_tools']),
        reported=bool(res['reported']),
    )


__all__ = ['OrchestrationToolUsage', 'classify_orchestration_tool_usage']

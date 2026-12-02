"""lib/swarm/types.py — Core data types for the swarm system."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from typing import Any
import uuid

from lib.swarm._rust_bridge import op as _rust_op

_rf = _rust_op("result_format")

SESSION_TTL_SECONDS: int = 1800
MAX_COMPRESSED_RESULT_CHARS: int = 8000


class SubAgentStatus(Enum):
    """Lifecycle states for a sub-agent."""
    PENDING     = 'pending'
    RUNNING     = 'running'
    COMPLETED   = 'completed'
    FAILED      = 'failed'
    CANCELLED   = 'cancelled'
    INTERRUPTED = 'interrupted'
    RETRYING    = 'retrying'


@dataclass
class SubTaskSpec:
    """Specification for a sub-agent task."""
    role: str = 'general'
    objective: str = ''
    context: str = ''
    depends_on: list = field(default_factory=list)
    id: str = field(default_factory=lambda: str(uuid.uuid4())[:8])
    priority: int = 0
    tools_hint: list = field(default_factory=list)
    timeout_seconds: int = 0
    max_retries: int | None = None
    model_override: str = ''
    model_tier: str = 'standard'
    execution_limits: dict | None = None
    tools: list = field(default_factory=list)
    output_schema: dict | None = None
    retained_agent_id: str = ''
    retained_scope: str = ''
    retained_run_id: str = ''
    retained_execution_context: dict | None = None
    retained_assignment_parent: Any = field(default=None, repr=False, compare=False,
                                             metadata={'runtime_only': True})
    retained_assignment_abort_check: Any = field(default=None, repr=False, compare=False,
                                                  metadata={'runtime_only': True})
    retained_assignment_usage: Any = field(default=None, repr=False, compare=False,
                                            metadata={'runtime_only': True})
    retained_assignment_native: Any = field(default=None, repr=False, compare=False,
                                             metadata={'runtime_only': True})
    retained_assignment_owner: Any = field(default=None, repr=False, compare=False,
                                            metadata={'runtime_only': True})
    required_for_completion: bool = True

    def to_dict(self) -> dict:
        """Serialize declared inputs, never live assignment authority ports."""
        return {k: getattr(self, k) for k, f in self.__dataclass_fields__.items()
                if not f.metadata.get('runtime_only')}

    @classmethod
    def from_dict(cls, d: dict) -> SubTaskSpec:
        """Construct from a dict; reject the removed round-limit contract (via Rust)."""
        runtime_only = {k for k, f in cls.__dataclass_fields__.items()
                        if f.metadata.get('runtime_only')}
        wire = {k: v for k, v in d.items() if k not in runtime_only}
        res = _rf("validate_subtask_spec_dict", spec=wire)
        if not res.get("ok"):
            raise ValueError(res.get("message") or "invalid SubTaskSpec")
        return cls(**res["spec"])


@dataclass
class SubAgentResult:
    """Result from a sub-agent execution."""
    status: str = SubAgentStatus.PENDING.value
    final_answer: str = ''
    reasoning_trace: str = ''
    error_message: str = ''
    tool_log: list = field(default_factory=list)
    rounds_used: int = 0
    prompt_tokens: int = 0
    completion_tokens: int = 0
    total_tokens: int = 0
    cost_usd: float = 0.0
    elapsed_seconds: float = 0.0
    tool_calls_made: int = 0
    retry_count: int = 0
    artifacts: dict[str, Any] = field(default_factory=dict)
    artifacts_written: list = field(default_factory=list)
    artifacts_read: list = field(default_factory=list)
    recovery_reason: str = ''
    checkpoint_phase: str = 'ready'
    actuals_complete: bool = True
    contract_error: str = ''

    def to_dict(self) -> dict:
        """Serialize to a plain dict."""
        return {k: getattr(self, k) for k in self.__dataclass_fields__}

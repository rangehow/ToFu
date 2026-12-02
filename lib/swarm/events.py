"""lib/swarm/events.py — Structured event types for the swarm system (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
import time
from typing import Any

from lib.swarm._rust_bridge import op as _rust_op

_rf = _rust_op("result_format")


class SwarmEventType(Enum):
    """Canonical event types emitted by the swarm system."""
    SPAWNING        = 'spawning'
    AGENT_START     = 'agent_start'
    AGENT_COMPLETE  = 'agent_complete'
    AGENT_FAILED    = 'agent_failed'
    AGENT_RETRY     = 'agent_retry'
    WAVE_DONE       = 'wave_done'
    REVIEW          = 'review'
    REVIEW_START    = 'review_start'
    REVIEW_DECISION = 'review_decision'
    FAST_PATH       = 'fast_path'
    FAST_PATH_SKIP  = 'fast_path_skip'
    SPAWN_MORE      = 'spawn_more'
    SYNTHESIS       = 'synthesis'
    SYNTHESIS_START = 'synthesis_start'
    SYNTHESIS_CHUNK = 'synthesis_chunk'
    SWARM_COMPLETE  = 'swarm_complete'
    SWARM_ERROR     = 'swarm_error'
    ERROR           = 'error'
    DONE            = 'done'
    DASHBOARD       = 'dashboard'


@dataclass
class SwarmEvent:
    """Structured event emitted by the swarm system."""
    type: str
    text: str = ''
    agent_id: str = ''
    role: str = ''
    phase: str = ''
    status: str = ''
    duration_s: float = 0.0
    tokens: int = 0
    round_num: int = 0
    total_agents: int = 0
    completed_agents: int = 0
    metadata: dict = field(default_factory=dict)
    timestamp: float = field(default_factory=time.time)

    def to_dict(self) -> dict:
        """Serialize to dict, omitting empty/zero fields (except timestamp)."""
        return _rf("swarm_event_to_dict", event=dict(self.__dict__))

    def to_legacy(self) -> dict:
        """Produce backward-compatible event dict."""
        res = _rf("swarm_event_to_legacy_fields", event=dict(self.__dict__))
        from lib.agent_core.events import build_event
        fields = dict(res["fields"])
        content = fields.pop("content", self.text)
        d: dict[str, Any] = build_event(res["mapped_type"], content=content)
        d.update(fields)
        return d

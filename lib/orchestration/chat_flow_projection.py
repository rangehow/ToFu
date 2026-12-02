"""Pure FlowExecutor-event projections for the chat-flow wire (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def flow_emits_for_role(role: str) -> str:
    """Mirror the canonical role message axis for rolling engine events."""
    return _rust_call('chat.flow_emits_for_role', {'role': str(role or '')})


def project_flow_turn_metadata(
    role: str,
    emits: str,
    *,
    projection: str,
    vu_msg_id: str = '',
    vu_run_id: str = '',
) -> dict:
    """Project metadata shared by live and persisted turn representations."""
    return _rust_call('chat.project_turn_metadata', {
        'role': str(role or ''),
        'emits': str(emits or ''),
        'projection': str(projection or ''),
        'vu_msg_id': str(vu_msg_id or ''),
        'vu_run_id': str(vu_run_id or ''),
    })


def project_flow_next_phase(text: str, *, pending_replan: bool = False) -> str:
    """Project the coarse next-placeholder phase from verifier output."""
    return _rust_call('chat.project_next_phase', {
        'text': str(text or ''),
        'pending_replan': bool(pending_replan),
    })


def project_flow_phase_event(event: dict) -> dict:
    """Map an engine ``step_phase`` frame onto the registered wire event."""
    return _rust_call('chat.project_phase_event', {'event': event or {}})


def project_goal_budget_checkpoint_phase(event: dict) -> dict:
    """Map a Goal budget-checkpoint frame onto the registered wire event."""
    return _rust_call('chat.project_goal_budget_checkpoint_phase', {
        'event': event or {},
    })


def project_goal_blocked_rejected_phase(event: dict) -> dict:
    """Map a rejected VU [VERDICT: BLOCKED] claim onto the wire event."""
    return _rust_call('chat.project_goal_blocked_rejected_phase', {
        'event': event or {},
    })


def project_flow_tool_rounds(tool_log) -> list[dict]:
    """Project one node's bounded ``tool_log`` into chat ``toolRounds`` rows."""
    return _rust_call('chat.project_tool_rounds', {
        'tool_log': list(tool_log) if tool_log else [],
    })


def project_flow_modified_files(tool_log) -> list[dict]:
    """Project one node's ``tool_log`` edit markers into modifiedFileList rows."""
    return _rust_call('chat.project_modified_files', {
        'tool_log': list(tool_log) if tool_log else [],
    })


__all__ = [
    'flow_emits_for_role',
    'project_flow_modified_files',
    'project_flow_next_phase',
    'project_flow_phase_event',
    'project_flow_tool_rounds',
    'project_flow_turn_metadata',
    'project_goal_blocked_rejected_phase',
    'project_goal_budget_checkpoint_phase',
]

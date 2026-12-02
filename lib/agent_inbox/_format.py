"""lib/agent_inbox/_format.py — XML payload helpers (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.tools.result_surfaces_generated import CONTRACT

logger = get_logger(__name__)


def format_swarm_update(
    *,
    agent_id: str,
    swarm_run_id: str,
    role: str,
    status: str,
    elapsed_seconds: float,
    tokens: int,
    result: str,
    output_file: str = '',
    remaining_running: int = 0,
    remaining_pending: int = 0,
    error: str = '',
) -> str:
    """Build a ``<swarm-update>`` XML payload for a single agent completion."""
    return str(_tail_call('agent_inbox.format_swarm_update', {
        'agent_id': agent_id,
        'swarm_run_id': swarm_run_id,
        'role': role,
        'status': status,
        'elapsed_seconds': float(elapsed_seconds),
        'tokens': int(tokens),
        'result': result or '',
        'output_file': output_file or '',
        'remaining_running': int(remaining_running),
        'remaining_pending': int(remaining_pending),
        'error': error or '',
        'report_tag': CONTRACT['notifications']['swarm']['reportTags'][0],
    }))


def _escape(text: str) -> str:
    """Minimal XML escape for inline values."""
    return str(_tail_call('agent_inbox.xml_escape', {'text': text or ''}))

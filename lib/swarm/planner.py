"""lib/swarm/planner.py — DAG resolution for swarm specs (Rust-backed)."""

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.types import SubTaskSpec

logger = get_logger(__name__)
_dag = _rust_op("dag")


class AgentDependencyCycleError(ValueError):
    """A dependency graph was rejected before any work was admitted."""


def resolve_execution_order(specs: list[SubTaskSpec]) -> list[list[SubTaskSpec]]:
    """Sort specs into waves based on dependency DAG (Kahn's algorithm in Rust)."""
    id_to_spec = {s.id: s for s in specs}
    payload = [
        {"id": s.id, "priority": int(s.priority), "depends_on": list(s.depends_on or [])}
        for s in specs
    ]
    res = _dag("resolve_execution_order", specs=payload)
    if not res.get("ok"):
        msg = res.get("message") or "Cycle detected in dependency graph"
        logger.error("[Swarm-DAG] %s", msg)
        raise AgentDependencyCycleError(msg)
    return [[id_to_spec[sid] for sid in wave] for wave in res["waves"]]

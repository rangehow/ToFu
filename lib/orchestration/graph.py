"""Pure topology queries for flattened orchestration graphs (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


class FlowExecutionError(Exception):
    """Raised for structural problems discovered at execution time."""


class FlowEventDeliveryError(Exception):
    """An authoritative event sink failed; execution cannot safely continue."""


class GraphNavigator:
    """Read-only topology queries over a flattened orchestration definition."""

    def __init__(
        self,
        nodes: dict[str, dict],
        fwd: dict[str, list[str]],
        rev: dict[str, list[str]],
    ):
        self.nodes = nodes
        self.fwd = fwd
        self.rev = rev

    def _base(self) -> dict:
        return {'nodes': self.nodes, 'fwd': self.fwd, 'rev': self.rev}

    @classmethod
    def from_edges(
        cls,
        nodes: dict[str, dict],
        edges: list[dict],
    ) -> GraphNavigator:
        """Build ordered forward/reverse adjacency from validated graph edges."""
        res = _rust_call('graph.from_edges', {'nodes': nodes, 'edges': edges})
        return cls(nodes, res['fwd'], res['rev'])

    def node_label(self, node_id: str) -> str:
        return _rust_call('graph.node_label', {**self._base(), 'node_id': node_id})

    def single_next(self, node_id: str) -> str | None:
        return _rust_call('graph.single_next', {**self._base(), 'node_id': node_id})

    def find_start(self) -> str:
        return _rust_call('graph.find_start', self._base())

    def loop_parts(self, loop_id: str) -> tuple[str | None, str | None]:
        res = _rust_call('graph.loop_parts', {**self._base(), 'loop_id': loop_id})
        return res['body'], res['exit']

    def find_loop_planner(
        self,
        loop_id: str,
        body_entry: str | None,
    ) -> str | None:
        return _rust_call('graph.find_loop_planner', {
            **self._base(), 'loop_id': loop_id, 'body_entry': body_entry,
        })

    def find_common_barrier(self, branches: list[str]) -> str | None:
        return _rust_call('graph.find_common_barrier', {
            **self._base(), 'branches': list(branches),
        })

    def reachable(self, start: str) -> set[str]:
        return set(_rust_call('graph.reachable', {**self._base(), 'start': start}))

    def can_reach(self, start: str, target: str, *, avoid: str = '') -> bool:
        return _rust_call('graph.can_reach', {
            **self._base(), 'start': start, 'target': target, 'avoid': avoid,
        })

    def distance(self, start: str, target: str) -> int:
        return _rust_call('graph.distance', {
            **self._base(), 'start': start, 'target': target,
        })


__all__ = ['FlowExecutionError', 'FlowEventDeliveryError', 'GraphNavigator']

"""Pure soft diagnostics for orchestration graph topology (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def parallel_verdict_channel_issues(
    nodes: list,
    edges: list,
    id_to_node: dict,
) -> list[dict[str, str]]:
    """Warn when a concurrent branch can race on the verdict channel."""
    return _rust_call('validate.parallel_verdict_channel_issues', {
        'nodes': nodes,
        'edges': edges,
        'id_to_node': id_to_node,
    })


def parallel_verdict_channel_warnings(
    nodes: list,
    edges: list,
    id_to_node: dict,
) -> list[str]:
    """Compatibility projection retaining the original string-only API."""
    return [issue['message'] for issue in
            parallel_verdict_channel_issues(nodes, edges, id_to_node)]

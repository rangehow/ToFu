"""Provider-neutral research capability discovery and binding validation (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from typing import Any

from lib.log import get_logger
from lib.research import _rust_bridge as _rb

logger = get_logger(__name__)


CAPABILITIES: tuple[dict[str, Any], ...] = (
    {'id': 'literature.search', 'write': False,
     'terms': ('search', 'query', 'paper', 'literature', 'scholar', 'arxiv')},
    {'id': 'literature.read', 'write': False,
     'terms': ('read', 'fetch', 'download', 'paper', 'pdf', 'full text')},
    {'id': 'literature.citations', 'write': False,
     'terms': ('citation', 'reference', 'bibliography', 'bibtex', 'cited by')},
    {'id': 'experiment.execute', 'write': True,
     'terms': ('execute', 'run', 'experiment', 'train', 'launch', 'start job')},
    {'id': 'experiment.status', 'write': False,
     'terms': ('status', 'result', 'metrics', 'experiment', 'job')},
    {'id': 'experiment.artifacts', 'write': False,
     'terms': ('artifact', 'output', 'result', 'file', 'download')},
    {'id': 'compute.submit', 'write': True,
     'terms': ('submit', 'launch', 'compute', 'cluster', 'gpu', 'job')},
    {'id': 'compute.status', 'write': False,
     'terms': ('status', 'job', 'queue', 'compute', 'cluster')},
    {'id': 'evaluation.run', 'write': True,
     'terms': ('evaluate', 'evaluation', 'benchmark', 'test', 'score')},
    {'id': 'figure.render', 'write': True,
     'terms': ('figure', 'plot', 'chart', 'visualize', 'render')},
    {'id': 'publication.push', 'write': True,
     'terms': ('publish', 'upload', 'sync', 'project', 'manuscript', 'latex')},
)


def suggest_capabilities(row: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Rank capability hints using only provider-declared tool metadata."""
    return _rb.call('research_suggest_capabilities', {'row': row}, sanitize=True)


def build_capability_catalog(bridge=None, *, user_id: int | None = None) -> dict[str, Any]:
    """Project the live MCP catalog into a bounded, provider-neutral view."""
    if user_id is not None:
        from lib.identity import require_user_id
        require_user_id(user_id, context='research capability catalog owner')
    if bridge is None:
        from lib.mcp import get_bridge
        bridge = get_bridge(user_id)
    try:
        rows = bridge.get_tool_catalog_snapshot()
    except Exception as exc:
        logger.debug('mcp catalog snapshot unavailable: %s', type(exc).__name__)
        rows = []
    return _rb.call('research_build_capability_catalog', {'rows': list(rows[:500])}, sanitize=True)


def validate_bindings(
    bindings: Iterable[Mapping[str, Any]],
    *,
    catalog: Mapping[str, Any],
) -> dict[str, Any]:
    """Resolve enabled bindings against the current exact tool contracts."""
    return _rb.call(
        'research_validate_bindings',
        {'bindings': list(bindings), 'catalog': catalog},
        sanitize=True,
    )


__all__ = [
    'CAPABILITIES', 'build_capability_catalog', 'suggest_capabilities',
    'validate_bindings',
]

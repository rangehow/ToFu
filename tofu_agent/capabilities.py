"""Route-independent capability description for the headless runtime (Rust-backed)."""

from __future__ import annotations

from lib.agent_core.run_contract import THINKING_DEPTHS, TOOLS_ALL, TOOL_TAG_MAP
from lib.billing import _rust_bridge


def runtime_capabilities(runtime=None) -> dict:
    try:
        from lib.version import __version__ as version
    except ImportError:  # pragma: no cover
        version = 'unknown'
    default_model = getattr(runtime, 'default_model', None)
    model_routing = getattr(runtime, 'model_routing', None)
    return _rust_bridge.call(
        'agent_capabilities',
        {
            'version': version,
            'native_execution': getattr(runtime, '_native_execution', None) is not None,
            'native_repository': getattr(runtime, '_repository_runtime', None) is not None,
            'model_routing_public': model_routing.public_dict() if model_routing is not None else None,
            'model_routing_source': str(getattr(runtime, 'model_routing_source', '') or 'runtime'),
            'default_model': dict(default_model) if default_model else None,
            'thinking_depths': sorted(THINKING_DEPTHS),
            'tool_tag_keys': sorted(TOOL_TAG_MAP),
            'tools_all_defaults': dict(TOOLS_ALL),
        },
        strict=True,
    )


__all__ = ['runtime_capabilities']

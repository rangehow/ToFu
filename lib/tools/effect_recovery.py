"""Pure effect-recovery policy over request-owned ToolContractV2 documents (pure-Rust backed)."""
from collections.abc import Mapping

from lib.tools import _rust_bridge as _bridge


def effect_recovery_policy(documents: Mapping, tool_name: str) -> str:
    if not isinstance(documents, Mapping):
        return 'reconcile'
    return str(
        _bridge.call(
            'effect_recovery_policy',
            {'documents': dict(documents), 'tool_name': str(tool_name)},
            sanitize=True,
        )
    )

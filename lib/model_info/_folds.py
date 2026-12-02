"""lib/model_info/_folds.py — Display-fold knowledge for model pickers (SSOT).

Thin single-path delegation to the pure-Rust ``tofu-mcp-and-tooling-cli``
engine via :mod:`lib.tool_results._rust_bridge`.
"""

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

__all__ = ['family_key', 'version_tuple', 'build_fold_index']


def family_key(model_id: str) -> str:
    """Return the version-stripped line key for *model_id*."""
    return str(_rust_bridge.call('mi_family_key', {'model_id': model_id or ''}))


def version_tuple(model_id: str) -> tuple:
    """All digit runs of *model_id* as an int tuple."""
    return tuple(
        int(x)
        for x in _rust_bridge.call('mi_version_tuple', {'model_id': model_id or ''})
    )


def _default_signature(entry: dict) -> tuple:
    """Alias-fold safety signature."""
    res = _rust_bridge.call('mi_fold_signature', {'entry': entry}, sanitize=True)
    return (tuple(res[0]), bool(res[1]))


_signature = _default_signature


def build_fold_index(models, alias_map=None) -> dict:
    """Compute display-fold metadata for one payload's worth of models."""
    items = list(models or ())
    payload = {'models': items, 'alias_map': alias_map or {}}
    if _signature is not _default_signature:
        payload['signatures'] = [
            _signature(e) if isinstance(e, dict) else None for e in items
        ]
    out = _rust_bridge.call('mi_build_fold_index', payload, sanitize=True)
    logger.debug('[model_folds] %d entries folded', len(out))
    return out

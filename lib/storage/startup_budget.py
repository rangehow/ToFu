"""One bounded startup budget shared by storage and the ASGI lifespan.

Budget parsing, clamping, and summation execute in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path

from lib.storage._ops_rust_bridge import call as _ops_call
from runtime_guards import storage_backup_timeout_seconds


ORDINARY_STORAGE_STARTUP_TIMEOUT_S = 30.0
FASTPATH_SEED_STARTUP_TIMEOUT_S = 900.0
_MAX_FASTPATH_SEED_STARTUP_TIMEOUT_S = 3600.0
_MAX_ORDINARY_STARTUP_TIMEOUT_S = 3600.0
_ORDINARY_LIFESPAN_STARTUP_TIMEOUT_S = 60.0
_POST_STORAGE_LIFESPAN_RESERVE_S = 60.0


def _compute_budget(
    environ: Mapping[str, str],
    *,
    auto_may_seed: bool = False,
    backup_timeout_s: float = 0.0,
) -> dict[str, float]:
    return _ops_call('storage.startup_budget.compute', {
        'fastpath_mode': environ.get('TOFU_STORAGE_FASTPATH', 'off'),
        'fastpath_dir': environ.get('TOFU_DB_FASTPATH_DIR', ''),
        'startup_timeout_s': environ.get('TOFU_STORAGE_STARTUP_TIMEOUT_S', ''),
        'fastpath_startup_timeout_s': environ.get(
            'TOFU_STORAGE_FASTPATH_STARTUP_TIMEOUT_S',
            str(FASTPATH_SEED_STARTUP_TIMEOUT_S),
        ),
        'auto_may_seed': auto_may_seed,
        'backup_timeout_s': float(backup_timeout_s),
    })


def storage_startup_timeout(environ: Mapping[str, str]) -> float:
    """Return the sidecar budget for the explicitly selected topology."""
    return float(_compute_budget(environ)['storage_timeout'])


def fastpath_seed_startup_timeout(environ: Mapping[str, str]) -> float:
    """Bounded budget for one fastpath seed, restore, resume or planned exit."""
    return float(_compute_budget(environ)['fastpath_seed_timeout'])


def _automatic_native_fastpath_may_seed(environ: Mapping[str, str]) -> bool:
    if environ.get('TOFU_DB_FASTPATH_DIR', '').strip():
        return False
    try:
        from lib.runtime.runtime_paths import data_root
        from lib.storage.native_fastpath_auto import may_seed
        return may_seed(Path(data_root()), environ)
    except Exception:
        from lib.log import get_logger
        get_logger(__name__).debug(
            'Automatic native fastpath observation failed; retaining ordinary startup budget',
            exc_info=True)
        return False


def lifespan_startup_timeout(environ: Mapping[str, str]) -> float:
    """Keep Hypercorn alive through every bounded required startup phase."""
    return float(_compute_budget(
        environ,
        auto_may_seed=_automatic_native_fastpath_may_seed(environ),
        backup_timeout_s=float(storage_backup_timeout_seconds(environ)),
    )['lifespan_timeout'])


__all__ = ['fastpath_seed_startup_timeout', 'lifespan_startup_timeout', 'storage_startup_timeout']

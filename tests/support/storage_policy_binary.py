"""Resolve the ``tofu-storage-policy`` oracle driver for the policy parity suite.

This is a leaf helper, deliberately separate from ``tofudb_binary``: changing
that shared module would select every suite that imports it, while the policy
driver is used by one parity test. The build still reuses the shared toolchain
discovery, lock, group retirement and stable-copy publication.
"""
from __future__ import annotations

import os
from pathlib import Path

from tests.support import tofudb_binary


def ensure_storage_client_policy(project_root: Path) -> Path | None:
    """Honor ``TOFU_STORAGE_POLICY_BIN`` or build the crate's policy example."""
    override = os.environ.get('TOFU_STORAGE_POLICY_BIN', '').strip()
    if override:
        candidate = Path(override)
        return candidate if candidate.is_file() and os.access(candidate, os.X_OK) else None
    cargo, environment = tofudb_binary._discover_cargo(project_root)
    if cargo is None:
        return None
    manifest = project_root / 'packages/tofu-storage-client/Cargo.toml'
    from serverctl_pkg import native_engine
    target = native_engine.cargo_target_directory(project_root, 'target-storage-client', {
        name: value for name, value in os.environ.items()
        if name not in tofudb_binary._SUITE_PLACEMENT_PINS})
    stable = target / 'stable' / 'tofu-storage-policy'
    stable.parent.mkdir(parents=True, exist_ok=True)

    def build() -> Path:
        import fcntl

        with open(target / '.build.lock', 'w', encoding='utf-8') as lock:
            fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
            env = dict(environment, CARGO_TARGET_DIR=str(target))
            tofudb_binary._run_build(
                [str(cargo), 'build', '--locked', '--manifest-path', str(manifest)],
                cwd=manifest.parent, env=env,
                timeout=tofudb_binary._CARGO_BUILD_TIMEOUT_SECONDS)
            built = target / 'debug/tofu-storage-policy'
            if not (built.is_file() and os.access(built, os.X_OK)):
                raise RuntimeError('tofu-storage-client build returned no tofu-storage-policy')
            tofudb_binary._sync_stable_copy(built, stable)
        return stable

    return tofudb_binary._outside_test_deadline(build)

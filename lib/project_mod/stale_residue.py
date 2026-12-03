"""Prove that a checkout's uncommitted bytes are disposable residue (pure-Rust Git engine)."""
from __future__ import annotations

import os
from pathlib import Path

from lib.log import audit_log
from lib.project_mod import _rust_bridge

SUPERSEDED = 'superseded'
DISCARDED_DELIVERY = 'discarded_delivery'


class EvidenceUnavailable(RuntimeError):
    """No proof source could be read, so no path may be disposed or refused on it."""


def _env() -> dict[str, str]:
    from lib.tools.process_environment import inherited_child_environment
    return inherited_child_environment()


def superseded(top: Path, head: str, path: str, oid: str) -> dict | None:
    if not oid or not head:
        return None
    return _rust_bridge.call('w14e_sr_superseded', {
        'top': str(top), 'head': head, 'path': path, 'oid': oid, 'env': _env(),
    })


def prove(top: Path, head: str, candidates: dict[str, str], *,
          discarded=()) -> dict[str, dict]:
    """``{path: proof}`` for each candidate (path -> working blob) a proof disposes."""
    return _rust_bridge.call('w14e_sr_prove', {
        'top': str(top), 'head': head, 'candidates': dict(candidates),
        'discarded': list(discarded), 'env': _env(),
    })


def discard(top: Path, paths, *, discarded=()) -> list[dict]:
    """Discard the named paths whose current bytes a proof disposes; nothing else."""
    results = _rust_bridge.call('w14e_sr_discard', {
        'top': str(top), 'paths': list(paths), 'discarded': list(discarded),
        'pid': os.getpid(), 'env': _env(),
    })
    for result in results:
        if result.get('status') in ('restored', 'removed') and isinstance(result.get('proof'), dict):
            proof = result['proof']
            audit_log('checkout_residue_disposed', project_path=str(top), path=result['path'],
                      status=result['status'], proof=f"{proof['kind']}: {proof['evidence']}")
    return results

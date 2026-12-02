"""Launch-time volume classification for the storage transport decision.

Mount-table classification executes in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import os
from pathlib import Path

from lib.storage._ops_rust_bridge import call as _ops_call

LOCAL = 'local'
NETWORK = 'network'
UNKNOWN = 'unknown'

# Keep exactly equal to the `matches!(...)` arm of
# `resource_probe.rs::is_network_fstype` (the drift-guard test enforces it).
_NETWORK_FSTYPES_EXACT = frozenset({
    'nfs', 'nfs4', 'cifs', 'smbfs', 'smb3', 'ceph', 'glusterfs', '9p', 'sshfs',
})

_MAX_MOUNTS_BYTES = 64 * 1024


def _is_network_fstype(fstype: str) -> bool:
    return fstype.startswith('fuse') or fstype in _NETWORK_FSTYPES_EXACT


def classify_mounts(mounts_text: str, canonical_path: str) -> str:
    """Longest-mount-prefix classification over one mount-table document."""
    return str(_ops_call('storage.volume_class.classify_mounts', {
        'mounts_text': mounts_text,
        'canonical_path': canonical_path,
    }))


def volume_class(path: Path) -> str:
    """Classify the volume hosting ``path``; ``UNKNOWN`` on any gap."""
    mounts = Path('/proc/mounts')
    if os.name != 'posix' or not mounts.is_file():
        return UNKNOWN
    try:
        canonical = Path(path).resolve()
        with mounts.open('rb') as handle:
            raw = handle.read(_MAX_MOUNTS_BYTES + 1)
        if len(raw) > _MAX_MOUNTS_BYTES:
            return UNKNOWN
        text = raw.decode('utf-8')
    except (OSError, UnicodeError):
        return UNKNOWN
    return classify_mounts(text, str(canonical))

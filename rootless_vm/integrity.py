"""Small host-tree integrity snapshots for negative isolation tests."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class TreeSnapshot:
    root: Path
    entries: tuple[tuple[str, str, int, int, str], ...]

    @property
    def digest(self) -> str:
        hasher = hashlib.sha256()
        for entry in self.entries:
            hasher.update(repr(entry).encode("utf-8", errors="surrogateescape"))
            hasher.update(b"\0")
        return hasher.hexdigest()


def snapshot_tree(root: Path, *, exclude: tuple[Path, ...] = ()) -> TreeSnapshot:
    """Hash a tree without following symlinks."""
    res = _rust_call(
        "rootless_vm_snapshot_tree",
        {
            "root": str(root),
            "exclude": [str(item) for item in exclude],
            "home": str(Path.home()),
        },
    )
    entries = tuple(
        (str(e[0]), str(e[1]), int(e[2]), int(e[3]), str(e[4]))
        for e in res["entries"]
    )
    return TreeSnapshot(root=Path(res["root"]), entries=entries)

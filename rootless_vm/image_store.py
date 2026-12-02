"""Digest-pinned per-task payload lookup for multi-task Harbor jobs."""

from __future__ import annotations

import os
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call


def resolve_image_store(
    store_value: str | os.PathLike[str], image_reference: str
) -> tuple[Path, str, str]:
    """Resolve one immutable payload without trusting task-controlled paths."""
    iso, expected_sha256, loaded_reference, _metadata = resolve_image_store_entry(
        store_value, image_reference
    )
    return iso, expected_sha256, loaded_reference


def resolve_image_store_entry(
    store_value: str | os.PathLike[str], image_reference: str
) -> tuple[Path, str, str, dict[str, object]]:
    """Resolve a payload and its validated, non-authoritative task metadata."""
    res = _rust_call(
        "rootless_vm_resolve_image_store_entry",
        {
            "store_value": os.fspath(store_value),
            "image_reference": image_reference,
            "home": str(Path.home()),
        },
    )
    return (
        Path(res["iso"]),
        str(res["sha256"]),
        str(res["loaded_image_reference"]),
        dict(res["metadata"]),
    )

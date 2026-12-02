from __future__ import annotations

from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call


def dockerfile_base_image(environment_dir: Path) -> str:
    """Return the single literal base image used by a task Dockerfile."""
    res = _rust_call(
        "rootless_vm_dockerfile_base_image",
        {"environment_dir": str(environment_dir)},
    )
    return str(res["base_image"])

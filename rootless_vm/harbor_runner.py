"""One-command Harbor launcher for the rootless QEMU environment."""

from __future__ import annotations

import os
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .host_paths import _host_path_context, child_storage_environment


@dataclass(frozen=True)
class HarborRunSpec:
    harbor: str
    task_path: Path
    base_disk: Path
    base_disk_sha256: str
    image_iso: Path
    image_iso_sha256: str
    image_reference: str
    state_root: Path
    prepared_cache_root: Path
    jobs_dir: Path
    model: str = "deepseek-v4-flash-meituan"
    harness: str = "tofu"
    allow_guest_credentials: bool = False
    python_runtime_image: str | None = None
    job_name: str | None = None
    oracle: bool = False


def harbor_argv(spec: HarborRunSpec) -> list[str]:
    payload = _host_path_context()
    payload.update(
        {
            "cwd": os.getcwd(),
            "harbor": spec.harbor,
            "harbor_resolved": shutil.which(spec.harbor),
            "task_path": os.fspath(spec.task_path),
            "base_disk": os.fspath(spec.base_disk),
            "base_disk_sha256": spec.base_disk_sha256,
            "image_iso": os.fspath(spec.image_iso),
            "image_iso_sha256": spec.image_iso_sha256,
            "image_reference": spec.image_reference,
            "state_root": os.fspath(spec.state_root),
            "prepared_cache_root": os.fspath(spec.prepared_cache_root),
            "jobs_dir": os.fspath(spec.jobs_dir),
            "model": spec.model,
            "harness": spec.harness,
            "allow_guest_credentials": spec.allow_guest_credentials,
            "python_runtime_image": spec.python_runtime_image,
            "job_name": spec.job_name,
            "oracle": spec.oracle,
        }
    )
    return list(_rust_call("rootless_vm_harbor_argv", payload)["argv"])


def run_harbor(spec: HarborRunSpec) -> int:
    """Run Harbor without copying provider credentials into child arguments."""
    argv = harbor_argv(spec)
    from .storage_probe import require_storage

    require_storage(spec.state_root.absolute())
    require_storage(spec.prepared_cache_root.absolute())
    environment = {**os.environ, **child_storage_environment(spec.jobs_dir.absolute())}
    return subprocess.run(argv, check=False, env=environment).returncode

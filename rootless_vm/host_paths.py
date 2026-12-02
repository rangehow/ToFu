"""Host-only scratch policy; guest/jail /tmp is deliberately outside this API."""

from __future__ import annotations

import os
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call


def _host_path_context() -> dict[str, object]:
    return {
        "checkout_root": str(Path(__file__).absolute().parent.parent),
        "euid": os.geteuid(),
        "home": str(Path.home()),
        "allow_private_local_roots": os.environ.get(
            "ROOTLESS_VM_ALLOW_PRIVATE_LOCAL_ROOTS", ""
        ),
        "local_scratch": os.environ.get("TOFU_EVAL_LOCAL_SCRATCH", ""),
        "tmpdir_set": "ROOTLESS_VM_TMPDIR" in os.environ,
        "tmpdir": os.environ.get("ROOTLESS_VM_TMPDIR", ""),
        "eval_root_set": "TOFU_EVAL_ROOT" in os.environ,
        "eval_root": os.environ.get("TOFU_EVAL_ROOT", ""),
    }


def _network_volume(path: Path) -> Path | None:
    """The ``/mnt/<volume>`` root holding ``path``, or None off that convention."""
    result = _rust_call("rootless_vm_network_volume", {"path": str(path)})
    return Path(result) if result is not None else None


def _local_storage_opt_in() -> bool:
    """Explicit operator opt-in for private HOME-directory state roots."""
    return bool(
        _rust_call(
            "rootless_vm_local_storage_opt_in",
            {
                "allow_private_local_roots": os.environ.get(
                    "ROOTLESS_VM_ALLOW_PRIVATE_LOCAL_ROOTS", ""
                )
            },
        )
    )


def _local_scratch_base() -> Path:
    """HOME-directory base for the opt-in scratch layout (never /tmp)."""
    return Path(
        _rust_call(
            "rootless_vm_local_scratch_base",
            {
                "local_scratch": os.environ.get("TOFU_EVAL_LOCAL_SCRATCH", ""),
                "home": str(Path.home()),
            },
        )
    )


def validate_host_path(path: str | os.PathLike[str]) -> Path:
    """Return an absolute host path, rejecting shared temp and symlink components."""
    payload = _host_path_context()
    payload["path"] = os.fspath(path)
    return Path(_rust_call("rootless_vm_validate_host_path", payload))


def private_temporary_root(
    *, owner_root: str | os.PathLike[str] | None = None,
) -> Path:
    """Create/check private scratch; invalid explicit settings fail closed."""
    payload = _host_path_context()
    payload["owner_root"] = os.fspath(owner_root) if owner_root is not None else None
    return Path(_rust_call("rootless_vm_private_temporary_root", payload))


def child_storage_environment(owner_root: Path) -> dict[str, str]:
    """Private child HOME/tmp/caches tied to an explicit owner lifecycle."""
    payload = _host_path_context()
    payload["owner_root"] = os.fspath(owner_root)
    return dict(_rust_call("rootless_vm_child_storage_environment", payload))

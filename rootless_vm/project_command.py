"""Trusted jailed-command adapter to the existing project command lifecycle."""

from __future__ import annotations

import os
import shutil
import sys
import time
from dataclasses import dataclass
from pathlib import Path

from serverctl_pkg._rust_bridge import call as _rust_call

from .host_paths import _host_path_context
from .pidfd import require_process_handles
from .qemu_launcher import _sanitized_environment


@dataclass(frozen=True)
class ProjectCommandSpec:
    jail: Path
    argv: tuple[str, ...]
    toolchain: tuple[tuple[str, str], ...]
    deadline_epoch: float
    timeout_seconds: float
    memory_bytes: int
    file_bytes: int
    file_descriptors: int
    cpu_seconds: int


def _guest_path(value: str) -> tuple[str, ...]:
    return tuple(_rust_call("rootless_vm_project_guest_path", {"value": value})["parts"])


def _launch_arguments(spec: ProjectCommandSpec) -> tuple[str, ...]:
    if not isinstance(spec, ProjectCommandSpec):
        raise TypeError("jailed commands require a trusted ProjectCommandSpec")
    if not isinstance(spec.argv, tuple):
        raise ValueError("guest command requires structured arguments")
    if not isinstance(spec.toolchain, tuple) or any(not isinstance(pin, tuple) for pin in spec.toolchain):
        raise ValueError("toolchain manifest must be immutable path/digest pairs")
    here = Path(__file__)
    argv = _rust_call(
        "rootless_vm_project_launch_arguments",
        {
            **_host_path_context(), "jail": os.fspath(spec.jail), "argv": list(spec.argv),
            "toolchain": [list(pin) for pin in spec.toolchain], "deadline_epoch": spec.deadline_epoch,
            "timeout_seconds": spec.timeout_seconds, "memory_bytes": spec.memory_bytes,
            "file_bytes": spec.file_bytes, "file_descriptors": spec.file_descriptors,
            "cpu_seconds": spec.cpu_seconds, "unshare_which": shutil.which("unshare"),
            "prlimit_which": shutil.which("prlimit"), "python_executable": sys.executable,
            "pdeath_exec_path": str(here.with_name("pdeath_exec.py").resolve()),
            "qemu_launcher_path": str(here.with_name("qemu_launcher.py").resolve()), "pid": os.getpid(),
        },
        sanitize=True,
    )["argv"]
    require_process_handles()
    return tuple(argv)


def run_project_command(
    spec: ProjectCommandSpec, *, task=None, runtime_context=None, on_chunk=None, on_spawn=None
) -> str:
    from lib.project_mod.run_command import run_command_process
    from lib.project_mod.workspace_lease import workspace_write_lease

    if not isinstance(spec, ProjectCommandSpec):
        raise TypeError("jailed commands require a trusted ProjectCommandSpec")
    with workspace_write_lease(spec.jail):
        arguments = _launch_arguments(spec)
        timeout = min(spec.timeout_seconds, spec.deadline_epoch - time.time())
        if timeout <= 0:
            raise TimeoutError("original command deadline has expired")
        return run_command_process(
            arguments, command="[isolated project command]", timeout=timeout, base=str(spec.jail),
            task=task, runtime_context=runtime_context, on_chunk=on_chunk, on_spawn=on_spawn,
            child_env=_sanitized_environment(), namespace_supervisor=True, deadline_epoch=spec.deadline_epoch,
        )

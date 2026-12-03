"""ELF identification and LOAD-segment alignment (design §8, 16 KB pages)."""
from __future__ import annotations

import os
from pathlib import Path
import sys

ELF_MAGIC = b'\x7fELF'
PT_LOAD = 1
PT_INTERP = 3
# e_machine values (System V ABI, "Machine" table).
MACHINES = {62: 'x86_64', 183: 'aarch64', 40: 'arm', 3: 'i386', 243: 'riscv'}
ELF_TYPES = {1: 'rel', 2: 'exec', 3: 'dyn', 4: 'core'}
# Android requires LOAD segments aligned to the 16 KB page size
# (https://developer.android.com/guide/practices/page-sizes).
PAGE_16K = 0x4000


def _call_rust(op: str, payload: dict, *, error_cls: type[Exception] | None = None):
    repo_root = str(Path(__file__).resolve().parents[3])
    if repo_root not in sys.path:
        sys.path.append(repo_root)
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(op, payload)
    except _ops_rust_bridge.RustRpcError as error:
        if error_cls is not None and error.error_type == error_cls.__name__:
            raise error_cls(error.message) from None
        raise


def is_elf(head: bytes) -> bool:
    return head[:4] == ELF_MAGIC


def inspect_elf(path) -> dict | None:
    return _call_rust('android.inspect_elf', {'path': os.fspath(path)})

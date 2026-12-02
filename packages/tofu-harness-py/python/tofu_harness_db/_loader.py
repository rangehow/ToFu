"""Native extension loader for `tofu_harness_db._native`.

Responsibility:
    Loads the compiled pure-Rust PyO3 cdylib (`_native.so` / `_native.pyd`) and
    raises an actionable ImportError with the exact 1-line build command if the
    extension has not been compiled yet in a source checkout.
"""

from __future__ import annotations

from typing import Any

try:
    from . import _native as native_mod
except ImportError as exc:  # pragma: no cover - triggered only when .so is missing
    raise ImportError(
        "Failed to import the pure-Rust native extension `tofu_harness_db._native`. "
        "Build and stage it from `packages/tofu-harness-py/` with:\n"
        "  python build_ext.py --offline\n"
        "or install via maturin:\n"
        "  maturin develop --release"
    ) from exc

native: Any = native_mod

__all__ = ["native"]

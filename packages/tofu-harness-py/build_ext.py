#!/usr/bin/env python3
"""Build helper for staging the pure-Rust PyO3 extension (`tofu_harness_db._native`).

Responsibility:
    Compiles `packages/tofu-harness-py/Cargo.toml` with Cargo and copies the
    resulting shared library into `python/tofu_harness_db/_native.<ext>` so
    `tofu_harness_db` can be imported directly from source or tested with pytest
    without requiring `maturin` or network access.

Usage:
    python build_ext.py [--offline] [--debug] [--python /path/to/python3]
"""

from __future__ import annotations

import argparse
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path


def _platform_lib_names() -> tuple[str, str]:
    system = platform.system().lower()
    if system == "darwin":
        return ("libtofu_harness_py.dylib", "_native.so")
    if system == "windows":
        return ("tofu_harness_py.dll", "_native.pyd")
    return ("libtofu_harness_py.so", "_native.so")


def build_extension(
    *,
    release: bool = True,
    offline: bool = False,
    python_executable: str | None = None,
) -> Path:
    root = Path(__file__).resolve().parent
    manifest = root / "Cargo.toml"
    src_name, dst_name = _platform_lib_names()
    profile_dir = "release" if release else "debug"

    cmd = ["cargo", "build", "--manifest-path", str(manifest)]
    if release:
        cmd.append("--release")
    if offline:
        cmd.append("--offline")

    env = os.environ.copy()
    env["PYO3_PYTHON"] = python_executable or sys.executable

    subprocess.run(cmd, cwd=root, env=env, check=True)

    built_lib = root / "target" / profile_dir / src_name
    if not built_lib.exists():
        raise FileNotFoundError(
            f"Expected Cargo output library at {built_lib}, but it was not found."
        )

    staged = root / "python" / "tofu_harness_db" / dst_name
    staged.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built_lib, staged)
    return staged


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build and stage the tofu_harness_db._native Rust extension."
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="Build debug profile instead of --release.",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="Pass --offline to cargo build.",
    )
    parser.add_argument(
        "--python",
        default=None,
        help="Path to the Python interpreter for PYO3_PYTHON (defaults to sys.executable).",
    )
    args = parser.parse_args(argv)
    staged = build_extension(
        release=not args.debug,
        offline=args.offline,
        python_executable=args.python,
    )
    print(f"Staged native extension at {staged}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

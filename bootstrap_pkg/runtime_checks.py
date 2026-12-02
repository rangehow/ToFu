"""Thin shim delegating JavaScript/Wasmtime runtime checks to Rust ``tofu repair``.

Wave 7A retired the Python verification CLI into ``packages/tofu-cli/src/runtime_repair.rs``.
"""
from __future__ import annotations

import argparse
from pathlib import Path
import sys

from .runtime import run_tofu


def check_javascript_runtime(
    *,
    python: str = sys.executable,
    root: Path | None = None,
    timeout: float = 30,
    package_root: Path | None = None,
) -> tuple[bool, str]:
    """Read-only verification of the selected interpreter's Wasmtime JS runtime."""
    project = root or Path(__file__).resolve().parent.parent
    args = [
        'repair', '--check', '--project', str(project),
        '--python', str(python), '--timeout', str(timeout),
    ]
    if package_root is not None:
        args.extend(['--package-root', str(package_root)])
    res = run_tofu(args, base_dir=project)
    detail = (res.stdout if res.returncode == 0 else (res.stderr or res.stdout)).strip()
    return res.returncode == 0, detail


def ensure_javascript_runtime(*, root: Path | None = None, emit=None) -> tuple[bool, str]:
    """Installer admission: execution probe, one compatible repair, verification."""
    project = root or Path(__file__).resolve().parent.parent
    healthy, detail = check_javascript_runtime(root=project)
    if healthy:
        return healthy, detail
    from .runtime_repair import repair_javascript_runtime
    return repair_javascript_runtime(detail, root=project, emit=emit)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        '--repair', action='store_true',
        help='Installer only: build a pinned host-compatible library on glibc loader failure',
    )
    args = parser.parse_args()
    healthy, detail = ensure_javascript_runtime() if args.repair else check_javascript_runtime()
    print(detail, file=sys.stdout if healthy else sys.stderr)
    return 0 if healthy else 1


if __name__ == '__main__':
    raise SystemExit(main())

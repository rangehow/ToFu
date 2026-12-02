"""Thin shim delegating search & Python wheelhouse admission to Rust
``tofu install artifacts``.

Wave 7A retired the 287-line Python artifact admission implementation into
``packages/tofu-cli/src/python_wheels.rs``.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys
import tempfile

from . import python_wheels
from .runtime import run_tofu


def wheel_version(wheel: Path) -> str:
    res = run_tofu(['install', 'artifacts', 'wheel-version', str(wheel)])
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return res.stdout.strip()


def prepare_search_wheel(root: Path, python: str, *, runtime: dict | None = None) -> Path:
    cmd = ['install', 'artifacts', 'prepare-search', '--root', str(root), '--python', str(python)]
    input_text = None
    if runtime is not None:
        cmd.append('--runtime-stdin')
        input_text = json.dumps(runtime)
    res = run_tofu(cmd, base_dir=root, input_text=input_text)
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return Path(res.stdout.strip())


def build_search_wheel(member: Path, out_dir: Path, python: str) -> Path:
    res = run_tofu(['install', 'artifacts', 'build-search', str(member), str(out_dir), str(python)])
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return Path(res.stdout.strip())


def _acquire_python_wheels(python: str, requirements: Path, wheelhouse: Path) -> Path:
    payload = {'python': str(python), 'requirements': str(requirements), 'wheelhouse': str(wheelhouse)}
    res = run_tofu(['install', 'artifacts', 'acquire-wheels'], input_text=json.dumps(payload))
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return Path(res.stdout.strip())


def prepare_python_wheels(python: str, requirements: Path, wheelhouse: Path) -> Path:
    """Reuse verified artifacts or stage a complete wheelhouse before publication."""
    if wheelhouse.is_symlink():
        raise ValueError('Refusing a symlinked Python artifact cache')
    wheelhouse.parent.mkdir(parents=True, exist_ok=True)
    runtime = python_wheels.identity(python)
    lock = python_wheels.reuse(wheelhouse, requirements, runtime)
    if lock is not None:
        print('Reusing verified Python wheels; no dependency resolution or download.', file=sys.stderr)
        return lock
    lock = python_wheels.release_bundle(wheelhouse, requirements, runtime)
    if lock is not None:
        print('Using verified release Python wheels.', file=sys.stderr)
        return lock
    with tempfile.TemporaryDirectory(prefix='.prepare-wheels-', dir=wheelhouse.parent) as temporary:
        stage = Path(temporary) / 'wheelhouse'
        _acquire_python_wheels(python, requirements, stage)
        return python_wheels.publish(stage, wheelhouse, requirements, runtime)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument('--root', required=True, type=Path)
    parser.add_argument('--python', required=True)
    args = parser.parse_args()
    print(prepare_search_wheel(args.root, args.python))


if __name__ == '__main__':
    main()

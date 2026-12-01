"""Thin shim delegating portable Python wheelhouse admission & bundling to Rust
``tofu install wheels``.

Wave 7A retired the 266-line Python wheelhouse/tar/SHA-256 implementation into
``packages/tofu-cli/src/python_wheels.rs``.
"""
from __future__ import annotations

import json
import os
from pathlib import Path

from .runtime import run_tofu

MAX_ARCHIVE_BYTES = 1024 * 1024 * 1024
MAX_UNPACKED_BYTES = 4 * MAX_ARCHIVE_BYTES
MAX_MEMBERS = 2048
MAX_MANIFEST_BYTES = 1024 * 1024


def _wheels_env() -> dict[str, str]:
    env = dict(os.environ)
    for key, val in (
        ('TOFU_PYTHON_BUNDLE', os.environ.get('TOFU_PYTHON_BUNDLE')),
        ('TOFU_PYTHON_BUNDLE_BASE_URL', os.environ.get('TOFU_PYTHON_BUNDLE_BASE_URL')),
        ('TOFU_GH_RELEASE_BASE', os.environ.get('TOFU_GH_RELEASE_BASE')),
    ):
        if val:
            env[key] = val
    return env


def _call_json(sub: str, payload: dict) -> object:
    res = run_tofu(
        ['install', 'wheels', sub],
        input_text=json.dumps(payload),
        env=_wheels_env(),
    )
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip() or f'tofu install wheels {sub} failed')
    return json.loads(res.stdout)


def digest(path: Path) -> str:
    res = run_tofu(['install', 'wheels', 'digest', str(path)])
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return res.stdout.strip()


def identity(python: str) -> dict:
    res = run_tofu(['install', 'wheels', 'identity', str(python)])
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return json.loads(res.stdout)


def requirements_digest(requirements: Path) -> str:
    res = run_tofu(['install', 'wheels', 'requirements-digest', str(requirements)])
    if res.returncode != 0:
        raise ValueError((res.stderr or res.stdout).strip())
    return res.stdout.strip()


def target(runtime: dict) -> dict:
    return {name: runtime[name] for name in ('python', 'platform', 'machine')}


def asset_name(version: str, runtime: dict) -> str:
    return str(_call_json('asset-name', {'version': version, 'runtime': runtime}))


def compatible(filename: str, runtime: dict) -> bool:
    return bool(_call_json('compatible', {'filename': filename, 'runtime': runtime}))


def reuse(house: Path, requirements: Path, runtime: dict) -> Path | None:
    result = _call_json('reuse', {
        'house': str(house), 'requirements': str(requirements), 'runtime': runtime,
    })
    return Path(result) if result else None


def publish(stage: Path, house: Path, requirements: Path, runtime: dict) -> Path:
    result = _call_json('publish', {
        'stage': str(stage), 'house': str(house),
        'requirements': str(requirements), 'runtime': runtime,
    })
    return Path(str(result))


def _replace(stage: Path, house: Path) -> Path:
    result = _call_json('replace', {'stage': str(stage), 'house': str(house)})
    return Path(str(result))


def import_bundle(
    archive: Path, checksum: Path, house: Path, requirements: Path, runtime: dict,
) -> Path | None:
    result = _call_json('import-bundle', {
        'archive': str(archive), 'checksum': str(checksum),
        'house': str(house), 'requirements': str(requirements), 'runtime': runtime,
    })
    return Path(result) if result else None


def package(
    house: Path, requirements: Path, runtime: dict, version: str, out: Path,
) -> Path:
    result = _call_json('package', {
        'house': str(house), 'requirements': str(requirements),
        'runtime': runtime, 'version': version, 'out': str(out),
    })
    return Path(str(result))


def release_bundle(house: Path, requirements: Path, runtime: dict) -> Path | None:
    result = _call_json('release-bundle', {
        'house': str(house), 'requirements': str(requirements), 'runtime': runtime,
    })
    return Path(result) if result else None

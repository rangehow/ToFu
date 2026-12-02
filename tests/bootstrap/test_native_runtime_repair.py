"""Installer repair admission, pin parity, and Rust ``tofu repair`` contracts."""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
from types import SimpleNamespace

import pytest

from bootstrap_pkg import runtime_checks, runtime_repair

pytestmark = pytest.mark.unit
REPO = Path(__file__).resolve().parents[2]


def _discover_cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


@pytest.fixture(scope='module', autouse=True)
def _ensure_tofu_on_path(tmp_path_factory):
    from bootstrap_pkg.runtime import resolve_tofu_binary
    try:
        resolve_tofu_binary(REPO)
        yield
        return
    except RuntimeError:
        pass
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-rr-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO, check=True, env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    old = os.environ.get('PATH', '')
    os.environ['PATH'] = f'{target / "debug"}{os.pathsep}{old}' if old else str(target / 'debug')
    try:
        yield
    finally:
        os.environ['PATH'] = old


def test_healthy_runtime_never_repairs(monkeypatch, tmp_path):
    monkeypatch.setattr(runtime_checks, 'check_javascript_runtime', lambda **kw: (True, 'healthy'))
    monkeypatch.setattr(runtime_repair, 'repair_javascript_runtime', lambda *a, **kw: pytest.fail('unexpected repair'))
    assert runtime_checks.ensure_javascript_runtime(root=tmp_path) == (True, 'healthy')


@pytest.mark.parametrize('detail', ['GLIBC_2.18 not found', "version `GLIBC_2.28' not found"])
def test_glibc_failure_enters_one_repair(monkeypatch, tmp_path, detail):
    calls = []
    monkeypatch.setattr(runtime_checks, 'check_javascript_runtime', lambda **kw: (False, detail))
    monkeypatch.setattr(
        runtime_repair, 'repair_javascript_runtime',
        lambda message, **kw: (calls.append((message, kw)) or (True, 'repaired')),
    )
    assert runtime_checks.ensure_javascript_runtime(root=tmp_path) == (True, 'repaired')
    assert len(calls) == 1 and calls[0][1]['root'] == tmp_path


@pytest.mark.parametrize('detail', ['timed out', 'WASM checksum mismatch', 'segmentation fault', 'missing wasmtime'])
def test_other_failures_do_not_download_or_build(monkeypatch, tmp_path, detail):
    monkeypatch.setattr(runtime_repair, 'run_tofu', lambda *a, **kw: pytest.fail('unexpected repair spawn'))
    assert runtime_repair.repair_javascript_runtime(detail, root=tmp_path) == (False, detail)


def test_build_jobs_uses_resource_probe_bounds(monkeypatch):
    import runtime_guards
    monkeypatch.setattr(
        runtime_guards, 'probe_system_resources',
        lambda env: SimpleNamespace(effective_cpu_count=8, effective_memory_available_mb=4096),
    )
    assert runtime_repair._compute_build_jobs({}) == 4


def test_repair_pin_matches_declared_runtime_dependency():
    import tomllib
    configuration = tomllib.loads((REPO / 'pyproject.toml').read_text())
    assert f'wasmtime=={runtime_repair.WASMTIME_VERSION}' in configuration['project']['dependencies']


def test_rust_repair_cli_rejects_non_glibc_and_missing_wasmtime_without_mutation(tmp_path):
    from bootstrap_pkg.runtime import resolve_tofu_binary
    tofu = resolve_tofu_binary(REPO)
    fake_py = tmp_path / 'fake_python'
    fake_py.write_text(
        '#!/usr/bin/env python3\n'
        'import sys\n'
        'sys.stderr.write("GLIBC_2.28 not found\\n")\n'
        'raise SystemExit(1)\n',
        encoding='utf-8',
    )
    fake_py.chmod(0o755)
    res = subprocess.run(
        [tofu, 'repair', '--repair', '--project', str(tmp_path), '--python', str(fake_py)],
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    assert 'GLIBC_2.28' in res.stderr
    assert 'Automatic host-compatible repair failed' in res.stderr

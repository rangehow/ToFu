"""Native capability failures are environment errors, never program authoring errors."""
from __future__ import annotations

import builtins
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

from bootstrap_pkg import runtime_checks
from lib.tools.javascript import execute_javascript_program
from lib.tools.program_contract import ProgramExecutionError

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
        binary = resolve_tofu_binary(REPO)
        old = os.environ.get('PATH', '')
        os.environ['PATH'] = (
            f'{Path(binary).parent}{os.pathsep}{old}' if old else str(Path(binary).parent))
        try:
            yield
        finally:
            os.environ['PATH'] = old
        return
    except RuntimeError:
        pass
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-rc-target'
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


@pytest.mark.parametrize('failure', [
    ImportError('wasmtime missing'),
    OSError("/lib64/libc.so.6: version `GLIBC_2.18' not found"),
])
def test_loader_failure_is_typed_before_any_tool_call(monkeypatch, failure):
    import lib.tools.javascript as javascript
    original_import = builtins.__import__

    def failing_import(name, *args, **kwargs):
        if name == 'wasmtime':
            raise failure
        return original_import(name, *args, **kwargs)

    monkeypatch.setattr(javascript, '_compiled', None)
    monkeypatch.setattr(builtins, '__import__', failing_import)
    calls = []
    with pytest.raises(ProgramExecutionError) as caught:
        execute_javascript_program(
            'return 42;', search=lambda *args: [],
            call=lambda *args: calls.append(args), call_many=lambda *args: [],
        )
    assert caught.value.code == 'runtime_unavailable'
    assert str(failure) in str(caught.value)
    assert 'changing tool arguments' in str(caught.value)
    assert calls == []


@pytest.mark.parametrize('returncode, stderr', [(0, ''), (1, 'GLIBC_2.18 not found')])
def test_probe_checks_child_exit_and_preserves_selected_interpreter(
    tmp_path: Path, returncode: int, stderr: str,
):
    fake_py = tmp_path / 'selected-python'
    fake_py.write_text(
        f'#!/bin/sh\n'
        f'if [ "{returncode}" = "0" ]; then echo "smoke"; exit 0; fi\n'
        f'echo "{stderr}" >&2; exit {returncode}\n',
        encoding='utf-8',
    )
    fake_py.chmod(0o755)
    healthy, detail = runtime_checks.check_javascript_runtime(python=str(fake_py), root=tmp_path)
    assert healthy is (returncode == 0)
    if returncode:
        assert f'exit {returncode}' in detail
        assert stderr in detail


def test_probe_reports_timeout_or_spawn_failure(tmp_path: Path):
    slow_py = tmp_path / 'slow-python'
    slow_py.write_text('#!/bin/sh\nsleep 10\n', encoding='utf-8')
    slow_py.chmod(0o755)
    healthy, detail = runtime_checks.check_javascript_runtime(
        python=str(slow_py), root=tmp_path, timeout=0.3,
    )
    assert not healthy and 'timed out' in detail

    healthy2, detail2 = runtime_checks.check_javascript_runtime(
        python=str(tmp_path / 'missing-interpreter'), root=tmp_path,
    )
    assert not healthy2 and detail2

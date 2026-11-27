"""The wire differential executes its Cargo gates locally, without remote jobs."""
from __future__ import annotations

import importlib.util
from pathlib import Path
from types import SimpleNamespace

import pytest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'packages/tofu-core-rs/scripts/differential.py'
pytestmark = pytest.mark.unit


def load():
    spec = importlib.util.spec_from_file_location('wire_differential_under_test', SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_differential_uses_local_cargo_and_exact_existing_arguments(monkeypatch):
    module = load()
    calls = []
    monkeypatch.setenv('CARGO', 'cargo-selected-by-caller')
    def fake_run(command, *, cwd, env):
        calls.append((command, cwd, env['PYTHONPATH']))
        return SimpleNamespace(returncode=0)
    monkeypatch.setattr(module.subprocess, 'run', fake_run)
    assert module.main() == 0
    assert calls[-3:] == [
        (['cargo-selected-by-caller', 'test', '--locked', '--offline'], module.CRATE, str(ROOT)),
        (['cargo-selected-by-caller', 'clippy', '--locked', '--offline', '--all-targets', '--', '-D', 'warnings'],
         module.CRATE, str(ROOT)),
        (['cargo-selected-by-caller', 'fmt', '--check'], module.CRATE, str(ROOT)),
    ]
    assert all('remote_cargo.py' not in ' '.join(command) for command, _, _ in calls)


def test_differential_stops_after_first_failure(monkeypatch):
    module = load()
    calls = []
    monkeypatch.setenv('CARGO', 'cargo')
    def fake_run(command, *, cwd, env):
        calls.append(command)
        return SimpleNamespace(returncode=13 if command[:2] == ['cargo', 'test'] else 0)
    monkeypatch.setattr(module.subprocess, 'run', fake_run)
    assert module.main() == 1
    assert calls[-1] == ['cargo', 'test', '--locked', '--offline']
    assert not any(command[:2] == ['cargo', 'clippy'] for command in calls)


def test_differential_executes_fake_cargo_from_crate_without_remote_jobs(tmp_path):
    import json
    import os
    import subprocess
    import sys

    root = tmp_path / 'checkout'
    crate = root / 'packages' / 'tofu-core-rs'
    scripts = crate / 'scripts'
    scripts.mkdir(parents=True)
    (scripts / 'differential.py').write_text(SCRIPT.read_text())
    for name in ('wire', 'stream', 'catalog', 'tool_schema', 'tool_search', 'recorded'):
        (scripts / f'gen_{name}_golden.py').write_text('raise SystemExit(0)\n')
    bin_dir = tmp_path / 'bin'
    bin_dir.mkdir()
    log = tmp_path / 'cargo.jsonl'
    (bin_dir / 'chosen-cargo').write_text(
        f'#!{sys.executable}\n'
        'import json, os, sys\n'
        'with open(os.environ["CALLS"], "a") as f:\n'
        ' f.write(json.dumps({"args": sys.argv[1:], "cwd": os.getcwd()}) + "\\n")\n'
    )
    (bin_dir / 'chosen-cargo').chmod(0o755)
    (bin_dir / 'cargo').write_text(f'#!{sys.executable}\nraise SystemExit("unexpected PATH cargo")\n')
    (bin_dir / 'cargo').chmod(0o755)
    (bin_dir / 'hope').write_text(f'#!{sys.executable}\nraise SystemExit("unexpected Hope")\n')
    (bin_dir / 'hope').chmod(0o755)
    env = {**os.environ, 'PATH': f'{bin_dir}{os.pathsep}{os.environ.get("PATH", "")}',
           'CALLS': str(log), 'CARGO': str(bin_dir / 'chosen-cargo')}
    result = subprocess.run([sys.executable, str(scripts / 'differential.py')], cwd=root,
                            env=env, text=True, capture_output=True)
    assert result.returncode == 0, result.stderr
    assert [json.loads(line) for line in log.read_text().splitlines()] == [
        {'args': ['test', '--locked', '--offline'], 'cwd': str(crate)},
        {'args': ['clippy', '--locked', '--offline', '--all-targets', '--', '-D', 'warnings'],
         'cwd': str(crate)},
        {'args': ['fmt', '--check'], 'cwd': str(crate)},
    ]
    assert 'remote_cargo' not in result.stdout

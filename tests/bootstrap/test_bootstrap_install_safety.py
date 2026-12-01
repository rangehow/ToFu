"""Installer boundaries exercised directly against Rust ``tofu install``."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest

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


@pytest.fixture(scope='module')
def tofu_binary(tmp_path_factory) -> Path:
    from bootstrap_pkg.runtime import resolve_tofu_binary
    try:
        return Path(resolve_tofu_binary(REPO))
    except RuntimeError:
        pass
    cargo = _discover_cargo()
    if cargo is None:
        pytest.skip('`tofu` binary not found and cargo unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-cli-install-safety-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '-p', 'tofu-cli', '--bin', 'tofu'],
        cwd=REPO, check=True, env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return target / 'debug' / 'tofu'


def _write_fake_python(path: Path, log: Path, *, pip_rc: int = 0, js_rc: int = 0, js_err: str = '') -> None:
    path.write_text(
        '#!/usr/bin/env python3\n'
        'import json, sys\n'
        f'log = {str(log)!r}\n'
        'args = sys.argv[1:]\n'
        'if args[:2] == ["-c", "import sys; print(sys.prefix)"]:\n'
        f'    print({str(path.parent)!r})\n'
        '    raise SystemExit(0)\n'
        'with open(log, "a", encoding="utf-8") as fh:\n'
        '    fh.write(json.dumps(args) + "\\n")\n'
        'if args and args[0] == "-c":\n'
        f'    if {js_rc} != 0:\n'
        f'        sys.stderr.write({js_err!r} + "\\n")\n'
        f'        raise SystemExit({js_rc})\n'
        '    print("JavaScript WASM execution and host bridge verified")\n'
        '    raise SystemExit(0)\n'
        'print("bounded redacted tail")\n'
        f'raise SystemExit({pip_rc})\n',
        encoding='utf-8',
    )
    path.chmod(0o755)


def _write_fake_conda(path: Path, log: Path, *, rc: int = 0) -> None:
    path.write_text(
        '#!/usr/bin/env python3\n'
        'import json, sys\n'
        f'with open({str(log)!r}, "a", encoding="utf-8") as fh:\n'
        '    fh.write(json.dumps(["conda", *sys.argv[1:]]) + "\\n")\n'
        'print("conda output")\n'
        f'raise SystemExit({rc})\n',
        encoding='utf-8',
    )
    path.chmod(0o755)


@pytest.fixture
def project_env(tmp_path: Path):
    (tmp_path / 'requirements.txt').write_text(
        'requests>=2.31\nlxml>=5.3\nlxml_html_clean>=0.4\nmcp>=2,<3\n'
        'pip>=1\nsetuptools>=1\nwheel>=1\n',
        encoding='utf-8',
    )
    return tmp_path


@pytest.mark.parametrize('packages', [
    [], ['requests'] * 33,
    ['requests', '--target=/tmp/elsewhere'], ['requests', '-e'],
    ['requests', 'https://example.invalid/pkg.whl'], ['requests', './pkg'],
    ['requests', '/tmp/pkg'], ['requests', r'C:\pkg'],
    ['requests', 'requests @ https://example.invalid/pkg'],
    ['requests', 'conda:postgresql'], ['requests', 'pip>=1'],
    ['requests', 'SETUPTOOLS[extra]==1'], ['requests', 'Wheel!=2'],
    ['requests', 'undeclared-package'], ['requests', 'a' * 257],
    ['requests\n--upgrade'], ['requests;python_version>="3"'],
    ['requests===anything'], ['requests>=garbage'], ['requests[--bad]'],
])
def test_rejects_entire_suggestion_without_spawning(
    tofu_binary: Path, project_env: Path, packages: list[str],
):
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    _write_fake_python(fake_py, log)
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'pip',
            '--project', str(project_env),
            '--python', str(fake_py),
            *packages,
        ],
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    payload = json.loads(res.stdout)
    assert payload['ok'] is False and payload['output']
    assert not log.exists()


@pytest.mark.parametrize('package', [
    'requests', 'requests>=2.31,<3', 'lxml[html_clean]>=5.3',
    'LXML.HTML_CLEAN==0.4', 'requests!=2.0.*', 'requests~=2.31',
    'charset-normalizer', 'black', 'mypy',
])
def test_valid_declared_and_known_packages_use_runner(
    tofu_binary: Path, project_env: Path, package: str,
):
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    _write_fake_python(fake_py, log)
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'pip',
            '--project', str(project_env),
            '--python', str(fake_py),
            package,
        ],
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 0, res.stdout + res.stderr
    payload = json.loads(res.stdout)
    assert payload['ok'] is True
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert calls == [['-m', 'pip', 'install', '--no-input', package]]


def test_inherited_conda_activation_does_not_own_current_interpreter(
    tofu_binary: Path, project_env: Path,
):
    foreign = project_env / 'foreign'
    (foreign / 'conda-meta').mkdir(parents=True)
    log = project_env / 'calls.jsonl'
    fake_conda = project_env / 'fake_conda'
    _write_fake_conda(fake_conda, log)
    env = dict(os.environ, CONDA_PREFIX=str(foreign), CONDA_DEFAULT_ENV='base')
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'conda-deps',
            '--project', str(project_env),
            '--prefix', str(project_env),
            '--conda', str(fake_conda),
        ],
        env=env, capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    assert not log.exists()


@pytest.mark.parametrize('rc', [0, 1, 124, 127])
def test_conda_only_modifies_verified_current_prefix(
    tofu_binary: Path, project_env: Path, rc: int,
):
    (project_env / 'conda-meta').mkdir()
    log = project_env / 'calls.jsonl'
    fake_conda = project_env / 'fake_conda'
    _write_fake_conda(fake_conda, log, rc=rc)
    env = dict(os.environ, CONDA_PREFIX='/unrelated/base', CONDA_DEFAULT_ENV='base')
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'conda-deps',
            '--project', str(project_env),
            '--prefix', str(project_env),
            '--conda', str(fake_conda),
        ],
        env=env, capture_output=True, text=True, timeout=15,
    )
    assert (res.returncode == 0) is (rc == 0)
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert len(calls) == 1
    cmd = calls[0]
    assert cmd[:4] == ['conda', 'install', '-p', str(project_env.resolve())]
    assert not ({'uninstall', 'update', 'config', 'base', '-n'} & set(cmd))


@pytest.mark.parametrize('flow', ['requirements', 'pip', 'mypyc'])
@pytest.mark.parametrize('rc', [0, 124, 127])
def test_all_pip_flows_delegate_and_report_failure(
    tofu_binary: Path, project_env: Path, flow: str, rc: int,
):
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    _write_fake_python(fake_py, log, pip_rc=rc, js_rc=0)
    if flow == 'requirements':
        res = subprocess.run(
            [
                str(tofu_binary), 'install', 'requirements',
                '--project', str(project_env),
                '--python', str(fake_py),
                '--prefix', str(project_env),
            ],
            capture_output=True, text=True, timeout=15,
        )
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        assert '-r' in calls[0]
    elif flow == 'pip':
        res = subprocess.run(
            [
                str(tofu_binary), 'install', 'pip',
                '--project', str(project_env),
                '--python', str(fake_py),
                'requests',
            ],
            capture_output=True, text=True, timeout=15,
        )
        assert json.loads(res.stdout)['ok'] is (rc == 0)
    else:
        res = subprocess.run(
            [
                str(tofu_binary), 'install', 'mypyc',
                '--project', str(project_env),
                '--python', str(fake_py),
            ],
            input="No module named 'abc123__mypyc'",
            capture_output=True, text=True, timeout=15,
        )
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        assert '--force-reinstall' in calls[0] and 'charset-normalizer' in calls[0]
    assert (res.returncode == 0) is (rc == 0)


def test_conda_failure_falls_back_without_preemptive_uninstall(
    tofu_binary: Path, project_env: Path,
):
    (project_env / 'conda-meta').mkdir()
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    fake_conda = project_env / 'conda'
    _write_fake_python(fake_py, log, pip_rc=1)
    _write_fake_conda(fake_conda, log, rc=124)
    env = dict(os.environ, CONDA_EXE=str(fake_conda))
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'requirements',
            '--project', str(project_env),
            '--python', str(fake_py),
            '--prefix', str(project_env),
        ],
        env=env, capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert len(calls) == 2
    assert calls[0][0] == 'conda'
    assert calls[1][:3] == ['-m', 'pip', 'install']
    assert all('uninstall' not in c for c in calls)


def test_requirements_success_does_not_hide_unusable_native_runtime(
    tofu_binary: Path, project_env: Path,
):
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    _write_fake_python(fake_py, log, pip_rc=0, js_rc=1, js_err='missing wasmtime')
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'requirements',
            '--project', str(project_env),
            '--python', str(fake_py),
            '--prefix', str(project_env),
        ],
        capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert len(calls) == 2
    assert calls[0][:3] == ['-m', 'pip', 'install']
    assert calls[1][0] == '-c'


def test_conda_requirements_success_still_requires_runtime_verification(
    tofu_binary: Path, project_env: Path,
):
    (project_env / 'conda-meta').mkdir()
    log = project_env / 'calls.jsonl'
    fake_py = project_env / 'fake_python'
    fake_conda = project_env / 'conda'
    _write_fake_python(fake_py, log, pip_rc=0, js_rc=1, js_err='missing wasmtime')
    _write_fake_conda(fake_conda, log, rc=0)
    env = dict(os.environ, CONDA_EXE=str(fake_conda))
    res = subprocess.run(
        [
            str(tofu_binary), 'install', 'requirements',
            '--project', str(project_env),
            '--python', str(fake_py),
            '--prefix', str(project_env),
        ],
        env=env, capture_output=True, text=True, timeout=15,
    )
    assert res.returncode == 1
    calls = [json.loads(line) for line in log.read_text().splitlines()]
    assert calls[0][0] == 'conda'
    assert calls[1][0] == '-c'

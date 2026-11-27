"""Managed Worker shell caches follow task scratch, never inherited installer caches."""
from __future__ import annotations

import contextlib
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import zipfile
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from lib.project_mod import task_spares, toolchains
from lib.project_mod.run_command import _get_cmd_env, tool_run_command
from lib.tools import tool_cache_retention
from serverctl_pkg import local_placement
from tests.storage.test_local_task_checkouts import create, layout as layout

pytestmark = pytest.mark.unit


@pytest.fixture
def inherited_caches(layout, monkeypatch):
    """Model an installer's cache without touching any real shared directory."""
    parent = layout['tmp'] / 'shared-checkout' / '.tofu-install-cache'
    locations = {'UV_CACHE_DIR': parent / 'uv', 'PIP_CACHE_DIR': parent / 'pip',
                 'XDG_CACHE_HOME': layout['tmp'] / 'shared-xdg',
                 'npm_config_cache': layout['tmp'] / 'shared-npm',
                 'NPM_CONFIG_CACHE': layout['tmp'] / 'shared-npm'}
    for name, path in locations.items():
        path.mkdir(parents=True, exist_ok=True)
        (path / 'sentinel').write_bytes(b'unchanged shared cache\n')
        monkeypatch.setenv(name, str(path))
    home = layout['tmp'] / 'home'
    home.mkdir()
    monkeypatch.setenv('HOME', str(home))
    monkeypatch.setenv('TOFU_MCP_CACHE_DIR', str(layout['tmp'] / 'shared-mcp'))
    monkeypatch.setenv('PYTHONDONTWRITEBYTECODE', '1')
    # Retention is a separate, asynchronous shared-cache operation; observe it
    # instead of allowing an installer test to prune even the synthetic cache.
    prunes = []
    monkeypatch.setattr(tool_cache_retention, 'schedule_prune', prunes.append)
    return parent, locations, home, prunes


def _snapshot(root):
    return {str(path.relative_to(root)): (
        path.lstat().st_mode, path.lstat().st_size, path.lstat().st_mtime_ns,
        path.lstat().st_ctime_ns,
        hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None)
        for path in (root, *root.rglob('*'))}


class _QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def end_headers(self):
        # pip caches only responses whose freshness it can establish; the
        # stock handler sends Last-Modified but no Cache-Control.
        self.send_header('Cache-Control', 'max-age=3600')
        super().end_headers()


@contextlib.contextmanager
def _serving(directory):
    server = ThreadingHTTPServer(('127.0.0.1', 0),
                                 partial(_QuietHandler, directory=str(directory)))
    import threading
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server.server_address[1]
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=10)


def _wheel(directory):
    """A non-secret, local wheel; package managers never need network access."""
    directory.mkdir(parents=True, exist_ok=True)
    wheel = directory / 'workerprobe-1.0-py3-none-any.whl'
    with zipfile.ZipFile(wheel, 'w') as archive:
        archive.writestr('workerprobe/__init__.py', 'MARKER = "task-cache-fixture"\n')
        archive.writestr('workerprobe-1.0.dist-info/METADATA',
                         'Metadata-Version: 2.1\nName: workerprobe\nVersion: 1.0\n')
        archive.writestr('workerprobe-1.0.dist-info/WHEEL',
                         'Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n')
        archive.writestr('workerprobe-1.0.dist-info/RECORD', '')
    wheel.chmod(0o444)
    return wheel


@pytest.mark.skipif(shutil.which('uv') is None, reason='requires the real uv CLI')
def test_real_worker_uv_install_only_populates_task_scratch(layout, inherited_caches):
    shared, _, _, prunes = inherited_caches
    checkout = create(layout)
    scratch = Path(task_spares.checkout_scratch(checkout))
    wheel = _wheel(scratch / 'fixture')
    before = _snapshot(shared)
    command = (f'uv pip install --offline --no-config --no-index --no-deps '
               f'--python {shlex.quote(sys.executable)} --target "$TMPDIR/installed" '
               f'{shlex.quote(str(wheel))}')
    output = tool_run_command(str(checkout), command, environment_root=str(checkout))

    assert '[exit code: 0]' in output, output
    assert (scratch / 'installed/workerprobe/__init__.py').is_file()
    assert _snapshot(shared) == before, 'a Worker modified an inherited installer cache'
    assert any(path.read_text() == 'MARKER = "task-cache-fixture"\n'
               for path in (scratch / 'cache' / 'uv').rglob('workerprobe/__init__.py'))
    assert prunes == [], 'task-local installations must not prune the shared tool cache'


@pytest.mark.skipif(not Path('/usr/bin/python3').is_file(), reason='requires the system Python')
def test_real_worker_pip_download_only_populates_task_scratch(layout, inherited_caches):
    if subprocess.run(['/usr/bin/python3', '-m', 'pip', '--version'],
                      capture_output=True).returncode:
        pytest.skip('the system Python has no pip')
    shared, _, _, _ = inherited_caches
    checkout = create(layout, 'pip-checkout')
    scratch = Path(task_spares.checkout_scratch(checkout))
    wheel = _wheel(scratch / 'pip-fixture')
    package = scratch / 'pip-index' / 'simple' / 'workerprobe'
    package.mkdir(parents=True)
    shutil.copy(wheel, package / wheel.name)
    (package / 'index.html').write_text(
        f'<a href="{wheel.name}">{wheel.name}</a>\n', encoding='utf-8')
    before = _snapshot(shared)

    with _serving(scratch / 'pip-index') as port:
        # The host's system Python has no ensurepip, so the test uses its pip
        # with an explicit scratch --target rather than installing into it.
        command = (
            f'PIP_REQUIRE_VIRTUALENV=0 PIP_CONFIG_FILE=/dev/null /usr/bin/python3 -m pip install '
            f'--disable-pip-version-check --no-input --no-deps --no-build-isolation '
            f'--proxy "" --index-url http://127.0.0.1:{port}/simple '
            f'--trusted-host 127.0.0.1 --target "$TMPDIR/pip-installed" workerprobe')
        output = tool_run_command(str(checkout), command, environment_root=str(checkout))

    assert '[exit code: 0]' in output, output
    assert (scratch / 'pip-installed/workerprobe/__init__.py').is_file()
    assert _snapshot(shared) == before, 'a Worker modified an inherited installer cache'
    assert any(path.suffix == '.body' for path in (scratch / 'cache' / 'pip').rglob('*')), (
        'pip did not use the task cache for its HTTP download')


@pytest.mark.skipif(shutil.which('uv') is None or not Path('/usr/bin/python3').is_file(),
                    reason='requires the real uv CLI and the system Python')
def test_real_worker_uv_venv_with_another_interpreter_keeps_caches_task_local(
        layout, inherited_caches):
    shared, _, _, _ = inherited_caches
    checkout = create(layout, 'other-interpreter')
    scratch = Path(task_spares.checkout_scratch(checkout))
    wheel = _wheel(scratch / 'other-fixture')
    before = _snapshot(shared)
    command = (
        f'uv venv --no-config --python /usr/bin/python3 "$TMPDIR/other-env" && '
        f'uv pip install --offline --no-config --no-index --no-deps '
        f'--python "$TMPDIR/other-env/bin/python" --target "$TMPDIR/other-installed" '
        f'{shlex.quote(str(wheel))}')
    output = tool_run_command(str(checkout), command, environment_root=str(checkout))
    assert '[exit code: 0]' in output, output
    assert (scratch / 'other-installed/workerprobe/__init__.py').is_file()
    assert _snapshot(shared) == before


@pytest.mark.parametrize('placement', ['pooled', 'data-fallback', 'explicit-workspace-root'])
def test_managed_checkout_cache_defaults_and_persistent_paths(
        layout, inherited_caches, monkeypatch, placement):
    _, _, home, _ = inherited_caches
    if placement == 'data-fallback':
        monkeypatch.setattr(local_placement, 'has_free_space', lambda *a, **kw: False)
    elif placement == 'explicit-workspace-root':
        monkeypatch.setenv('TOFU_INTEGRATION_WORKSPACE_DIR', str(layout['tmp'] / 'custom-root'))
    checkout = create(layout, placement)
    persistent = layout['tmp'] / 'persistent-toolchain'
    persistent.mkdir()
    monkeypatch.setattr(toolchains, '_temporary_roots', lambda: [str(layout['tmp'] / 'unrelated-tmp')])
    (checkout / 'tofu.toolchains.json').write_text(json.dumps({
        'version': 1, 'toolchains': {'declared': {
            'location': str(persistent), 'path': ['bin'],
            'env': {'TEXBIN': '{location}/bin', 'UV_PYTHON_INSTALL_DIR': '{location}/python',
                    'UV_TOOL_DIR': '{location}/tools'}, 'install': 'echo install'}}}))
    monkeypatch.delenv('PLAYWRIGHT_BROWSERS_PATH', raising=False)
    environment = _get_cmd_env(str(checkout), project_root=str(checkout))
    scratch = Path(environment['TMPDIR'])

    assert scratch.is_dir() and not scratch.is_relative_to(checkout)
    assert environment['TMP'] == environment['TEMP'] == str(scratch)
    for name, suffix in [('UV_CACHE_DIR', 'uv'), ('PIP_CACHE_DIR', 'pip'),
                         ('npm_config_cache', 'npm'), ('NPM_CONFIG_CACHE', 'npm')]:
        assert environment[name] == str(scratch / 'cache' / suffix)
    assert environment['XDG_CACHE_HOME'] == str(scratch / 'cache')
    assert environment['HOME'] == str(home)
    assert environment['TEXBIN'] == str(persistent / 'bin')
    assert environment['UV_PYTHON_INSTALL_DIR'] == str(persistent / 'python')
    assert environment['UV_TOOL_DIR'] == str(persistent / 'tools')
    assert str(persistent / 'bin') in environment['PATH'].split(os.pathsep)
    if sys.platform.startswith('linux'):
        assert environment['PLAYWRIGHT_BROWSERS_PATH'] == str(layout['tmp'] / 'shared-xdg/ms-playwright')


def test_a_project_declared_persistent_cache_keeps_its_toolchain_path(
        layout, inherited_caches, monkeypatch):
    _, _, _, _ = inherited_caches
    checkout = create(layout, 'declared-cache')
    persistent = layout['tmp'] / 'persistent-cache'
    persistent.mkdir()
    monkeypatch.setattr(toolchains, '_temporary_roots', lambda: [str(layout['tmp'] / 'unrelated-tmp')])
    (checkout / 'tofu.toolchains.json').write_text(json.dumps({
        'version': 1, 'toolchains': {'cache': {
            'location': str(persistent), 'env': {'UV_CACHE_DIR': '{location}/uv',
                                                 'PIP_CACHE_DIR': '{location}/pip'},
            'install': 'echo install'}}}))
    environment = _get_cmd_env(str(checkout), project_root=str(checkout))
    assert environment['UV_CACHE_DIR'] == str(persistent / 'uv')
    assert environment['PIP_CACHE_DIR'] == str(persistent / 'pip')
    assert environment['TMPDIR'] == task_spares.checkout_scratch(checkout)


@pytest.mark.skipif(shutil.which('uv') is None, reason='requires the real uv CLI')
@pytest.mark.parametrize('home', ['outside', 'checkout', 'unset'])
def test_real_worker_uv_install_does_not_write_home(
        layout, inherited_caches, monkeypatch, home):
    shared, _, _, _ = inherited_caches
    checkout = create(layout, f'real-home-{home}')
    if home == 'checkout':
        monkeypatch.setenv('HOME', str(checkout))
    elif home == 'unset':
        monkeypatch.delenv('HOME', raising=False)
    scratch = Path(task_spares.checkout_scratch(checkout))
    wheel = _wheel(scratch / 'home-fixture')
    before_shared = _snapshot(shared)
    before_home = _snapshot(Path(os.environ['HOME'])) if home != 'unset' else None
    command = (f'uv pip install --offline --no-config --no-index --no-deps '
               f'--python {shlex.quote(sys.executable)} --target "$TMPDIR/home-installed" '
               f'{shlex.quote(str(wheel))}')
    output = tool_run_command(str(checkout), command, environment_root=str(checkout))
    assert '[exit code: 0]' in output, output
    assert _snapshot(shared) == before_shared
    if before_home is not None:
        assert _snapshot(Path(os.environ['HOME'])) == before_home, 'uv wrote into HOME'


@pytest.mark.parametrize('home', ['outside', 'checkout', 'unset'])
def test_task_caches_do_not_depend_on_home(layout, inherited_caches, monkeypatch, home):
    checkout = create(layout, f'home-{home}')
    if home == 'checkout':
        monkeypatch.setenv('HOME', str(checkout))
    elif home == 'unset':
        monkeypatch.delenv('HOME', raising=False)
    environment = _get_cmd_env(str(checkout), project_root=str(checkout))
    scratch = Path(task_spares.checkout_scratch(checkout))
    assert environment['TMPDIR'] == str(scratch)
    for key in ('UV_CACHE_DIR', 'PIP_CACHE_DIR', 'XDG_CACHE_HOME', 'npm_config_cache'):
        assert Path(environment[key]).is_relative_to(scratch), key


def test_concurrent_task_worktrees_have_distinct_stable_scratch(layout, inherited_caches):
    first, second = create(layout, 'first'), create(layout, 'second')
    with ThreadPoolExecutor(max_workers=4) as pool:
        values = list(pool.map(lambda checkout: _get_cmd_env(str(checkout), project_root=str(checkout)),
                               [first, second, first, second]))
    scratch = [Path(environment['TMPDIR']) for environment in values]
    assert scratch[0] == scratch[2] and scratch[1] == scratch[3]
    assert scratch[0] != scratch[1]
    assert values[0]['UV_CACHE_DIR'] != values[1]['UV_CACHE_DIR']
    assert values[0]['PIP_CACHE_DIR'] != values[1]['PIP_CACHE_DIR']


@pytest.mark.skipif(shutil.which('uv') is None, reason='requires the real uv CLI')
def test_concurrent_real_uv_installs_keep_each_workers_cache_private(layout, inherited_caches):
    shared, _, _, _ = inherited_caches
    checkouts = [create(layout, 'parallel-a'), create(layout, 'parallel-b')]
    wheels = [_wheel(Path(task_spares.checkout_scratch(checkout)) / 'fixture')
              for checkout in checkouts]
    before = _snapshot(shared)

    def install(index):
        checkout, wheel = checkouts[index % 2], wheels[index % 2]
        command = (f'uv pip install --offline --no-config --no-index --no-deps '
                   f'--python {shlex.quote(sys.executable)} '
                   f'--target "$TMPDIR/parallel-{index}" {shlex.quote(str(wheel))}')
        return tool_run_command(str(checkout), command, environment_root=str(checkout))

    with ThreadPoolExecutor(max_workers=4) as pool:
        outputs = list(pool.map(install, range(4)))
    assert all('[exit code: 0]' in output for output in outputs), outputs
    for index, checkout in enumerate(checkouts * 2):
        assert (Path(task_spares.checkout_scratch(checkout)) / f'parallel-{index}/workerprobe').is_dir()
    assert _snapshot(shared) == before


def test_a_managed_checkout_cannot_silently_use_shared_cache_if_scratch_fails(
        layout, inherited_caches, monkeypatch):
    checkout = create(layout)
    monkeypatch.setattr(local_placement, 'ensure_private_directory',
                        lambda path: (_ for _ in ()).throw(PermissionError('scratch unavailable')))
    output = tool_run_command(str(checkout), 'echo must-not-run', environment_root=str(checkout))
    assert 'Error starting command' in output and 'scratch unavailable' in output
    assert '\nmust-not-run\n' not in output

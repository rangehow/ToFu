"""Rust server entrypoint shim contracts.

The Python Quart application is retired. ``server.py`` and
``bootstrap_pkg.server_entry`` are exec shims for ``tofu-server serve``; these
tests pin the retained CLI spelling, the TLS refusal, and that no Python
manager handoff survives.
"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

import pytest

from bootstrap_pkg import server_entry

pytestmark = pytest.mark.unit
ROOT = Path(__file__).parents[2]


def _entry_environment():
    environment = os.environ.copy()
    for key in ('TOFU_SERVER_WORKER', '_TOFU_VIA_BOOTSTRAP', 'TOFU_RUN_SERVER',
                '_TOFU_REEXEC_PORT'):
        environment.pop(key, None)
    return environment


@pytest.mark.parametrize('args,code,output', [
    (['--help'], 0, 'Starts the Rust tofu-server composition'),
    (['--version'], 0, 'Tofu '),
    (['--unknown-option'], 2, 'unsupported server option'),
])
def test_real_entry_diagnostics_do_not_import_application(tmp_path, args, code, output):
    """Help/version/argument errors stay in the shim and never import lib."""
    (tmp_path / 'sitecustomize.py').write_text(
        "import sys\n"
        "class RejectApplication:\n"
        " def find_spec(self, fullname, *args):\n"
        "  if fullname == 'lib' or fullname.startswith('lib.'):\n"
        "   raise RuntimeError('application imported before shim exit')\n"
        "sys.meta_path.insert(0, RejectApplication())\n")
    environment = _entry_environment()
    environment['PYTHONPATH'] = str(tmp_path)
    result = subprocess.run([sys.executable, str(ROOT / 'server.py'), *args],
                            cwd=tmp_path, env=environment, capture_output=True,
                            text=True, timeout=15)
    assert result.returncode == code, result.stdout + result.stderr
    assert output.lower() in (result.stdout + result.stderr).lower()


def test_server_argv_keeps_the_historical_cli_spelling():
    import server as shim

    assert shim.server_argv([], environ={}) == ['serve', '--listen', '0.0.0.0:15000']
    assert shim.server_argv(['--host', '0.0.0.0', '--port', '16000'], environ={}) == [
        'serve', '--listen', '0.0.0.0:16000']
    assert shim.server_argv(['--listen=127.0.0.1:17000', '--no-tls'], environ={}) == [
        'serve', '--listen', '127.0.0.1:17000']


def test_tls_options_are_refused_instead_of_silently_downgrading():
    import server as shim

    with pytest.raises(ValueError, match='TLS'):
        shim.server_argv(['--certfile', 'cert.pem', '--keyfile', 'key.pem'])


def test_main_execs_the_rust_server_without_a_python_handoff(monkeypatch):
    import server as shim

    executed = []
    monkeypatch.setattr(shim, 'resolve_server_binary', lambda: '/opt/tofu-server')
    monkeypatch.setattr(shim.os, 'execv',
                        lambda binary, argv: executed.append((binary, argv)))
    monkeypatch.delenv('BIND_HOST', raising=False)
    monkeypatch.delenv('PORT', raising=False)
    assert shim.main(['--port', '18000']) == 127
    assert executed == [('/opt/tofu-server', [
        '/opt/tofu-server', 'serve', '--listen', '0.0.0.0:18000'])]


def test_server_entry_delegate_execs_the_rust_server(monkeypatch):
    import server as shim

    executed = []
    monkeypatch.setattr(shim, 'resolve_server_binary', lambda: '/opt/tofu-server')
    monkeypatch.setattr(shim, 'server_argv', lambda args: ['serve', '--listen', 'x:1'])
    monkeypatch.setattr(server_entry.os, 'execv',
                        lambda binary, argv: executed.append((binary, argv)))
    with pytest.raises(SystemExit) as exited:
        server_entry.delegate_server_start([])
    assert exited.value.code == 127
    assert executed == [('/opt/tofu-server', [
        '/opt/tofu-server', 'serve', '--listen', 'x:1'])]


def test_asgi_application_is_retired():
    with pytest.raises(RuntimeError, match='asgi.py is retired'):
        import asgi  # noqa: F401

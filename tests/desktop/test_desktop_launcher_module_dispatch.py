"""Frozen internal children dispatch through the launcher, not server mode.

A PyInstaller onedir bundle has no standalone python.exe, so the storage
supervisor launches its sidecar as ``[sys.executable, '-m',
'lib.storage_authority_sql']``. In frozen mode sys.executable is Tofu.exe; the
child inherits TOFU_RUN_SERVER=1 from the server process. Without an explicit
``-m`` branch the launcher runs server.py, which rejects ``-m`` as an
unsupported option and the storage sidecar never becomes ready.
"""

from __future__ import annotations

import sys

import pytest

from desktop import launcher

pytestmark = pytest.mark.unit


def test_frozen_dash_m_dispatches_the_module_before_server_mode(monkeypatch):
    calls = []
    monkeypatch.setattr(sys, 'frozen', True, raising=False)
    monkeypatch.setattr(sys, 'argv',
                        ['Tofu.exe', '-m', 'lib.storage_authority_sql',
                         '--flag', 'value'])
    monkeypatch.setenv('TOFU_RUN_SERVER', '1')
    monkeypatch.setattr('runpy.run_module',
                        lambda module, run_name=None: calls.append(
                            (module, run_name, list(sys.argv))))

    launcher.main()

    assert calls == [(
        'lib.storage_authority_sql', '__main__',
        ['lib.storage_authority_sql', '--flag', 'value'])]


def test_source_dash_m_is_not_intercepted(monkeypatch):
    """Only the frozen bundle needs this alias; a source launch keeps its argv."""
    calls = []
    monkeypatch.delattr(sys, 'frozen', raising=False)
    monkeypatch.setattr(sys, 'argv', ['launcher.py', '-m', 'example'])
    monkeypatch.delenv('TOFU_RUN_SERVER', raising=False)
    monkeypatch.delenv('TOFU_SMOKE', raising=False)
    monkeypatch.delenv('TOFU_PLAYWRIGHT_INSTALL', raising=False)
    monkeypatch.setattr('runpy.run_module',
                        lambda module, run_name=None: calls.append(module))
    # Stop before the GUI path; the -m branch must not be what runs.
    monkeypatch.setattr(launcher, '_find_free_port',
                        lambda: (_ for _ in ()).throw(RuntimeError('gui path')))
    with pytest.raises(RuntimeError, match='gui path'):
        launcher.main()
    assert calls == []

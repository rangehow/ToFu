"""Per-user startup entries delegate to Rust ``tofu-node autostart``."""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
from types import SimpleNamespace

import pytest

from desktop import autostart
from lib.desktop_wire import node_protocol
from tests.support.tofu_node import node_binary as built_node_binary
from tests.support.tofu_node import node_command as built_node_command

pytestmark = pytest.mark.unit


@pytest.fixture
def desktop_home(tmp_path, monkeypatch):
    binary = str(built_node_binary())
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: binary if explicit is None else str(explicit),
    )
    monkeypatch.setenv('HOME', str(tmp_path))
    monkeypatch.setenv('XDG_CONFIG_HOME', str(tmp_path / 'config'))
    monkeypatch.setattr(autostart, 'sys', SimpleNamespace(
        platform='linux', executable='/opt/Tofu space/TofuRemote', frozen=True))
    return tmp_path


def _linux_entry(home: Path) -> Path:
    return home / 'config/autostart/tofu-agent.desktop'


def test_linux_publish_reinstall_and_disable(desktop_home):
    assert autostart.supported() and not autostart.enabled()
    autostart.apply(True)
    path = _linux_entry(desktop_home)
    content = path.read_text(encoding='utf-8')
    assert 'Exec="/opt/Tofu space/TofuRemote"' in content
    assert 'Terminal=false' in content
    assert path.stat().st_mode & 0o777 == 0o600
    autostart.apply(True)
    assert path.read_text(encoding='utf-8') == content
    assert autostart.enabled()
    autostart.apply(False)
    autostart.apply(False)
    assert not autostart.enabled()


def test_source_startup_launches_the_desktop_app(desktop_home, monkeypatch):
    monkeypatch.setattr(autostart.sys, 'frozen', False)
    autostart.apply(True)
    assert '"-m" "desktop.launcher"' in _linux_entry(desktop_home).read_text(encoding='utf-8')


def test_failed_publication_preserves_previous_entry(desktop_home):
    autostart.apply(True)
    path = _linux_entry(desktop_home)
    old = path.read_bytes()
    path.parent.chmod(0o500)
    try:
        if os.geteuid() == 0:
            pytest.skip('root ignores directory read-only mode')
        with pytest.raises(OSError):
            autostart.apply(True)
    finally:
        path.parent.chmod(0o700)
    assert path.read_bytes() == old
    assert list(path.parent.iterdir()) == [path]


def test_symlink_and_relative_config_refused(desktop_home, monkeypatch):
    target = _linux_entry(desktop_home)
    target.parent.mkdir(parents=True)
    other = desktop_home / 'unrelated'
    other.write_text('keep', encoding='utf-8')
    target.symlink_to(other)
    with pytest.raises(ValueError, match='symlink'):
        autostart.apply(True)
    with pytest.raises(ValueError, match='symlink'):
        autostart.apply(False)
    assert other.read_text(encoding='utf-8') == 'keep'
    monkeypatch.setenv('XDG_CONFIG_HOME', 'relative')
    with pytest.raises(ValueError, match='absolute'):
        autostart.apply(True)


def test_desktop_exec_escapes_both_layers(desktop_home, monkeypatch):
    monkeypatch.setattr(autostart.sys, 'executable', '/opt/a$`"%\\b/TofuRemote')
    autostart.apply(True)
    content = _linux_entry(desktop_home).read_text(encoding='utf-8')
    assert '\\\\$' in content and '\\\\`' in content and '\\\\"' in content
    assert '%%' in content and '\\\\\\\\b' in content
    monkeypatch.setattr(autostart.sys, 'executable', '/opt/invalid\npath')
    old = content
    with pytest.raises(ValueError, match='newline'):
        autostart.apply(True)
    assert _linux_entry(desktop_home).read_text(encoding='utf-8') == old


def test_autostart_cli_json_status_enable_disable_round_trip(tmp_path):
    env = dict(os.environ, HOME=str(tmp_path), XDG_CONFIG_HOME=str(tmp_path / 'xdg'))
    status0 = subprocess.run(
        built_node_command('autostart', '--status', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    data0 = json.loads(status0.stdout)
    assert data0['supported'] is True and data0['enabled'] is False

    enabled = subprocess.run(
        built_node_command('autostart', '--enable', '--app-path', '/opt/Tofu/Tofu', '--cwd', '/opt/Tofu', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    data1 = json.loads(enabled.stdout)
    assert data1['enabled'] is True
    assert Path(data1['entry']).is_file()

    disabled = subprocess.run(
        built_node_command('autostart', '--disable', '--json'),
        env=env, capture_output=True, text=True, check=True, timeout=15,
    )
    data2 = json.loads(disabled.stdout)
    assert data2['enabled'] is False
    assert not Path(data1['entry']).exists()


def test_autostart_fails_closed_when_rust_binary_absent(desktop_home, monkeypatch):
    monkeypatch.setattr(node_protocol, 'node_binary', lambda _explicit=None: None)
    with pytest.raises(node_protocol.RustNodeBinaryError, match='packages/tofu-node'):
        autostart.enabled()
    with pytest.raises(node_protocol.RustNodeBinaryError, match='packages/tofu-node'):
        autostart.apply(True)


def test_autostart_unsupported_platform_refused(desktop_home, monkeypatch):
    monkeypatch.setattr(autostart.sys, 'platform', 'freebsd14')
    assert not autostart.supported()
    assert not autostart.enabled()
    with pytest.raises(ValueError, match='unsupported'):
        autostart.apply(True)

"""Per-user login startup of the Tofu desktop app, delegated to Rust ``tofu-node``."""
from __future__ import annotations

from pathlib import Path
import sys

from lib.desktop_agent.host_identity import _run_node_json

RUN_KEY = r'Software\Microsoft\Windows\CurrentVersion\Run'
RUN_VALUE = 'TofuAgent'
LABEL = 'com.tofu.agent'


def supported() -> bool:
    return sys.platform.startswith(('win', 'linux')) or sys.platform == 'darwin'


def _argv() -> list[str]:
    return [sys.executable] if getattr(sys, 'frozen', False) else [sys.executable, '-m', 'desktop.launcher']


def _run_autostart(*flags: str) -> dict:
    return _run_node_json('autostart', *flags, '--json', error_cls=OSError)


def enabled() -> bool:
    return supported() and bool(_run_autostart('--status').get('enabled'))


def apply(choice: bool) -> None:
    """Publish or remove login startup atomically via Rust ``tofu-node autostart``."""
    if not supported():
        raise ValueError('Login startup is unsupported on this platform')
    if not choice:
        _run_autostart('--disable')
        return
    argv = _argv()
    flags = ['--enable', '--app-path', argv[0]]
    for arg in argv[1:]:
        flags.extend(['--arg', arg])
    flags.extend(['--cwd', str(Path(__file__).resolve().parents[1])])
    _run_autostart(*flags)

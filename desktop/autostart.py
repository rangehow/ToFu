"""Per-user login startup of the Tofu desktop app, delegated to Rust ``tofu-node``.

No GUI/server imports or service process ownership. All OS-specific autostart
handling (Linux XDG `.desktop`, macOS LaunchAgent `.plist`, Windows registry
`Run` key) lives in ``packages/tofu-node/src/autostart.rs`` and is invoked via
``tofu-node autostart``.
"""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys

from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_command

RUN_KEY = r'Software\Microsoft\Windows\CurrentVersion\Run'
RUN_VALUE = 'TofuAgent'
LABEL = 'com.tofu.agent'


def supported() -> bool:
    return sys.platform.startswith(('win', 'linux')) or sys.platform == 'darwin'


def _argv() -> list[str]:
    if getattr(sys, 'frozen', False):
        return [sys.executable]
    return [sys.executable, '-m', 'desktop.launcher']


def _run_autostart(*flags: str) -> dict:
    cmd = node_command('autostart', *flags, '--json')
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node '
            'or place tofu-node on PATH.'
        )
    kwargs = dict(
        capture_output=True,
        text=True,
        encoding='utf-8',
        errors='replace',
        timeout=15,
        check=False,
    )
    if sys.platform.startswith('win'):
        kwargs['creationflags'] = getattr(subprocess, 'CREATE_NO_WINDOW', 0)
    proc = subprocess.run(cmd, **kwargs)
    try:
        payload = json.loads(proc.stdout.strip()) if proc.stdout.strip() else {}
    except ValueError:
        payload = {}
    if proc.returncode != 0:
        message = str(payload.get('error') or proc.stderr.strip() or f'exit {proc.returncode}')
        if payload.get('error_kind') == 'value':
            raise ValueError(message)
        raise OSError(message)
    return payload


def enabled() -> bool:
    if not supported():
        return False
    return bool(_run_autostart('--status').get('enabled'))


def apply(choice: bool) -> None:
    """Publish or remove login startup atomically via Rust ``tofu-node autostart``."""
    if not supported():
        raise ValueError('Login startup is unsupported on this platform')
    if not choice:
        _run_autostart('--disable')
        return
    argv = _argv()
    cwd = str(Path(__file__).resolve().parents[1])
    flags = ['--enable', '--app-path', argv[0]]
    for arg in argv[1:]:
        flags.extend(['--arg', arg])
    flags.extend(['--cwd', cwd])
    _run_autostart(*flags)

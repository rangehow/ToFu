"""Build a bounded, sanitized Tofu support bundle without requiring the server."""
from __future__ import annotations

import os
from pathlib import Path
import platform
import shutil
import sys
from typing import Any

from serverctl_pkg._rust_bridge import call as _rust_call
from tofu_dotenv import MAX_DOTENV_BYTES, parse_dotenv

SCHEMA, REDACTED = 'tofu.support-bundle/v1', '<redacted>'
MAX_LOG_BYTES, MAX_TOTAL_LOG_BYTES, MAX_ENV_BYTES = 256 * 1024, 512 * 1024, MAX_DOTENV_BYTES
MAX_LOG_LINES, MAX_LOG_FILES = 1000, 12

sanitize_text = lambda value: str(_rust_call('serverctl_sb_sanitize_text', {'text': str(value)})['text'])
sanitize_value = lambda value, *, key='': _rust_call('serverctl_sb_sanitize_value', {'value': value, 'key': str(key)}, sanitize=True)['value']
write_support_bundle = lambda path, bundle: Path(_rust_call('serverctl_sb_write', {'path': os.fspath(path), 'bundle': bundle}, sanitize=True)['path'])


def build_support_bundle(project: str | os.PathLike[str], doctor_report: dict, *, lines: int = 200, include_logs: bool = True) -> dict[str, Any]:
    root = Path(project).resolve()
    log_dirs = [root / 'logs']
    if explicit := os.environ.get('TOFU_DATA_DIR'):
        exp = Path(os.path.expandvars(os.path.expanduser(explicit)))
        log_dirs.append((exp.parent if exp.name == 'data' else exp) / 'logs')
    base = (Path(os.environ.get('LOCALAPPDATA') or Path.home()) / 'Tofu' if sys.platform.startswith('win')
            else Path.home() / 'Library/Application Support/Tofu' if sys.platform == 'darwin'
            else Path(os.environ.get('XDG_DATA_HOME') or Path.home() / '.local/share') / 'Tofu')
    log_dirs.append(base / 'logs')
    dotenv_path = root / '.env'
    try:
        if dotenv_path.stat().st_size > MAX_ENV_BYTES:
            dotenv: dict[str, Any] = {'dotenv_present': False, 'dotenv_error': f'file exceeds {MAX_ENV_BYTES} bytes'}
        else:
            dotenv = {'dotenv_present': True, 'dotenv_values': parse_dotenv('\n'.join(dotenv_path.read_text(encoding='utf-8', errors='replace').splitlines()))}
    except FileNotFoundError:
        dotenv = {'dotenv_present': False}
    except OSError as exc:
        dotenv = {'dotenv_present': True, 'dotenv_error': str(exc)}
    try:
        u = shutil.disk_usage(root)
        disk: dict[str, Any] = {'totalBytes': u.total, 'usedBytes': u.used, 'freeBytes': u.free}
    except OSError as exc:
        disk = {'error': str(exc)}
    return _rust_call('serverctl_sb_build', {
        'project': str(root), 'doctor_report': doctor_report, 'lines': int(lines), 'include_logs': bool(include_logs),
        'log_dirs': [str(p) for p in log_dirs], 'disk': disk, **dotenv,
        'runtime': {'python': sys.version.splitlines()[0], 'executable': sys.executable,
                    'platform': platform.platform(), 'machine': platform.machine(), 'pid': os.getpid()},
    }, sanitize=True)

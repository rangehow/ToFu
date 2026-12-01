"""Persistent JSON-lines bridge to the pure-Rust `tofu-scheduler-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit programmatic override via `set_cli_bin(path)`.
  2. `tofu-scheduler-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/scheduler/_bin/tofu-scheduler-cli`).
  4. Package build outputs (`packages/tofu-scheduler/target/release|debug/tofu-scheduler-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-scheduler-cli`
     into a cached temp target directory when `cargo` and `packages/tofu-scheduler/Cargo.toml`
     are present.

Fails closed with `RuntimeError` if no Rust binary is available — there is no
duplicate Python fallback implementation.
"""

from __future__ import annotations

import atexit
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any

from lib.log import get_logger

logger = get_logger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / 'packages' / 'tofu-scheduler'
_BIN_NAME = 'tofu-scheduler-cli.exe' if sys.platform == 'win32' else 'tofu-scheduler-cli'

_lock = threading.Lock()
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_proc: subprocess.Popen | None = None
_next_req_id = 0


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _rust_sources_mtime() -> float:
    latest = 0.0
    for candidate in (_RUST_DIR / 'Cargo.toml', _RUST_DIR / 'Cargo.lock'):
        if candidate.is_file():
            latest = max(latest, candidate.stat().st_mtime)
    src_dir = _RUST_DIR / 'src'
    if src_dir.is_dir():
        for path in src_dir.rglob('*.rs'):
            latest = max(latest, path.stat().st_mtime)
    return latest


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-scheduler-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ''
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    if _cached_auto_bin and _is_exec(Path(_cached_auto_bin)):
        return _cached_auto_bin
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    cache_dir = Path(tempfile.gettempdir()) / 'tofu-scheduler-cli-rust-cache'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_exec(candidate) and candidate.stat().st_mtime >= _rust_sources_mtime():
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(cache_dir)
    proc = subprocess.run(
        [
            cargo, 'build', '--locked', '--offline', '--no-default-features',
            '--bin', 'tofu-scheduler-cli',
        ],
        cwd=str(_RUST_DIR),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0 and _is_exec(candidate):
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    logger.warning('[SchedulerRustBridge] cargo build failed (rc=%s): %s',
                   proc.returncode, (proc.stderr or '')[-400:])
    return ''


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-scheduler-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-scheduler-cli binary is not executable: {_explicit_bin!r}')
    on_path = shutil.which('tofu-scheduler-cli')
    if on_path and _is_exec(Path(on_path)):
        return on_path
    for candidate in (
        _PKG_DIR / '_bin' / _BIN_NAME,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_exec(candidate):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        'Rust tofu-scheduler-cli binary not found on PATH or in '
        'packages/tofu-scheduler/target')


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin
    proc = _daemon_proc
    _daemon_proc = None
    _daemon_bin = ''
    if proc is not None:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin
    binary = resolve_cli_bin()
    if _daemon_proc is not None and _daemon_proc.poll() is None and _daemon_bin == binary:
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, 'jsonl'],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding='utf-8',
        bufsize=1,
    )
    _daemon_bin = binary
    return _daemon_proc


def _raise_rpc_error(resp: dict[str, Any], op: str) -> None:
    error_type = resp.get('error_type') or 'ValueError'
    message = str(resp.get('error') or f'Rust op {op} failed')
    if error_type == 'SchedulerRefused':
        from lib.scheduler.authority import SchedulerRefused
        raise SchedulerRefused(str(resp.get('code') or 'scheduler_refused'), message)
    if error_type == 'TypeError':
        raise TypeError(message)
    if error_type == 'KeyError':
        raise KeyError(message)
    if error_type == 'RuntimeError':
        raise RuntimeError(message)
    if error_type == 'PermissionError':
        raise PermissionError(message)
    if error_type == 'AttributeError':
        raise AttributeError(message)
    if error_type == 'JSONDecodeError':
        raise json.JSONDecodeError(message, '', 0)
    raise ValueError(message)


def call(op: str, payload: dict[str, Any] | None = None) -> Any:
    """Execute one pure-Rust `tofu-scheduler-cli jsonl` operation."""
    global _next_req_id
    with _lock:
        _next_req_id += 1
        req_id = _next_req_id
        line = json.dumps(
            {'id': req_id, 'op': op, 'payload': payload or {}},
            ensure_ascii=False,
        )
        # Validate UTF-8 so lone surrogates fail fast like PyO3 string conversion.
        line.encode('utf-8')
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                proc.stdin.write(line + '\n')
                proc.stdin.flush()
                raw = proc.stdout.readline()
            except (BrokenPipeError, OSError):
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise
            if not raw:
                _close_daemon_locked()
                if attempt == 0:
                    continue
                raise RuntimeError(f'tofu-scheduler-cli exited while executing op={op}')
            resp = json.loads(raw)
            if not resp.get('ok'):
                _raise_rpc_error(resp, op)
            return resp.get('result')
    raise RuntimeError(f'tofu-scheduler-cli failed for op={op}')


bridge = sys.modules[__name__]

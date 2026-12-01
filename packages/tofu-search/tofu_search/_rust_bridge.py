"""Persistent JSON-lines bridge to the pure-Rust `tofu-search-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)` or `SearchConfig.cli_bin` (`configure(cli_bin=...)`).
  2. `tofu-search-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`tofu_search/_bin/tofu-search-cli`).
  4. Package build outputs (`rust/target/release/tofu-search-cli`, `debug/tofu-search-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-search-cli`
     into a cached temp target directory when `cargo` and `rust/Cargo.toml` are present.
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

from tofu_search.config import get_config
from tofu_search.log import get_logger

logger = get_logger(__name__)

_PKG_DIR = Path(__file__).resolve().parent
_RUST_DIR = _PKG_DIR.parent / 'rust'
_BIN_NAME = 'tofu-search-cli.exe' if sys.platform == 'win32' else 'tofu-search-cli'

_lock = threading.Lock()
_explicit_bin: str = ''
_cached_auto_bin: str = ''
_daemon_bin: str = ''
_daemon_proc: subprocess.Popen | None = None
_next_req_id = 0


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-search-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / 'tofu-search-cli-rust-cache'
    candidate = cache_dir / 'debug' / _BIN_NAME
    if _is_exec(candidate):
        _cached_auto_bin = str(candidate)
        return _cached_auto_bin
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(cache_dir)
    proc = subprocess.run(
        [
            cargo, 'build', '--locked', '--offline', '--no-default-features',
            '--bin', 'tofu-search-cli',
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
    logger.warning('[RustBridge] cargo build failed (rc=%s): %s',
                   proc.returncode, (proc.stderr or '')[-400:])
    return ''


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-search-cli` executable path."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Explicit tofu-search-cli binary is not executable: {_explicit_bin!r}')
    cfg_bin = (getattr(get_config(), 'cli_bin', '') or '').strip()
    if cfg_bin:
        p = Path(cfg_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f'Configured SearchConfig.cli_bin is not executable: {cfg_bin!r}')
    on_path = shutil.which('tofu-search-cli')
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
        'Rust tofu-search-cli binary not found on PATH or in packages/tofu-search/rust/target'
    )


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


def call(op: str, payload: dict):
    """Execute one Rust `tofu-search-cli jsonl` operation and return its result."""
    global _next_req_id
    with _lock:
        _next_req_id += 1
        req_id = _next_req_id
        line = json.dumps({'id': req_id, 'op': op, 'payload': payload}, ensure_ascii=False)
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
                raise RuntimeError(f'tofu-search-cli exited while executing op={op}')
            resp = json.loads(raw)
            if not resp.get('ok'):
                raise ValueError(resp.get('error') or f'Rust op {op} failed')
            return resp.get('result')
    raise RuntimeError(f'tofu-search-cli failed for op={op}')


bridge = sys.modules[__name__]

"""Persistent JSON-lines bridge to the pure-Rust `tofu-swarm-cli`.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)`.
  2. `tofu-swarm-cli` on `PATH` (`shutil.which`).
  3. Repo/package build outputs (`lib/swarm/_bin/`,
     `packages/tofu-swarm/target/{release,debug}/`).
  4. Automatic offline `cargo build --locked --offline --bin tofu-swarm-cli`
     into a cached temp target directory when `cargo` and `Cargo.toml` exist.

Fails closed with `RuntimeError` if no Rust binary is available; there is no
pure-Python fallback engine.
"""

from __future__ import annotations

import atexit
try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any

_PKG_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _PKG_DIR.parents[1]
_RUST_DIR = _REPO_ROOT / "packages" / "tofu-swarm"
_BIN_NAME = (
    "tofu-swarm-cli.exe" if sys.platform == "win32" else "tofu-swarm-cli"
)

_lock = threading.Lock()
_explicit_bin: str = ""
_cached_auto_bin: str = ""
_daemon_bin: str = ""
_daemon_proc: subprocess.Popen | None = None
_daemon_epoch = 0
_next_req_id = 0
_pending_drops: list[tuple[str, dict[str, Any], int]] = []


def defer_drop(op_name: str, payload: dict[str, Any], epoch: int) -> None:
    """Queue a stateful Rust handle drop without acquiring locks (safe from __del__)."""
    _pending_drops.append((op_name, payload, epoch))


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _is_fresh(path: Path, sources_mtime: float) -> bool:
    if not _is_exec(path):
        return False
    if sources_mtime <= 0.0:
        return True
    try:
        return path.stat().st_mtime >= sources_mtime
    except OSError:
        return False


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


def _find_fresh_cached_binary(cache_dir: Path, sources_mtime: float) -> str:
    for profile in ('release', 'debug'):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    return ''


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-swarm-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ""
        _close_daemon_locked()


def _auto_build_cli() -> str:
    global _cached_auto_bin
    sources_mtime = _rust_sources_mtime()
    if _cached_auto_bin:
        if _is_fresh(Path(_cached_auto_bin), sources_mtime):
            return _cached_auto_bin
        _cached_auto_bin = ''
    cargo = shutil.which('cargo')
    if not cargo or not (_RUST_DIR / 'Cargo.toml').is_file():
        return ''
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode('utf-8')).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-swarm-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-swarm-cli-build.lock'
    debug_candidate = cache_dir / 'debug' / _BIN_NAME
    with lock_path.open('a+', encoding='utf-8') as lock_file:
        if fcntl is not None:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
            if fresh:
                _cached_auto_bin = fresh
                return _cached_auto_bin
            proc = subprocess.run(
                [
                    cargo,
                    'build',
                    '--locked',
                    '--offline',
                    '--no-default-features',
                    '--target-dir',
                    str(cache_dir),
                    '--bin',
                    'tofu-swarm-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-swarm-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-swarm-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-swarm-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _PKG_DIR / '_bin' / _BIN_NAME
    for candidate in (
        bundled,
        _RUST_DIR / 'target' / 'release' / _BIN_NAME,
        _RUST_DIR / 'target' / 'debug' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'release' / _BIN_NAME,
        _REPO_ROOT / 'target' / 'debug' / _BIN_NAME,
    ):
        if _is_fresh(candidate, sources_mtime):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    if shutil.which('cargo') is None:
        if on_path and _is_exec(Path(on_path)):
            return on_path
        if _is_exec(bundled):
            return str(bundled)
    raise RuntimeError(
        'Rust tofu-swarm-cli binary not found on PATH or in '
        'packages/tofu-swarm/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin
    proc = _daemon_proc
    _daemon_proc = None
    _daemon_bin = ""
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
    global _daemon_proc, _daemon_bin, _daemon_epoch
    binary = resolve_cli_bin()
    if (
        _daemon_proc is not None
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
    ):
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, "jsonl"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    _daemon_bin = binary
    _daemon_epoch += 1
    return _daemon_proc


def daemon_epoch() -> int:
    with _lock:
        _ensure_daemon_locked()
        return _daemon_epoch


def _drain_drops_locked(proc: subprocess.Popen) -> None:
    global _next_req_id
    if not _pending_drops or proc.stdin is None or proc.stdout is None:
        return
    # Swap out pending drops atomically so GC during drain never loses items.
    batch = _pending_drops[:]
    del _pending_drops[:len(batch)]
    for drop_op, drop_payload, drop_epoch in batch:
        if drop_epoch != _daemon_epoch:
            continue
        _next_req_id += 1
        try:
            req = json.dumps(
                {"id": _next_req_id, "op": drop_op, "payload": drop_payload},
                ensure_ascii=False,
                allow_nan=False,
            )
            proc.stdin.write(req + "\n")
            proc.stdin.flush()
            proc.stdout.readline()
        except Exception:
            break


def call(op_name: str, payload: dict[str, Any]) -> Any:
    """Execute one Rust `tofu-swarm-cli jsonl` RPC operation."""
    global _next_req_id
    with _lock:
        _next_req_id += 1
        req_id = _next_req_id
        line = json.dumps(
            {"id": req_id, "op": op_name, "payload": payload},
            ensure_ascii=False,
            allow_nan=False,
        )
        line.encode("utf-8")
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                _drain_drops_locked(proc)
                proc.stdin.write(line + "\n")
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
                raise RuntimeError(
                    f"tofu-swarm-cli exited while executing op={op_name}"
                )
            resp = json.loads(raw)
            if not resp.get("ok"):
                raise ValueError(resp.get("error") or f"Rust op {op_name} failed")
            return resp.get("result")
    raise RuntimeError(f"tofu-swarm-cli failed for op={op_name}")


def op(name: str):
    """Return a bound `fn(action, **kwargs)` dispatcher for Rust operation `name`."""
    return lambda action, **kwargs: call(name, {"action": action, **kwargs})

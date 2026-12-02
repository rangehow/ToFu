"""Persistent JSON-lines bridge to the pure-Rust `tofu-compaction-cli` engine.

Discovery (zero new env vars): explicit `set_cli_bin`, `PATH`, sibling `_bin/`,
`packages/tofu-compaction/target/{release,debug}`, or automatic offline `cargo build`.
Fails closed with `RuntimeError` if unavailable; zero pure-Python fallback.
"""

from __future__ import annotations

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]
import atexit, hashlib, json, math, os, shutil, subprocess, sys, tempfile, threading
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from lib.log import get_logger

logger = get_logger(__name__)
_MOD_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _MOD_DIR.parent.parent.parent
_RUST_DIR = _REPO_ROOT / "packages" / "tofu-compaction"
_BIN_NAME = "tofu-compaction-cli.exe" if sys.platform == "win32" else "tofu-compaction-cli"
_JSON_DUMPS, _JSON_LOADS = json.dumps, json.loads
_SUBPROCESS_POPEN = subprocess.Popen

_lock = threading.Lock()
_explicit_bin = _cached_auto_bin = _daemon_bin = ""
_daemon_mtime: float = 0.0
_daemon_pid = _daemon_generation = _next_req_id = 0
_daemon_proc: subprocess.Popen | None = None


class RustRpcError(ValueError):
    """Structured error returned by `tofu-compaction-cli`."""

    def __init__(self, message: str, *, error_type: str = "ValueError", code: str = ""):
        super().__init__(message)
        self.error_type = error_type
        self.code = code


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
    """Override the `tofu-compaction-cli` executable path programmatically."""
    global _explicit_bin
    with _lock:
        _explicit_bin = os.fspath(path).strip() if path else ""
        _close_daemon_locked()


def daemon_generation() -> int:
    """Monotonic generation counter incremented whenever the daemon restarts."""
    with _lock:
        return _daemon_generation


def reset_daemon() -> None:
    """Terminate the current persistent daemon so the next call respawns it."""
    with _lock:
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
    cache_dir = Path(tempfile.gettempdir()) / f'tofu-compaction-cli-rust-cache-{repo_hash}'
    fresh = _find_fresh_cached_binary(cache_dir, sources_mtime)
    if fresh:
        _cached_auto_bin = fresh
        return _cached_auto_bin
    cache_dir.mkdir(parents=True, exist_ok=True)
    lock_path = cache_dir / '.tofu-compaction-cli-build.lock'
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
                    '--target-dir',
                    str(cache_dir),
                    '--bin',
                    'tofu-compaction-cli',
                ],
                cwd=str(_RUST_DIR),
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and _is_exec(debug_candidate):
                _cached_auto_bin = str(debug_candidate)
                return _cached_auto_bin
            logger.warning(
                '[CompactionRustBridge] cargo build failed (rc=%s): %s',
                proc.returncode,
                (proc.stderr or '')[-400:],
            )
            return ''
        finally:
            if fcntl is not None:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-compaction-cli` executable path or fail closed."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f'Explicit tofu-compaction-cli binary is not executable: {_explicit_bin!r}'
        )
    sources_mtime = _rust_sources_mtime()
    on_path = shutil.which('tofu-compaction-cli')
    if on_path and _is_fresh(Path(on_path), sources_mtime):
        return on_path
    bundled = _MOD_DIR / '_bin' / _BIN_NAME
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
        'Rust tofu-compaction-cli binary not found on PATH or in '
        'packages/tofu-compaction/target'
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid
    proc, pid = _daemon_proc, _daemon_pid
    _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid = None, "", 0.0, 0
    if proc is not None and pid == os.getpid():
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=3)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def _reset_after_fork() -> None:
    """Discard inherited parent lock and daemon pipes in forked child processes."""
    global _lock, _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid
    _lock = threading.Lock()
    _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid = None, "", 0.0, 0


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_mtime, _daemon_pid, _daemon_generation
    binary, cur_pid = resolve_cli_bin(), os.getpid()
    try:
        bin_mtime = Path(binary).stat().st_mtime
    except OSError:
        bin_mtime = 0.0
    if (
        _daemon_proc is not None
        and _daemon_pid == cur_pid
        and _daemon_proc.poll() is None
        and _daemon_bin == binary
        and _daemon_mtime == bin_mtime
    ):
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = _SUBPROCESS_POPEN(
        [binary, "jsonl"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1,
    )
    _daemon_bin, _daemon_mtime, _daemon_pid = binary, bin_mtime, cur_pid
    _daemon_generation += 1
    return _daemon_proc


def _sanitize_json(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, (list, tuple)):
        return [_sanitize_json(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return [_sanitize_json(item) for item in sorted(value, key=str)]
    if isinstance(value, Mapping):
        return {str(k): _sanitize_json(v) for k, v in value.items()}
    return str(value)


def _dumps_request(req_id: int, op: str, payload: dict[str, Any], *, strict_json: bool = False) -> str:
    body = {"id": req_id, "op": op, "payload": payload}
    sanitized: dict[str, Any] | None = None
    try:
        line = _JSON_DUMPS(body, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError):
        if strict_json:
            raise
        sanitized = {"id": req_id, "op": op, "payload": _sanitize_json(payload)}
        line = _JSON_DUMPS(sanitized, ensure_ascii=False, allow_nan=False)
    try:
        line.encode("utf-8")
    except UnicodeEncodeError:
        if strict_json:
            raise
        line = _JSON_DUMPS(sanitized if sanitized is not None else body, ensure_ascii=True, allow_nan=False)
    return line


def call(op: str, payload: dict[str, Any] | None = None, *, strict_json: bool = False) -> Any:
    """Execute one pure-Rust `tofu-compaction-cli jsonl` operation."""
    global _next_req_id
    body = payload if payload is not None else {}
    raw = ""
    for attempt in range(2):
        with _lock:
            _next_req_id += 1
            req_id = _next_req_id
        # Serialize OUTSIDE _lock so cyclic GC never deadlocks `_lock`.
        line = _dumps_request(req_id, op, body, strict_json=strict_json)
        with _lock:
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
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
                raise RuntimeError(f"tofu-compaction-cli exited while executing op={op}")
        # Deserialize OUTSIDE _lock so cyclic GC never deadlocks `_lock`.
        resp = _JSON_LOADS(raw)
        if not resp.get("ok"):
            err_msg = str(resp.get("error") or f"Rust op {op} failed")
            err_type = str(resp.get("error_type") or "ValueError")
            if err_type == "RuntimeError":
                raise RuntimeError(err_msg)
            if err_type == "TypeError":
                raise TypeError(err_msg)
            raise RustRpcError(err_msg, error_type=err_type, code=str(resp.get("code") or ""))
        return resp.get("result")
    raise RuntimeError(f"tofu-compaction-cli failed for op={op}")


bridge = sys.modules[__name__]

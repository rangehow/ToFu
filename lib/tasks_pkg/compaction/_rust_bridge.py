"""Persistent JSON-lines bridge to the pure-Rust `tofu-compaction-cli` engine.

Discovery (zero new env vars): explicit `set_cli_bin`, `PATH`, sibling `_bin/`,
`packages/tofu-compaction/target/{release,debug}`, or automatic offline `cargo build`.
Fails closed with `RuntimeError` if unavailable; zero pure-Python fallback.
"""

from __future__ import annotations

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

_lock = threading.Lock()
_explicit_bin = _cached_auto_bin = _daemon_bin = ""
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


def _auto_build_cli() -> str:
    global _cached_auto_bin
    if _cached_auto_bin and _is_exec(Path(_cached_auto_bin)):
        return _cached_auto_bin
    cargo = shutil.which("cargo")
    if not cargo or not (_RUST_DIR / "Cargo.toml").is_file():
        return ""
    repo_hash = hashlib.sha256(str(_RUST_DIR).encode("utf-8")).hexdigest()[:12]
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-compaction-cli-cache-{repo_hash}"
    for profile in ("release", "debug"):
        cand = cache_dir / profile / _BIN_NAME
        if _is_exec(cand):
            _cached_auto_bin = str(cand)
            return _cached_auto_bin
    proc = subprocess.run(
        [cargo, "build", "--locked", "--offline", "--bin", "tofu-compaction-cli", "--target-dir", str(cache_dir)],
        cwd=str(_RUST_DIR), capture_output=True, text=True, check=False,
    )
    cand = cache_dir / "debug" / _BIN_NAME
    if proc.returncode == 0 and _is_exec(cand):
        _cached_auto_bin = str(cand)
        return _cached_auto_bin
    logger.warning("[CompactionRustBridge] cargo build failed (rc=%s): %s", proc.returncode, (proc.stderr or "")[-400:])
    return ""


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-compaction-cli` executable path."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(f"Explicit tofu-compaction-cli binary is not executable: {_explicit_bin!r}")
    on_path = shutil.which("tofu-compaction-cli")
    if on_path and _is_exec(Path(on_path)):
        return on_path
    for cand in (
        _MOD_DIR / "_bin" / _BIN_NAME,
        _RUST_DIR / "target" / "release" / _BIN_NAME,
        _RUST_DIR / "target" / "debug" / _BIN_NAME,
        _REPO_ROOT / "target" / "release" / _BIN_NAME,
        _REPO_ROOT / "target" / "debug" / _BIN_NAME,
    ):
        if _is_exec(cand):
            return str(cand)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError("Rust tofu-compaction-cli binary not found on PATH or in packages/tofu-compaction/target")


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc, pid = _daemon_proc, _daemon_pid
    _daemon_proc, _daemon_bin, _daemon_pid = None, "", 0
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


@atexit.register
def _shutdown_daemon() -> None:
    with _lock:
        _close_daemon_locked()


def _ensure_daemon_locked() -> subprocess.Popen:
    global _daemon_proc, _daemon_bin, _daemon_pid, _daemon_generation
    binary, cur_pid = resolve_cli_bin(), os.getpid()
    if _daemon_proc is not None and _daemon_pid == cur_pid and _daemon_proc.poll() is None and _daemon_bin == binary:
        return _daemon_proc
    _close_daemon_locked()
    _daemon_proc = subprocess.Popen(
        [binary, "jsonl"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1,
    )
    _daemon_bin, _daemon_pid = binary, cur_pid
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
    with _lock:
        _next_req_id += 1
        line = _dumps_request(_next_req_id, op, payload if payload is not None else {}, strict_json=strict_json)
        for attempt in range(2):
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

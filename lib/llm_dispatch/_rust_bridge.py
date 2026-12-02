"""Persistent JSON-lines bridge to the pure-Rust `tofu-llm-dispatch-cli` engine.

Discovery order (zero new environment variables):
  1. Explicit `set_cli_bin(path)` override.
  2. `tofu-llm-dispatch-cli` on `PATH` (`shutil.which`).
  3. Bundled sibling executable (`lib/llm_dispatch/_bin/tofu-llm-dispatch-cli`).
  4. Package build outputs (`packages/tofu-llm-dispatch/target/{release,debug}/tofu-llm-dispatch-cli`).
  5. Automatic offline `cargo build --locked --offline --no-default-features --bin tofu-llm-dispatch-cli`
     into a cached temp target directory when `cargo` and `packages/tofu-llm-dispatch/Cargo.toml` exist.

Fails closed with `RuntimeError` if no Rust binary can be resolved; there is no
dual pure-Python fallback implementation.
"""

from __future__ import annotations

import atexit
import hashlib
import json
import math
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

_MOD_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _MOD_DIR.parent.parent
_RUST_DIR = _REPO_ROOT / "packages" / "tofu-llm-dispatch"
_BIN_NAME = (
    "tofu-llm-dispatch-cli.exe"
    if sys.platform == "win32"
    else "tofu-llm-dispatch-cli"
)

_lock = threading.Lock()
_explicit_bin: str = ""
_cached_auto_bin: str = ""
_daemon_bin: str = ""
_daemon_pid: int = 0
_daemon_proc: subprocess.Popen | None = None
_daemon_generation: int = 0
_next_req_id: int = 0
_pending_drops: list[tuple[str, int, int]] = []


def queue_drop(op: str, handle: int, gen: int) -> None:
    """Enqueue a Rust handle drop safely from GC finalizers without acquiring `_lock`."""
    _pending_drops.append((op, handle, gen))


def _is_exec(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def set_cli_bin(path: str | os.PathLike[str] | None) -> None:
    """Override the `tofu-llm-dispatch-cli` executable path programmatically."""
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
    cache_dir = Path(tempfile.gettempdir()) / f"tofu-llm-dispatch-cli-cache-{repo_hash}"
    for profile in ("release", "debug"):
        candidate = cache_dir / profile / _BIN_NAME
        if _is_exec(candidate):
            _cached_auto_bin = str(candidate)
            return _cached_auto_bin
    env = dict(os.environ)
    env.update(CARGO_TARGET_DIR=str(cache_dir))
    proc = subprocess.run(
        [
            cargo,
            "build",
            "--locked",
            "--offline",
            "--no-default-features",
            "--bin",
            "tofu-llm-dispatch-cli",
        ],
        cwd=str(_RUST_DIR),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    debug_candidate = cache_dir / "debug" / _BIN_NAME
    if proc.returncode == 0 and _is_exec(debug_candidate):
        _cached_auto_bin = str(debug_candidate)
        return _cached_auto_bin
    logger.warning(
        "[LlmDispatchRustBridge] cargo build failed (rc=%s): %s",
        proc.returncode,
        (proc.stderr or "")[-400:],
    )
    return ""


def resolve_cli_bin() -> str:
    """Resolve the pure-Rust `tofu-llm-dispatch-cli` executable path."""
    if _explicit_bin:
        p = Path(_explicit_bin).expanduser()
        if _is_exec(p):
            return str(p)
        raise RuntimeError(
            f"Explicit tofu-llm-dispatch-cli binary is not executable: {_explicit_bin!r}"
        )
    on_path = shutil.which("tofu-llm-dispatch-cli")
    if on_path and _is_exec(Path(on_path)):
        return on_path
    for candidate in (
        _MOD_DIR / "_bin" / _BIN_NAME,
        _RUST_DIR / "target" / "release" / _BIN_NAME,
        _RUST_DIR / "target" / "debug" / _BIN_NAME,
        _REPO_ROOT / "target" / "release" / _BIN_NAME,
        _REPO_ROOT / "target" / "debug" / _BIN_NAME,
    ):
        if _is_exec(candidate):
            return str(candidate)
    built = _auto_build_cli()
    if built:
        return built
    raise RuntimeError(
        "Rust tofu-llm-dispatch-cli binary not found on PATH or in "
        "packages/tofu-llm-dispatch/target"
    )


def _close_daemon_locked() -> None:
    global _daemon_proc, _daemon_bin, _daemon_pid
    proc = _daemon_proc
    pid = _daemon_pid
    _daemon_proc = None
    _daemon_bin = ""
    _daemon_pid = 0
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
    binary = resolve_cli_bin()
    cur_pid = os.getpid()
    if (
        _daemon_proc is not None
        and _daemon_pid == cur_pid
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
    _daemon_pid = cur_pid
    _daemon_generation += 1
    return _daemon_proc


def _sanitize_json(value: Any) -> Any:
    """Coerce non-JSON Python values cleanly when fast `json.dumps` fails."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, (list, tuple)):
        return [_sanitize_json(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return [_sanitize_json(item) for item in sorted(value, key=str)]
    if isinstance(value, dict):
        return {str(k): _sanitize_json(v) for k, v in value.items()}
    return str(value)


def _dumps_request(req_id: int, op: str, payload: dict[str, Any]) -> str:
    body = {"id": req_id, "op": op, "payload": payload}
    try:
        line = json.dumps(body, ensure_ascii=False, allow_nan=False)
    except (TypeError, ValueError):
        line = json.dumps(
            {"id": req_id, "op": op, "payload": _sanitize_json(payload)},
            ensure_ascii=False,
            allow_nan=False,
        )
    line.encode("utf-8")
    return line


def _drain_pending_drops_locked(proc: subprocess.Popen) -> None:
    global _next_req_id
    if not _pending_drops:
        return
    batch: list[tuple[str, int, int]] = []
    while _pending_drops:
        try:
            batch.append(_pending_drops.pop())
        except IndexError:
            break
    assert proc.stdin is not None and proc.stdout is not None
    for drop_op, handle, gen in batch:
        if gen != _daemon_generation:
            continue
        _next_req_id += 1
        line = _dumps_request(_next_req_id, drop_op, {"handle": handle})
        proc.stdin.write(line + "\n")
        proc.stdin.flush()
        proc.stdout.readline()


def call(op: str, payload: dict[str, Any] | None = None) -> Any:
    """Execute one pure-Rust `tofu-llm-dispatch-cli jsonl` operation."""
    global _next_req_id
    with _lock:
        _next_req_id += 1
        req_id = _next_req_id
        line = _dumps_request(req_id, op, payload if payload is not None else {})
        for attempt in range(2):
            proc = _ensure_daemon_locked()
            assert proc.stdin is not None and proc.stdout is not None
            try:
                _drain_pending_drops_locked(proc)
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
                    f"tofu-llm-dispatch-cli exited while executing op={op}"
                )
            resp = json.loads(raw)
            if not resp.get("ok"):
                raise ValueError(str(resp.get("error") or f"Rust op {op} failed"))
            return resp.get("result")
    raise RuntimeError(f"tofu-llm-dispatch-cli failed for op={op}")


bridge = sys.modules[__name__]

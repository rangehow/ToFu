"""Host-local bytecode cache for Python run-command workloads.

Responsibility: accelerate repeated Python subprocesses whose workspace lives
on a network/userspace filesystem by routing CPython's reconstructible ``.pyc``
files to verified host-local storage.  The command, interpreter, process model,
and exit/output semantics remain unchanged; callers receive only an optional
environment overlay plus one exact sandbox bind path.

Entry points: :func:`prepare_python_bytecode_cache` and
:func:`release_python_bytecode_cache`.  Cache authority is explicit in the
task owner, workspace, and interpreter fingerprints.  Retention has no size
quota and shares its primitives with the managed server cache
(``serverctl_pkg.python_bytecode_cache``): namespaces in use are never
removed; others go when unused for the TTL, when their workspace or
interpreter was provably removed, or while the cache volume is below the
shared free-space reserve; a detached sweep removes bytecode whose source
directory was removed.  These bytes are disposable, so cleanup is
best-effort and symlink-safe.
"""

from __future__ import annotations

from collections import OrderedDict
from dataclasses import dataclass
import os
from pathlib import Path
import tempfile
import threading

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from serverctl_pkg.python_bytecode_cache import (
    RUN_NAMESPACE_NAME, reclaim_namespaces, record_namespace_identity,
    request_bytecode_sweep, volume_has_room,
)
logger = get_logger(__name__)

_DEFAULT_TTL_SECONDS = 7 * 24 * 60 * 60
_HARD_TTL_SECONDS = 30 * 24 * 60 * 60
_MAX_AUTO_OBSERVATIONS = 256
_MAX_MOUNT_DECISIONS = 256
_NAMESPACE_NAME_RE = RUN_NAMESPACE_NAME
_LOCAL_CACHE_CLASSES = frozenset({
    "local-block", "container-overlay", "memory-filesystem",
})
_REMOTE_SOURCE_CLASSES = frozenset({
    "network-filesystem", "userspace-filesystem",
})

_state_lock = threading.RLock()
_active_namespaces: dict[str, int] = {}
_auto_observations: OrderedDict[str, int] = OrderedDict()
_mount_decisions: OrderedDict[tuple[str, str], bool] = OrderedDict()


def describe_mount(path):
    """Lazy mount probe so non-Python run commands load no storage stack."""
    from lib.storage.storage_capabilities import describe_mount as probe
    return probe(path)


def _process_user_id() -> int:
    getuid = getattr(os, "getuid", None)
    return int(getuid()) if getuid is not None else 0


@dataclass(frozen=True, slots=True)
class PythonBytecodeCachePolicy:
    """Mode, location and inactivity TTL of one process-wide cache root."""

    mode: str = "auto"
    cache_root: str = ""
    ttl_seconds: int = _DEFAULT_TTL_SECONDS

    @property
    def enabled(self) -> bool:
        return self.mode != "off"

    @classmethod
    def from_environment(cls) -> "PythonBytecodeCachePolicy":
        mode = _rust_bridge.call('pycache_parse_mode', {
            'raw': os.environ.get("TOFU_RUN_PYTHON_CACHE", "auto"),
        })
        default_root = os.path.join(
            tempfile.gettempdir(), f"tofu-python-pycache-{_process_user_id()}")
        configured_root = os.environ.get(
            "TOFU_RUN_PYTHON_CACHE_DIR", "").strip()
        return cls(
            mode=mode,
            cache_root=os.path.abspath(configured_root or default_root),
            ttl_seconds=_bounded_environment_integer(
                "TOFU_RUN_PYTHON_CACHE_TTL_DAYS",
                _DEFAULT_TTL_SECONDS // (24 * 60 * 60),
                minimum=1,
                maximum=_HARD_TTL_SECONDS // (24 * 60 * 60),
            ) * 24 * 60 * 60,
        )


@dataclass(frozen=True, slots=True)
class PythonBytecodeCacheActivation:
    """One active namespace; release it after the subprocess terminates."""

    cache_root: str
    namespace: str
    pycache_prefix: str
    policy: PythonBytecodeCachePolicy
    lock_fd: int | None = None


def _bounded_environment_integer(
    name: str,
    default: int,
    *,
    minimum: int,
    maximum: int,
) -> int:
    return int(_rust_bridge.call('pycache_bounded_int', {
        'raw': os.environ.get(name, ''),
        'default': default,
        'minimum': minimum,
        'maximum': maximum,
    }))


def _has_shell_control_syntax(source: str) -> bool:
    return bool(_rust_bridge.call('pycache_has_shell_control', {'source': source}))


def parse_python_workload(command: str) -> tuple[str, ...] | None:
    """Return argv only for one static, import-capable Python invocation (Rust engine)."""
    res = _rust_bridge.call('pycache_parse_workload', {'command': str(command or '')})
    return tuple(res) if res is not None else None


def _short_hash(value: str, length: int) -> str:
    return _rust_bridge.call('pycache_short_hash', {'value': value, 'length': length})


def _resolve_interpreter(
    executable: str,
    cwd: str,
    environment: dict[str, str],
) -> str | None:
    return _rust_bridge.call('pyc_resolve_interpreter', {
        'executable': executable,
        'cwd': cwd,
        'path_env': environment.get('PATH') or os.environ.get('PATH', ''),
    })


def _namespace_name(
    owner_user_id: int,
    cwd: str,
    interpreter: str,
    environment: dict[str, str],
) -> str | None:
    try:
        workspace = os.path.realpath(cwd)
        workspace_stat = os.stat(workspace)
        interpreter_stat = os.stat(interpreter)
    except OSError:
        return None
    return _rust_bridge.call('pycache_namespace_name', {
        'owner_user_id': owner_user_id,
        'workspace': workspace,
        'ws_dev': workspace_stat.st_dev,
        'ws_ino': workspace_stat.st_ino,
        'interpreter': interpreter,
        'ip_dev': interpreter_stat.st_dev,
        'ip_ino': interpreter_stat.st_ino,
        'ip_size': interpreter_stat.st_size,
        'ip_mtime_ns': interpreter_stat.st_mtime_ns,
        'virtual_env': environment.get("VIRTUAL_ENV", ""),
    })


def _auto_seed_workload(argv: tuple[str, ...]) -> bool:
    return bool(_rust_bridge.call('pycache_auto_seed', {'argv': list(argv)}))


def _has_seeded_marker(namespace: Path) -> bool:
    return bool(_rust_bridge.call('pyc_has_seeded_marker', {'namespace': str(namespace)}))


def _auto_cache_ready(namespace: Path, argv: tuple[str, ...]) -> bool:
    namespace_key = str(namespace)
    with _state_lock:
        if _has_seeded_marker(namespace):
            _auto_observations.pop(namespace_key, None)
            return True
        if not _auto_seed_workload(argv):
            return False
        observations = _auto_observations.pop(namespace_key, 0) + 1
        _auto_observations[namespace_key] = observations
        while len(_auto_observations) > _MAX_AUTO_OBSERVATIONS:
            _auto_observations.popitem(last=False)
        return observations >= 2


def _contains_bytecode(prefix: Path, *, max_entries: int = 10_000) -> bool:
    return bool(_rust_bridge.call('pyc_contains_bytecode', {
        'prefix': str(prefix), 'max_entries': int(max_entries),
    }))


def _mounts_support_local_cache(cwd: str, cache_root: Path) -> bool:
    cache_probe_path = (
        cache_root
        if cache_root.is_dir() and not cache_root.is_symlink()
        else cache_root.parent
    )
    key = (os.path.realpath(cwd), os.path.realpath(cache_probe_path))
    with _state_lock:
        cached = _mount_decisions.pop(key, None)
        if cached is not None:
            _mount_decisions[key] = cached
            return cached
    try:
        source_mount = describe_mount(cwd)
        cache_mount = describe_mount(cache_probe_path)
        eligible = (
            source_mount.storage_class in _REMOTE_SOURCE_CLASSES
            and cache_mount.storage_class in _LOCAL_CACHE_CLASSES
        )
    except (OSError, RuntimeError, ValueError):
        eligible = False
    with _state_lock:
        _mount_decisions[key] = eligible
        while len(_mount_decisions) > _MAX_MOUNT_DECISIONS:
            _mount_decisions.popitem(last=False)
    return eligible


def _ensure_private_directory(path: Path) -> None:
    _rust_bridge.call('pyc_ensure_private_dir', {
        'path': str(path), 'uid': _process_user_id(),
    })


def _try_namespace_lock(namespace: Path, *, exclusive: bool) -> int | None:
    """Acquire a non-blocking cross-process namespace lease on POSIX."""
    try:
        import fcntl
    except ImportError:  # pragma: no cover - cache selection is Unix-only today
        return -1
    flags = os.O_RDWR | os.O_CREAT
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    descriptor: int | None = None
    try:
        descriptor = os.open(namespace / ".active.lock", flags, 0o600)
        operation = fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH
        fcntl.flock(descriptor, operation | fcntl.LOCK_NB)
        return descriptor
    except (OSError, BlockingIOError):
        if descriptor is not None:
            os.close(descriptor)
        return None


def _close_namespace_lock(descriptor: int | None) -> None:
    if descriptor is None or descriptor < 0:
        return
    try:
        os.close(descriptor)
    except OSError:
        pass


def _reclaim(root: Path, policy: PythonBytecodeCachePolicy,
             keep: frozenset[str] = frozenset()) -> int:
    """Remove namespaces nothing can use; never one active in this process."""
    with _state_lock:
        active = {Path(namespace).name for namespace in _active_namespaces}
    return reclaim_namespaces(
        root, pattern=_NAMESPACE_NAME_RE, ttl_seconds=policy.ttl_seconds,
        keep=active | keep, has_space=lambda: volume_has_room(root))


def prepare_python_bytecode_cache(
    command: str,
    cwd: str | None,
    task: dict | None,
    environment: dict[str, str],
    *,
    policy: PythonBytecodeCachePolicy | None = None,
) -> PythonBytecodeCacheActivation | None:
    """Opt one eligible subprocess into a host-local ``.pyc`` namespace."""
    resolved_policy = policy or PythonBytecodeCachePolicy.from_environment()
    if (
        not resolved_policy.enabled
        or resolved_policy.mode not in {"auto", "on", "off"}
        or not cwd
    ):
        return None
    argv = parse_python_workload(command)
    if argv is None:
        return None
    if environment.get("PYTHONPYCACHEPREFIX") or environment.get(
        "PYTHONDONTWRITEBYTECODE", ""
    ).strip().lower() in {"1", "true", "yes", "on"}:
        return None
    try:
        owner_user_id = int((task or {}).get("_userId") or 0)
    except (TypeError, ValueError, OverflowError):
        owner_user_id = 0
    if owner_user_id < 1:
        return None

    valid_root = _rust_bridge.call('pyc_validate_cache_root', {
        'cache_root': resolved_policy.cache_root,
        'tempdir': tempfile.gettempdir(),
        'home': str(Path.home()),
        'cwd': cwd,
    })
    if not valid_root:
        return None
    cache_root = Path(valid_root)

    interpreter = _resolve_interpreter(argv[0], cwd, environment)
    if not interpreter:
        return None
    namespace_name = _namespace_name(
        owner_user_id, cwd, interpreter, environment)
    if not namespace_name:
        return None
    namespace = cache_root / namespace_name
    if (
        resolved_policy.mode == "auto"
        and not _auto_cache_ready(namespace, argv)
    ):
        return None
    if not _mounts_support_local_cache(cwd, cache_root):
        return None

    namespace_lock_fd = None
    try:
        with _state_lock:
            _ensure_private_directory(cache_root)
            _reclaim(cache_root, resolved_policy, frozenset({namespace_name}))
            if not volume_has_room(cache_root):
                return None
            _ensure_private_directory(namespace)
            namespace_lock_fd = _try_namespace_lock(
                namespace, exclusive=False)
            if namespace_lock_fd is None:
                return None
            prefix = namespace / "pycache"
            _ensure_private_directory(prefix)
            _rust_bridge.call('pyc_touch_marker', {'path': str(namespace / '.last-used')})
            record_namespace_identity(namespace, (cwd, interpreter))
            namespace_text = str(namespace)
            _active_namespaces[namespace_text] = (
                _active_namespaces.get(namespace_text, 0) + 1)
    except (OSError, ValueError) as exc:
        _close_namespace_lock(namespace_lock_fd)
        logger.debug("[python-cache] activation skipped: %s", exc)
        return None

    environment["PYTHONPYCACHEPREFIX"] = str(prefix)
    logger.info(
        "[python-cache] active owner=%s workspace=%s interpreter=%s",
        owner_user_id,
        _short_hash(os.path.realpath(cwd), 12),
        os.path.basename(interpreter),
    )
    return PythonBytecodeCacheActivation(
        cache_root=str(cache_root),
        namespace=str(namespace),
        pycache_prefix=str(prefix),
        policy=resolved_policy,
        lock_fd=(
            namespace_lock_fd
            if namespace_lock_fd is not None and namespace_lock_fd >= 0
            else None
        ),
    )


def release_python_bytecode_cache(
    activation: PythonBytecodeCacheActivation | None,
) -> None:
    """Release one namespace, then reclaim what nothing can use."""
    if activation is None:
        return
    root = Path(activation.cache_root)
    with _state_lock:
        count = _active_namespaces.get(activation.namespace, 0)
        if count <= 1:
            _active_namespaces.pop(activation.namespace, None)
        else:
            _active_namespaces[activation.namespace] = count - 1
        _close_namespace_lock(activation.lock_fd)
        try:
            namespace = Path(activation.namespace)
            if namespace.is_dir() and _contains_bytecode(
                Path(activation.pycache_prefix)
            ):
                _rust_bridge.call('pyc_touch_marker', {'path': str(namespace / '.seeded')})
                _auto_observations.pop(str(namespace), None)
            _reclaim(root, activation.policy)
            if namespace.is_dir():
                request_bytecode_sweep(root, namespace.name)
        except (OSError, ValueError) as exc:
            logger.debug("[python-cache] post-run cleanup skipped: %s", exc)


__all__ = [
    "PythonBytecodeCacheActivation",
    "PythonBytecodeCachePolicy",
    "parse_python_workload",
    "prepare_python_bytecode_cache",
    "release_python_bytecode_cache",
]

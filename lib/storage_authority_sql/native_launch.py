"""Resolve native authority paths in the child, then replace it with tofu-db.

Entry point: StorageSupervisor's private child launch. Runtime path policy is
shared with SidecarConfig; no Python process remains in the native RPC path.
The inherited empty stdin pipe retains parent-death and reexec ownership.
"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

from lib.storage_authority_sql.preflight import ProjectLease
from lib.storage_authority_sql.projection_paths import (
    prepare_search_projection_paths,
    validate_search_projection_directory,
)


class FreshAuthorityRefused(RuntimeError):
    """An empty native authority cannot be created without hiding source data."""


def _native_fastpath_namespace(authority: Path) -> str:
    """Source-path namespace shared with the native storage contract."""
    import hashlib

    return hashlib.sha256(str(authority.resolve()).encode('utf-8')).hexdigest()


def _refuse_unimported_sqlite(authority: Path) -> None:
    """Refuse a native authority that would hide an unimported SQLite store.

    An absent or still-empty native authority proves no import completed. If
    the sibling SQLite authority holds bytes, the only safe next step is the
    offline import; ``tofu-db init``/``serve`` must not make the SQLite
    history invisible. A native authority with content is admitted unchanged.
    """
    from runtime_guards import sqlite_authority_bytes, tofudb_authority_has_data

    if tofudb_authority_has_data(authority):
        return
    # A relocated authority keeps its content in the fastpath shadow; its
    # local stores may be empty, but it is not a fresh install.
    if (os.path.lexists(authority / 'FASTPATH')
            or os.path.lexists(authority / 'FASTPATH_PENDING')):
        return
    sqlite_bytes = sqlite_authority_bytes(authority.parent)
    if sqlite_bytes is None:
        return
    held = ('could not be inspected' if sqlite_bytes < 0
            else f'holds {sqlite_bytes} bytes')
    raise FreshAuthorityRefused(
        'refusing to start an empty native authority: an existing '
        f'SQLite authority {held}. Import it first '
        '(docs/runbooks/TOFUDB_CUTOVER.md) and restart, or select '
        'TOFU_PERSONAL_STORAGE_BACKEND=sqlite. Startup never creates an '
        'empty native authority beside an existing SQLite installation.')


def _bootstrap_fresh_authority(binary: str, authority: Path) -> None:
    """Initialize an empty native authority for a true fresh install.

    This runs only when the authority directory is entirely absent — the one
    state where no prior data exists to destroy. When the directory exists
    (even if partial or corrupt) we refuse and surface the migration path,
    because initializing over it would silently discard recoverable evidence.
    ``tofu-db init`` itself also refuses a non-empty directory, so a crash
    between creation and completion stays fail-closed on the next start.
    """
    if authority.exists():
        raise RuntimeError(
            'native authority is absent; complete offline migration first')
    _refuse_unimported_sqlite(authority)
    namespace = _native_fastpath_namespace(authority)
    shadow = authority.parent / 'tofudb-fastpath-shadow' / namespace
    local_base = os.environ.get('TOFU_DB_FASTPATH_DIR', '').strip()
    front = (Path(local_base).resolve() / 'tofudb-fastpath' / namespace
             if local_base else None)
    if shadow.exists() or (front is not None and front.exists()):
        raise RuntimeError(
            'native fastpath recovery artifacts exist; verify and restore the '
            'configured authority instead of initializing an empty database')
    authority.parent.mkdir(parents=True, exist_ok=True)
    try:
        subprocess.run(
            [binary, 'init', '--data-dir', str(authority)],
            check=True, capture_output=True, text=True, timeout=120,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(
            'native authority bootstrap failed; not falling back') from exc
    if not authority.is_dir():
        raise RuntimeError('native authority bootstrap produced no authority')


def _durability_args() -> list:
    """Explicit WAL durability selection for the exec'd daemon.

    Unset leaves the engine's automatic tier (strict on local volumes,
    normal on network/fuse ones). An explicit value always wins and is
    passed through, ``strict`` included: omitting it would let a fuse
    volume silently serve ``normal``. Anything but the two documented
    values fails closed, and a flush interval without ``normal`` is a
    configuration error, not something to silently ignore.  On
    network-mounted authorities (FUSE), strict-mode barrier waits add the
    mount's fsync latency to every command response; ``normal`` acknowledges
    after the in-memory commit and lets the background flusher own fdatasync
    (2026-09-18 FUSE-storm postmortem).
    """
    durability = os.environ.get('TOFU_DB_DURABILITY', '').strip().lower()
    if durability not in ('', 'strict', 'normal'):
        raise RuntimeError(
            'TOFU_DB_DURABILITY must be strict or normal')
    interval = os.environ.get('TOFU_DB_WAL_FLUSH_INTERVAL_MS', '').strip()
    args = ['--durability', durability] if durability else []
    if durability == 'normal':
        if interval:
            try:
                value = int(interval)
            except ValueError as exc:
                raise RuntimeError(
                    'TOFU_DB_WAL_FLUSH_INTERVAL_MS must be an integer'
                ) from exc
            if not 1 <= value <= 1000:
                raise RuntimeError(
                    'TOFU_DB_WAL_FLUSH_INTERVAL_MS must be within 1..1000')
            args.extend(['--wal-flush-interval-ms', str(value)])
    elif interval:
        raise RuntimeError(
            'TOFU_DB_WAL_FLUSH_INTERVAL_MS requires TOFU_DB_DURABILITY=normal')
    return args


def _run_windows_engine(command: list[str]) -> int:
    """Join the child with the supervisor's original control/log pipes."""
    import _winapi
    from contextlib import ExitStack
    import msvcrt

    from lib.runtime.windows_job import WindowsJob

    # CRT exec cannot carry a Windows byte-range lease into a different
    # PID. This wrapper keeps it while the job owns the writer's lifetime.
    _lifetime_job = WindowsJob()
    current = _winapi.GetCurrentProcess()
    with ExitStack() as cleanup:
        streams = {}
        for name, identifier, flags in (
            ('stdin', _winapi.STD_INPUT_HANDLE, os.O_RDONLY),
            ('stdout', _winapi.STD_OUTPUT_HANDLE, os.O_WRONLY),
            ('stderr', _winapi.STD_ERROR_HANDLE, os.O_WRONLY),
        ):
            # Windowed PyInstaller leaves sys.{stdin,stdout,stderr} unset.
            # An explicit handle list still preserves EOF and readiness when
            # CREATE_NO_WINDOW starts the engine without a console.
            inherited = _winapi.GetStdHandle(identifier)
            if inherited is None:
                raise OSError(f'Windows storage launch did not inherit {name}')
            duplicate = _winapi.DuplicateHandle(
                current, inherited, current, 0, False, _winapi.DUPLICATE_SAME_ACCESS)
            try:
                descriptor = msvcrt.open_osfhandle(duplicate, flags | os.O_BINARY)
            except BaseException:
                _winapi.CloseHandle(duplicate)
                raise
            cleanup.callback(os.close, descriptor)
            streams[name] = descriptor
        return subprocess.run(command, creationflags=subprocess.CREATE_NO_WINDOW,
                              **streams).returncode


def main() -> None:
    args = sys.argv[1:]
    if len(args) not in (3, 4):
        raise ValueError('native launch expects binary, owner, tenant, and optional projection')
    binary, owner, tenant = args[:3]
    override = os.environ.get('TOFU_STORAGE_PROJECT_ROOT', '').strip()
    if override:
        if os.environ.get('TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE') != '1':
            raise RuntimeError('project-root override requires explicit authority')
        data_dir = Path(override).resolve() / 'data'
    else:
        from lib.runtime.runtime_paths import data_root

        data_dir = Path(data_root()).resolve()
    authority = data_dir / 'tofudb-authority'
    _refuse_unimported_sqlite(authority)
    if not authority.is_dir():
        _bootstrap_fresh_authority(binary, authority)
    # A supervisor-provided fourth argument pins the launch snapshot: a save
    # between spawn and exec must not redirect the child behind its back.
    projection = (
        validate_search_projection_directory(args[3], authority)
        if len(args) == 4
        else prepare_search_projection_paths(data_dir).directory
    )
    command = [binary, 'serve', '--data-dir', str(authority),
               '--owner-id', owner, '--search-projection-dir',
               str(projection)]
    command.extend(_durability_args())
    native_fastpath = os.environ.get('TOFU_DB_FASTPATH_DIR', '').strip()
    native_interval = os.environ.get('TOFU_DB_FASTPATH_SYNC_INTERVAL_MS', '').strip()
    # Only the supervisor's automatic selection sets ``auto``: a typed
    # pre-relocation refusal then serves the classic authority.
    native_admission = os.environ.get('TOFU_DB_FASTPATH_ADMISSION', '').strip().lower()
    if native_admission not in ('', 'required', 'auto'):
        raise RuntimeError('TOFU_DB_FASTPATH_ADMISSION must be required or auto')
    if native_admission and not native_fastpath:
        raise RuntimeError('TOFU_DB_FASTPATH_ADMISSION requires TOFU_DB_FASTPATH_DIR')
    if native_fastpath:
        if not Path(native_fastpath).is_absolute():
            raise RuntimeError('TOFU_DB_FASTPATH_DIR must be an absolute existing local base')
        command.extend(['--fastpath-dir', native_fastpath])
        if native_admission:
            command.extend(['--fastpath-admission', native_admission])
        if native_interval:
            try:
                interval = int(native_interval)
            except ValueError as exc:
                raise RuntimeError('TOFU_DB_FASTPATH_SYNC_INTERVAL_MS must be an integer') from exc
            from lib.storage.generated_v2_semantics import (
                MIN_NATIVE_FASTPATH_SYNC_INTERVAL_MS, MAX_NATIVE_FASTPATH_SYNC_INTERVAL_MS,
            )
            if not MIN_NATIVE_FASTPATH_SYNC_INTERVAL_MS <= interval <= MAX_NATIVE_FASTPATH_SYNC_INTERVAL_MS:
                raise RuntimeError('TOFU_DB_FASTPATH_SYNC_INTERVAL_MS must be within 1000..3600000')
            command.extend(['--fastpath-sync-interval-ms', str(interval)])
    elif native_interval:
        raise RuntimeError('TOFU_DB_FASTPATH_SYNC_INTERVAL_MS requires TOFU_DB_FASTPATH_DIR')
    if int(tenant):
        command.extend(['--tenant-id', tenant])
    parent_pid = int(os.environ['TOFU_STORAGE_PARENT_PID'])
    server_owner_verifier = None
    service_id = os.environ.get('TOFU_STORAGE_SERVICE_ID')
    service_state = os.environ.get('TOFU_STORAGE_SERVICE_STATE')
    if service_id and service_state:
        from serverctl_pkg.native_storage_service import serves_web_owner
        server_owner_verifier = lambda web_pid: serves_web_owner(
            Path(service_state), service_id, parent_pid, web_pid)
    lease = ProjectLease(data_dir, expected_parent_pid=parent_pid,
                         owner_kind='tofudb', owner_label='Tofu-DB',
                         server_owner_verifier=server_owner_verifier)
    lease.acquire()
    try:
        locator = {
            'format': 'tofu.storage-locator/v1', 'backend': 'tofudb',
            'authority_path': str(authority), 'fastpath_active': False,
        }
        # An automatic first activation may still be declined by the engine;
        # until the relocation fence exists the classic path stays the locator.
        relocation_certain = (native_admission != 'auto'
                              or os.path.lexists(authority / 'FASTPATH'))
        if native_fastpath and relocation_certain:
            # Match the native source-path namespace; this is a launch locator,
            # not a readiness or saved-preference witness.
            namespace = _native_fastpath_namespace(authority)
            base = Path(native_fastpath).resolve()
            locator.update({
                'authority_path': str(base / 'tofudb-fastpath' / namespace),
                'configured_path': str(authority), 'fastpath_active': True,
                'shadow_dir': str(authority.parent / 'tofudb-fastpath-shadow' / namespace),
            })
        lease.publish_storage_locator(locator)
        if os.name == 'nt':
            raise SystemExit(_run_windows_engine(command))
        lease.inherit_across_exec()
        os.execv(binary, command)
    finally:
        lease.release()


def _refuse_startup(message: str) -> None:
    """Publish the refusal on the parent control channel, then fail."""
    import json

    from lib.storage.startup_control import STARTUP_ERROR_TYPE

    try:
        sys.stdout.write(json.dumps({
            'type': STARTUP_ERROR_TYPE,
            'code': 'database_unavailable',
            'diagnostic': message[:500],
            'retryable': False,
        }, separators=(',', ':')) + '\n')
        sys.stdout.flush()
    except OSError:
        pass


if __name__ == '__main__':
    try:
        main()
    except FreshAuthorityRefused as exc:
        _refuse_startup(str(exc))
        raise

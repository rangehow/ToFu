"""Fault-dump sinks, prune + loop-stall helpers (extracted from server.py)."""

import errno
import faulthandler
import glob as _glob
import logging
import os
import sys
import threading
import time
import typing
from types import FrameType

from lib.runtime._rust_bridge import call as _rust_call
from lib.server.server_runtime_probes import stall_pressure_context
from runtime_guards import pid_is_alive as _pid_alive
from serverctl_pkg.local_placement import workspace_namespace

_FAULT_DUMP_PREFIX = 'tofu_faulthandler_'
_FAULT_DUMP_SUFFIX = '.log'
_SHM_DIR = '/dev/shm'


def _walk_frames(frame: FrameType | None, max_frames: int) -> tuple[list[list[typing.Any]], bool]:
    rows: list[list[typing.Any]] = []
    for _ in range(max(0, max_frames)):
        if frame is None:
            break
        code = frame.f_code
        rows.append([code.co_filename[:4096], frame.f_lineno, code.co_name[:512]])
        frame = frame.f_back
    return rows, frame is not None


def format_frame_stack(frame: FrameType | None, *, max_frames: int = 128,
                       max_bytes: int = 64 * 1024) -> str:
    """Format retained frame metadata without linecache/source I/O."""
    rows, has_more = _walk_frames(frame, max_frames)
    return _rust_call('server.fault_watchdog.format_frame_stack', {
        'frames': rows, 'has_more': has_more,
        'max_frames': int(max_frames), 'max_bytes': int(max_bytes),
    }, sanitize=True)


def capture_thread_stacks(*, max_bytes: int, max_frames: int = 128,
                          priority_thread_id: int | None = None) -> str:
    """Retain frames, then format within the existing fault-log byte budget."""
    frames = sys._current_frames()
    names = {thread.ident: thread.name for thread in threading.enumerate()}
    threads = []
    for ident, frame in frames.items():
        rows, has_more = _walk_frames(frame, max_frames)
        threads.append({
            'ident': ident,
            'name': names.get(ident, 'unknown'),
            'frames': rows,
            'has_more': has_more,
        })
    return _rust_call('server.fault_watchdog.capture_thread_stacks', {
        'threads': threads, 'max_bytes': int(max_bytes),
        'max_frames': int(max_frames), 'priority_thread_id': priority_thread_id,
    }, sanitize=True)


def _native_runtime_header():
    """Record bounded interpreter/core provenance before any native crash."""
    payload: dict[str, typing.Any] = {'python': sys.version, 'executable': sys.executable}
    try:
        import resource
        payload['core_rlimit_bytes'] = list(resource.getrlimit(resource.RLIMIT_CORE))
    except (ImportError, OSError, ValueError):
        pass
    for name, path in (
            ('core_pattern', '/proc/sys/kernel/core_pattern'),
            ('core_filter', '/proc/self/coredump_filter')):
        try:
            with open(path, encoding='utf-8') as source:
                payload[name] = source.read(4096).strip()
        except OSError:
            pass
    return _rust_call('server.fault_watchdog.native_runtime_header', payload)


class FaultSinks(typing.NamedTuple):
    """Open crash-sink handles plus the paths they were opened at."""
    durable_dir: str
    durable_path: str
    shm_path: str
    shm_prefix: str
    durable_log: typing.Any
    shm_log: typing.Any

    @classmethod
    def unarmed(cls, *, pid, default_log_dir, data_root):
        """Paths without handles, for importers that must never arm sinks."""
        plan = _rust_call('server.fault_watchdog.plan_unarmed_sinks', {
            'pid': int(pid), 'default_log_dir': default_log_dir,
            'shm_dir': _SHM_DIR, 'namespace': workspace_namespace(data_root),
        })
        return cls(
            durable_dir=plan['durable_dir'], durable_path=plan['durable_path'],
            shm_path=plan['shm_path'], shm_prefix=plan['shm_prefix'],
            durable_log=None, shm_log=None,
        )


def arm_faulthandler_sinks(*, pid, default_log_dir, data_root):
    """Open early crash sinks for the executable server, never an importer."""
    try:
        from lib.logging_pkg.log_policy import LOG_FILE_MODE as fault_file_mode
    except Exception as exc:
        logging.getLogger(__name__).debug('log policy unavailable, using default fault file mode: %s', exc)
        fault_file_mode = 0o600
    header = '=== faulthandler armed pid=%d at %s ===\n' % (pid, time.strftime('%Y-%m-%d %H:%M:%S'))
    header += _native_runtime_header()

    sinks = FaultSinks.unarmed(pid=pid, default_log_dir=default_log_dir, data_root=data_root)
    shm_log, durable_log = None, None
    try:
        shm_log = open(sinks.shm_path, 'w+', buffering=1)
        try:
            os.fchmod(shm_log.fileno(), fault_file_mode)
        except (AttributeError, OSError):
            os.chmod(sinks.shm_path, fault_file_mode)
        shm_log.write(header)
        faulthandler.enable(file=shm_log, all_threads=False)
    except (OSError, RuntimeError):
        if shm_log is not None:
            try:
                shm_log.close()
            except OSError:
                pass
        shm_log = None

    durable_dir, durable_path = sinks.durable_dir, sinks.durable_path
    try:
        from lib.log import LOG_DIR as writable_log_dir
        durable_dir = writable_log_dir
        durable_path = os.path.join(durable_dir, _FAULT_DUMP_PREFIX + '%d' % pid + _FAULT_DUMP_SUFFIX)
    except Exception as exc:
        logging.getLogger(__name__).debug('writable log dir resolution failed, keeping default: %s', exc)
    try:
        os.makedirs(durable_dir, exist_ok=True)
        durable_log = open(durable_path, 'w+', buffering=1)
        try:
            os.fchmod(durable_log.fileno(), fault_file_mode)
        except (AttributeError, OSError):
            os.chmod(durable_path, fault_file_mode)
        durable_log.write(header)
    except OSError:
        durable_log = None

    if shm_log is None:
        if durable_log is not None:
            faulthandler.enable(file=durable_log, all_threads=False)
        else:
            faulthandler.enable(all_threads=False)

    return FaultSinks(
        durable_dir=durable_dir, durable_path=durable_path,
        shm_path=sinks.shm_path, shm_prefix=sinks.shm_prefix,
        durable_log=durable_log, shm_log=shm_log,
    )


def _port_bound(port, host='127.0.0.1', timeout=0.5):
    """True iff a TCP connection to host:port succeeds (listener present)."""
    from tofu_db._loopback import create_connection
    try:
        with create_connection((host, port), timeout=timeout):
            return True
    except OSError as exc:
        if exc.errno in {
            errno.EADDRNOTAVAIL, errno.EADDRINUSE, errno.EMFILE, errno.ENFILE,
            errno.ENOBUFS, errno.ENOMEM,
        }:
            raise
        return False


def _listener_death_decide(was_bound, bound, misses, k):
    """Pure decision for the serve-listener watch."""
    wb, next_misses, lost = _rust_call('server.fault_watchdog.listener_death_decide', {
        'was_bound': bool(was_bound), 'bound': None if bound is None else bool(bound),
        'misses': int(misses), 'k': int(k),
    })
    return (wb, next_misses, lost)


def _parse_fault_dump_pid(basename, name_prefix=_FAULT_DUMP_PREFIX):
    """Extract the pid from ``<name_prefix><pid>.log`` (else None)."""
    return _rust_call('server.fault_watchdog.parse_fault_dump_pid', {
        'basename': basename, 'name_prefix': name_prefix,
    })


def _stale_candidates(directory, name_prefix, keep_basename):
    pattern = os.path.join(directory, name_prefix + '*' + _FAULT_DUMP_SUFFIX)
    entries = [[os.path.basename(p), p] for p in _glob.glob(pattern)]
    return _rust_call('server.fault_watchdog.filter_stale_candidates', {
        'entries': entries, 'name_prefix': name_prefix, 'keep_basename': keep_basename or '',
    })


def _prune_stale_fault_dumps(directory=_SHM_DIR, keep_basename='',
                             pid_alive=_pid_alive, logger=None, *, name_prefix):
    """Delete ``<name_prefix><pid>.log`` files in *directory* whose pid is dead."""
    removed = 0
    for item in _stale_candidates(directory, name_prefix, keep_basename):
        if pid_alive(item['pid']):
            continue
        try:
            os.unlink(item['path'])
            removed += 1
        except OSError as err:
            if logger is not None:
                logger.debug('[LoopWatch] could not prune %s: %s', item['path'], err)
    return removed


def _fault_dump_limits():
    """Return bounded per-file and stale-dump retention settings."""
    try:
        from lib.logging_pkg.log_policy import (
            stream_backup_count, stream_family_budget_bytes, stream_max_bytes,
        )
        return {
            'active_bytes': stream_max_bytes('faulthandler_process'),
            'stale_files': stream_backup_count('faulthandler_process'),
            'stale_bytes': stream_family_budget_bytes('faulthandler_process'),
        }
    except Exception as exc:
        logging.getLogger(__name__).debug('fault budget manifest unavailable: %s', exc)
    env_vals = {
        k: os.environ.get(v, '')
        for k, v in (
            ('max_bytes', 'TOFU_FAULT_DUMP_MAX_BYTES'),
            ('files', 'TOFU_FAULT_DUMP_FILES'),
            ('total_bytes', 'TOFU_FAULT_DUMP_TOTAL_BYTES'),
        )
    }
    return _rust_call('server.fault_watchdog.fallback_fault_dump_limits', env_vals)


def _trim_fault_sink_if_oversize(sink, max_bytes, *, header=''):
    """Reuse a live fd while bounding repeated recoverable stall dumps."""
    if sink is None or max_bytes <= 0:
        return False
    try:
        sink.flush()
        if os.fstat(sink.fileno()).st_size <= max_bytes:
            return False
        sink.seek(0)
        sink.truncate(0)
        if header:
            sink.write(header)
        sink.flush()
        return True
    except (OSError, ValueError):
        return False


def _reset_fault_sink(sink, *, header=''):
    """Keep only the newest manual durable dump on a live sink fd."""
    if sink is None:
        return False
    try:
        sink.flush()
        sink.seek(0)
        sink.truncate(0)
        if header:
            sink.write(header)
        sink.flush()
        return True
    except (OSError, ValueError):
        return False


def _prune_fault_dump_budget(directory, *, name_prefix, keep_basename='',
                             pid_alive=_pid_alive, max_dead_files=8,
                             max_dead_bytes=64 * 1024 * 1024):
    """Keep newest dead-process evidence within count and byte budgets."""
    dead = []
    for item in _stale_candidates(directory, name_prefix, keep_basename):
        if pid_alive(item['pid']):
            continue
        try:
            stat = os.stat(item['path'])
        except OSError:
            continue
        dead.append({
            'mtime_ns': stat.st_mtime_ns, 'base': item['base'],
            'path': item['path'], 'size': stat.st_size,
        })
    to_unlink = _rust_call('server.fault_watchdog.plan_budget_evictions', {
        'dead': dead, 'max_dead_files': int(max_dead_files),
        'max_dead_bytes': int(max_dead_bytes),
    })
    removed = 0
    for path in to_unlink:
        try:
            os.unlink(path)
            removed += 1
        except OSError:
            pass
    return removed


def prune_boot_fault_dumps(sinks):
    """Bound this instance's dead-process dumps once at boot."""
    limits = _fault_dump_limits()
    removed = {}
    for family, sink, path, name_prefix in (
            ('tmpfs', sinks.shm_log, sinks.shm_path, sinks.shm_prefix),
            ('durable', sinks.durable_log, sinks.durable_path, _FAULT_DUMP_PREFIX)):
        if sink is None:
            continue
        removed[family] = _prune_fault_dump_budget(
            os.path.dirname(path), name_prefix=name_prefix,
            keep_basename=os.path.basename(path),
            max_dead_files=limits['stale_files'],
            max_dead_bytes=limits['stale_bytes'])
    return removed


def _stall_pressure_context():
    """Compatibility hook consumed by the extracted loop watchdog owner."""
    return stall_pressure_context()


def _loop_stall_decide(age, threshold, already_dumped):
    """Pure decision for the loop-stall watchdog."""
    should_dump, next_latched = _rust_call('server.fault_watchdog.loop_stall_decide', {
        'age': float(age), 'threshold': float(threshold),
        'already_dumped': bool(already_dumped),
    })
    return (should_dump, next_latched)


def _extract_loop_top_frame(frame, project_root=None):
    """Return a one-line ``file:line in func`` locator for the STALL culprit."""
    if frame is None:
        return ''
    if project_root is None:
        project_root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    frames = []
    f = frame
    while f is not None:
        code = f.f_code
        fname = code.co_filename
        try:
            abspath = os.path.abspath(fname)
        except Exception as exc:
            logging.getLogger(__name__).debug('fault frame path classification failed: %s', exc)
            abspath = None
        frames.append([fname, abspath, f.f_lineno, code.co_name])
        f = f.f_back
    return _rust_call('server.fault_watchdog.extract_loop_top_frame', {
        'frames': frames, 'project_root': project_root, 'path_sep': os.sep,
    }, sanitize=True)

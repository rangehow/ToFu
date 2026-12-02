"""Single-instance startup lock + heartbeat wedge detection backed by Rust policy."""
import logging
import os
import time

from lib.runtime.runtime_paths import data_root as _tofu_data_root
from lib.server_boot._tail_bridge import call as _tail_call
from runtime_guards import pid_is_alive as _pid_alive

_IS_WINDOWS = os.name == 'nt'
_SERVE_MODE_FILE = '.last_serve_mode'


def _read_instance_lock_entry(lock_path):
    try:
        with open(lock_path, 'r') as f:
            line = f.readline() or ''
    except OSError:
        return None, None
    res = _tail_call('server_boot.parse_lock_entry', {'line': line})
    return res['pid'], res['host']


def _pid_is_live_server(pid):
    if _IS_WINDOWS:
        from lib.compat import is_process_alive
        return bool(is_process_alive(pid))
    if not _pid_alive(pid):
        return False
    try:
        with open('/proc/%d/cmdline' % pid, 'rb') as f:
            cmdline, readable = f.read().replace(b'\x00', b' ').decode('utf-8', 'replace'), True
    except (OSError, ValueError):
        cmdline, readable = '', False
    return bool(_tail_call('server_boot.classify_cmdline', {'cmdline': cmdline, 'readable': readable}))


def _heartbeat_dir():
    return os.path.dirname(_heartbeat_path())


def _heartbeat_path():
    from runtime_path_policy import get_runtime_base, instance_heartbeat_path
    return instance_heartbeat_path(os.path.join(get_runtime_base(), 'data'))


def _write_heartbeat(pid=None, ts=None, path=None, *, phase='serving'):
    pid = os.getpid() if pid is None else pid
    ts = time.time() if ts is None else ts
    path = path or _heartbeat_path()
    try:
        body = _tail_call('server_boot.format_heartbeat', {'pid': pid, 'ts': ts, 'phase': phase})
        os.makedirs(os.path.dirname(path), exist_ok=True)
        tmp = '%s.%d.tmp' % (path, pid)
        with open(tmp, 'w') as f:
            f.write(body)
        os.replace(tmp, path)
        return True
    except (OSError, ValueError, TypeError) as e:
        logging.getLogger('server').debug('[Heartbeat] write failed (%s) — letting the sidecar age', e)
        return False


def _read_raw_heartbeat(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError as e:
        logging.getLogger('server').debug('[Heartbeat] read failed/absent: %s', e)
        return None


def _read_heartbeat(path=None):
    raw = _read_raw_heartbeat(path or _heartbeat_path())
    if raw is None:
        return None, None
    res = _tail_call('server_boot.parse_heartbeat', {'raw': raw})
    return res['pid'], res['ts']


def _read_heartbeat_state(path=None):
    raw = _read_raw_heartbeat(path or _heartbeat_path())
    return None if raw is None else _tail_call('server_boot.parse_heartbeat', {'raw': raw})['state']


def _heartbeat_thresholds():
    return _tail_call('server_boot.heartbeat_thresholds', {
        'loop_env': os.environ.get('TOFU_LOOP_HEARTBEAT_SECS', ''),
        'boot_env': os.environ.get('TOFU_BOOT_HEARTBEAT_GRACE_SECS', ''),
    })


def _heartbeat_stale_threshold():
    return float(_heartbeat_thresholds()['serving'])


def _boot_heartbeat_stale_threshold():
    return float(_heartbeat_thresholds()['booting'])


def _serve_mode_path():
    return os.path.join(_tofu_data_root(), _SERVE_MODE_FILE)


def _record_serve_mode(mode, path=None):
    validated = _tail_call('server_boot.validate_serve_mode', {'mode': mode}, sanitize=True, strict=False)
    path = path or _serve_mode_path()
    try:
        from lib.json_store import write_text_atomic
        write_text_atomic(path, validated + '\n')
    except Exception as e:
        logging.getLogger('server').warning('[TLS] could not record serve mode to %s: %s', path, e)


def _holder_wedge_age(pid, now=None, path=None):
    raw = _read_raw_heartbeat(path or _heartbeat_path())
    if raw is None:
        return None
    return _tail_call('server_boot.eval_wedge_age', {
        'raw_heartbeat': raw, 'pid': pid, 'now': time.time() if now is None else now,
        'loop_env': os.environ.get('TOFU_LOOP_HEARTBEAT_SECS', ''),
        'boot_env': os.environ.get('TOFU_BOOT_HEARTBEAT_GRACE_SECS', ''),
    })


def _reclaim_stale_instance_lock(lock_path, hostname, logger):
    pid, host = _read_instance_lock_entry(lock_path)
    threshold = _heartbeat_stale_threshold()
    req = {'pid': pid, 'host': host, 'hostname': hostname, 'serving_threshold': threshold}
    decision = _tail_call('server_boot.decide_reclaim', req)
    if decision['action'] == 'check_live':
        live = bool(_pid_is_live_server(pid))
        req.update(is_live_server=live, wedge_age=_holder_wedge_age(pid) if live else None)
        decision = _tail_call('server_boot.decide_reclaim', req)
    if decision['log_level'] and decision['log_message']:
        getattr(logger, decision['log_level'])('%s', decision['log_message'])
    if decision['action'] != 'reclaim':
        return False
    try:
        os.unlink(lock_path)
        return True
    except OSError as e:
        logger.critical('[Lock] failed to unlink stale lock %s: %s', lock_path, e)
        return False


def _retire_previous_host(fd, lock_path, hostname, logger):
    try:
        fd.seek(0)
        entry, era_line = fd.readline() or '', fd.readline() or ''
    except OSError:
        return
    plan = _tail_call('server_boot.plan_host_era_retirement', {
        'entry_line': entry, 'era_line': '', 'hostname': hostname, 'current_owner': None,
    })
    if plan['action'] == 'retire_host':
        from lib.process_owner import record_host_retired
        host = plan['host']
        try:
            record_host_retired(host, os.path.join(os.path.dirname(os.path.abspath(lock_path)), 'process-exits'), evidence=plan['evidence'])
            logger.warning('[Lock] host %s handed this data root to %s (its server pid %s); recorded its retirement', host, hostname, plan['pid_str'])
        except (OSError, ValueError) as e:
            logger.warning('[Lock] could not record retirement of host %s: %s', host, e)
    elif era_line.strip():
        _retire_previous_era(entry.strip(), era_line.strip(), lock_path, hostname, logger)


def _retire_previous_era(entry, era_line, lock_path, host, logger):
    from lib.process_owner import process_owner, record_era_retired
    plan = _tail_call('server_boot.plan_host_era_retirement', {
        'entry_line': entry, 'era_line': era_line, 'hostname': host, 'current_owner': process_owner(),
    }, sanitize=True, strict=False)
    if plan['action'] != 'retire_era':
        return
    try:
        record_era_retired(plan['record_era'], os.path.join(os.path.dirname(os.path.abspath(lock_path)), 'process-exits'), evidence=plan['evidence'])
        logger.warning('[Lock] serving era %s of host %s ended (its server %s); recorded its retirement', plan['era'], host, entry)
    except (OSError, ValueError) as e:
        logger.warning('[Lock] could not record retirement of era %s: %s', plan['era'], e)


def _lock_stamp(hostname):
    from lib.process_owner import process_owner
    return _tail_call('server_boot.format_lock_stamp', {
        'pid': os.getpid(), 'hostname': hostname, 'current_owner': process_owner(),
    }, sanitize=True, strict=False)


class InstanceLockUnavailable(RuntimeError):
    pass


class _FlockLock:
    supports_stale_reclaim = True

    def __init__(self, fcntl_module):
        self._fcntl = fcntl_module

    def acquire(self, fd):
        self._fcntl.flock(fd.fileno(), self._fcntl.LOCK_EX | self._fcntl.LOCK_NB)


class _MsvcrtByteRangeLock:
    supports_stale_reclaim, LOCK_BYTES = False, 1

    def __init__(self, msvcrt_module):
        self._msvcrt = msvcrt_module

    def acquire(self, fd):
        fd.seek(0)
        self._msvcrt.locking(fd.fileno(), self._msvcrt.LK_NBLCK, self.LOCK_BYTES)


def _platform_lock_adapter():
    if _IS_WINDOWS:
        try:
            import msvcrt
            return _MsvcrtByteRangeLock(msvcrt)
        except ImportError as e:
            raise InstanceLockUnavailable('msvcrt is unavailable, so no exclusive instance lock can be taken') from e
    try:
        import fcntl
        return _FlockLock(fcntl)
    except ImportError as e:
        raise InstanceLockUnavailable('neither fcntl (POSIX) nor msvcrt (Windows) is available') from e


def _acquire_instance_lock(lock_path, logger, hostname=None, allow_reclaim=True, *, mark_booting=False):
    if hostname is None:
        import socket as _s
        hostname = _s.gethostname()
    try:
        lock = _platform_lock_adapter()
    except InstanceLockUnavailable as e:
        logger.critical('[Lock] no OS single-instance lock primitive (%s) — refusing to run without mutual exclusion', e)
        return False, None
    try:
        if not os.path.exists(lock_path):
            open(lock_path, 'a').close()
        fd = open(lock_path, 'r+')
    except OSError as e:
        logger.critical('[Lock] cannot open lock file %s (%s) — refusing to run without an instance lock', lock_path, e)
        return False, None
    try:
        lock.acquire(fd)
    except (IOError, OSError):
        fd.close()
        if allow_reclaim and lock.supports_stale_reclaim and _reclaim_stale_instance_lock(lock_path, hostname, logger):
            ok2, fd2 = _acquire_instance_lock(lock_path, logger, hostname=hostname, allow_reclaim=False, mark_booting=mark_booting)
            if ok2 and fd2 is not None:
                logger.info('[Lock] reclaimed stale lock and acquired fresh instance lock (pid=%d)', os.getpid())
            else:
                logger.critical('[Lock] reclaimed stale lock but STILL could not acquire the instance lock — refusing to start. Set TOFU_SKIP_LOCK=1 to override.')
            return ok2, fd2
        return False, None
    _retire_previous_host(fd, lock_path, hostname, logger)
    try:
        fd.seek(0)
        fd.truncate()
        fd.write(_lock_stamp(hostname))
        fd.flush()
    except OSError as e:
        logger.debug('[Lock] could not stamp lock identity: %s', e)
    if mark_booting:
        _write_heartbeat(pid=os.getpid(), phase='booting')
    return True, fd


class ProjectOwnedByAnotherServer(RuntimeError):
    def __init__(self, project_path, lock_path, pid, host, cmdline, message=None):
        self.project_path, self.lock_path = project_path, lock_path
        self.pid, self.host, self.cmdline = pid, host, cmdline
        if message is None:
            message = _tail_call('server_boot.format_project_owned_msg', {
                'project_path': str(project_path), 'lock_path': str(lock_path),
                'pid': pid, 'host': host, 'cmdline': cmdline,
            })
        super().__init__(message)


def _proc_cmdline(pid):
    try:
        with open('/proc/%d/cmdline' % pid, 'rb') as f:
            return f.read().replace(b'\x00', b' ').decode('utf-8', 'replace').strip() or None
    except (OSError, ValueError):
        return None


def refuse_project_owned_by_another_server(project_path, own_lock_path, hostname=None):
    project_lock = os.path.join(os.path.realpath(project_path), 'data', '.server.lock')
    pid, host = _read_instance_lock_entry(project_lock)
    req = {
        'project_path': project_path, 'project_lock': project_lock,
        'project_lock_real': os.path.realpath(project_lock), 'own_lock_real': os.path.realpath(own_lock_path),
        'pid': pid, 'host': host, 'self_pid': os.getpid(), 'hostname': hostname,
    }
    decision = _tail_call('server_boot.decide_project_ownership', req)
    if decision['action'] == 'need_hostname':
        import socket as _s
        req['hostname'] = _s.gethostname()
        decision = _tail_call('server_boot.decide_project_ownership', req)
    if decision['action'] == 'check_live':
        live = bool(_pid_is_live_server(pid))
        req.update(is_live_server=live, cmdline=_proc_cmdline(pid) if live else None)
        decision = _tail_call('server_boot.decide_project_ownership', req)
    if decision['action'] == 'refuse':
        raise ProjectOwnedByAnotherServer(
            project_path, project_lock, decision['pid'], decision['host'], decision['cmdline'], decision['message'],
        )

"""mlockall gate helpers (co-located for test monkeypatch seams)."""

import os
import sys

from lib.runtime._rust_bridge import call as _rust_call


def _read_optional_files(paths):
    contents = []
    for path in paths:
        try:
            with open(path, 'r') as fh:
                contents.append(fh.read())
        except OSError:
            contents.append(None)
    return contents


def _tofu_path_is_fuse(_path):
    """Best-effort: True if *_path* sits on a FUSE filesystem."""
    try:
        with open('/proc/self/mountinfo', 'r') as fh:
            mountinfo = fh.read()
    except OSError:
        return False
    return bool(_rust_call('server.mlock.path_is_fuse', {
        'path': os.path.abspath(_path), 'mountinfo': mountinfo,
    }))


def _tofu_cgroup_mem_limit_bytes():
    """cgroup memory limit in bytes, or None if unlimited/unknown."""
    contents = _read_optional_files((
        '/sys/fs/cgroup/memory.max',
        '/sys/fs/cgroup/memory/memory.limit_in_bytes',
    ))
    return _rust_call('server.mlock.parse_cgroup_limit', {'contents': contents})


def _tofu_cgroup_mem_usage_bytes():
    """Current cgroup memory usage in bytes, or None if unknown."""
    contents = _read_optional_files((
        '/sys/fs/cgroup/memory.current',
        '/sys/fs/cgroup/memory/memory.usage_in_bytes',
    ))
    return _rust_call('server.mlock.parse_cgroup_usage', {'contents': contents})


def _tofu_should_mlock():
    """Decide whether mlockall is worth it. Returns (do_it, reason)."""
    mode_res = _rust_call('server.mlock.decide_mode', {
        'raw_mode': os.environ.get('TOFU_MLOCK', 'off'),
    })
    if mode_res['decided']:
        return mode_res['do_it'], mode_res['reason']
    project_root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    on_fuse = _tofu_path_is_fuse(project_root) or _tofu_path_is_fuse(sys.prefix)
    limit = _tofu_cgroup_mem_limit_bytes() if on_fuse else None
    min_gb_raw = os.environ.get('TOFU_MLOCK_MIN_LIMIT_GB', '8')
    limit_res = _rust_call('server.mlock.evaluate_limit', {
        'on_fuse': on_fuse, 'limit_bytes': limit, 'min_limit_gb_raw': min_gb_raw,
    })
    if not limit_res['need_usage']:
        return limit_res['do_it'], limit_res['reason']
    usage = _tofu_cgroup_mem_usage_bytes()
    usage_res = _rust_call('server.mlock.evaluate_usage', {
        'limit_bytes': limit,
        'usage_bytes': usage,
        'min_limit_gb_raw': min_gb_raw,
        'max_usage_pct_raw': os.environ.get('TOFU_MLOCK_MAX_USAGE_PCT', '85'),
    })
    return usage_res['do_it'], usage_res['reason']

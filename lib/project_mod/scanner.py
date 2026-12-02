"""Project path registration and utility functions.

Background scanning has been removed — the LLM relies entirely on
search_files, find_files, read_files, and bounded ``ls`` routing through
run_command to explore projects.
"""
import os
import time

from lib.error_envelope import BadRequest
from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.config import (
    BINARY_EXTENSIONS,
    DATA_EXTENSIONS,
    IGNORE_FILES,
    _lock,
    _make_root_state,
    _roots,
    _state,
    get_state,
)
from lib.project_mod.modifications import _start_new_session

logger = get_logger(__name__)


def _warm_tree_indexes(*paths):
    """Kick background tree-index builds for freshly registered roots.

    The persistent file index (lib/project_mod/tree_index.py) is what keeps
    search_files / find_files off the live directory walk on FUSE / cross-DC
    mounts.  Warming here means the index usually exists before the model's
    first search query lands.  Non-blocking and best-effort.
    """
    try:
        from lib.project_mod import tree_index
        for p in paths:
            if p:
                tree_index.warm(p)
    except Exception as e:
        logger.debug('[Project] tree-index warm skipped: %s', e)


def ensure_project_state(path_str, extra_paths=None, conv_id=None, readonly_paths=None):
    """Ensure the server's project state matches the given path(s)."""
    if not path_str:
        return False
    abs_path = os.path.abspath(os.path.expanduser(path_str))
    if not os.path.isdir(abs_path):
        return False
    abs_extras = _rust_bridge.call('scan_normalize_extras', {
        'abs_path': abs_path,
        'extra_paths': [os.path.abspath(os.path.expanduser(ep)) for ep in (extra_paths or ())],
    })
    if conv_id:
        try:
            from lib.project_mod.config import set_conv_roots
            set_conv_roots(conv_id, abs_path, extras=abs_extras, readonly_paths=readonly_paths)
        except Exception as e:
            logger.warning('[Project] set_conv_roots failed conv=%s: %s', conv_id or '?', e)
        _warm_tree_indexes(abs_path, *abs_extras)
        return True
    with _lock:
        if _state.get('path') == abs_path:
            current_extra = {rs['path'] for rs in _roots.values() if rs['path'] != abs_path}
            if set(abs_extras) == current_extra:
                return True
    try:
        if abs_extras:
            set_project_paths([abs_path] + abs_extras, readonly_paths=readonly_paths)
        else:
            set_project(abs_path, readonly_paths=readonly_paths)
        _warm_tree_indexes(abs_path, *abs_extras)
        return True
    except Exception as e:
        logger.warning('[Project] ensure_project_state failed for %s (+%d extras): %s',
                       abs_path, len(abs_extras), e)
    return False


def find_git_root(path_str):
    """Nearest ancestor of ``path_str`` (inclusive) containing a ``.git`` marker."""
    current = os.path.abspath(os.path.expanduser(path_str))
    return _rust_bridge.call('scan_find_git_root', {'abs_path': current})


def git_current_branch(path_str):
    """Best-effort current git branch for ``path_str``.

    Resolves the enclosing work tree via :func:`find_git_root` and asks git
    for the checked-out branch. Returns ``''`` when the path is not inside a
    repository, git is unavailable, or HEAD is detached (in that case callers
    may still want the root, just no branch name). Never raises — the project
    status payload treats the branch as advisory context, so a failing probe
    degrades to ``''`` rather than breaking the whole response.
    """
    root = find_git_root(path_str)
    if not root:
        return ''
    try:
        import subprocess
        out = subprocess.run(
            ['git', '-C', root, 'branch', '--show-current'],
            capture_output=True, text=True, timeout=3, check=False,
        )
        if out.returncode != 0:
            return ''
        return (out.stdout or '').strip()
    except Exception as e:  # pragma: no cover - subprocess/OS edge cases
        logger.debug('[Project] git branch probe failed for %s: %s', root, e)
        return ''


def set_project(path_str, readonly_paths=None):
    """Validate path and register it as the active project (Rust plan)."""
    from lib.project_mod.config import _normalise_readonly_set
    abs_path = os.path.abspath(os.path.expanduser(path_str))
    if not os.path.isdir(abs_path):
        raise BadRequest(f'Directory not found: {abs_path}', field='path')
    _ro_set = _normalise_readonly_set(readonly_paths)
    _start_new_session(abs_path)
    now_ms = int(time.time() * 1000)
    with _lock:
        old_path = _state.get('path')
        old_roots = list(_roots.keys())
        plan = _rust_bridge.call('scan_plan_set_project', {
            'abs_path': abs_path, 'ro_set': sorted(_ro_set), 'old_path': old_path,
            'roots': {rn: {'path': rs['path']} for rn, rs in _roots.items()}, 'now_ms': now_ms,
        })
        _state.update(plan['state_update'])
        name = plan['name']
        if plan['clear_roots']:
            _roots.clear()
        if plan['replace_stale'] and name in _roots:
            del _roots[name]
        if name not in _roots:
            _roots[name] = _make_root_state(abs_path, access=plan['access'])
        _roots[name]['scanning'] = False
        _roots[name]['scannedAt'] = now_ms
        _roots[name]['access'] = plan['access']
    logger.info('[Project] set_project: %s → %s (same_primary=%s, old_roots=%s, new_roots=%s)',
                old_path, abs_path, plan['same_primary'], old_roots, list(_roots.keys()))
    try:
        from lib.cross_dc import cross_dc_warning, get_latency_class
        lat_class = get_latency_class(abs_path)
        if lat_class in ('slow', 'very_slow'):
            logger.warning('[Project] %s', cross_dc_warning(abs_path))
    except Exception as e:
        logger.debug('[Project] Cross-DC check skipped: %s', e)
    _warm_tree_indexes(abs_path)
    return get_state()


def set_project_paths(paths, readonly_paths=None):
    """Set multiple project paths atomically (Rust reconciliation)."""
    if not paths:
        raise BadRequest("At least one path is required", field='paths')
    from lib.project_mod.config import _normalise_readonly_set
    _ro_set = _normalise_readonly_set(readonly_paths)
    with _lock:
        current_primary = _state.get('path')
        current_roots = {rn: {'path': rs['path'], 'access': rs.get('access', 'rw')}
                         for rn, rs in _roots.items()}
    rec = _rust_bridge.call('scan_reconcile_paths', {
        'paths': [os.path.abspath(os.path.expanduser(p)) for p in paths],
        'ro_set': sorted(_ro_set),
        'current_primary': current_primary,
        'current_roots': current_roots,
    })
    if not rec['ok']:
        raise BadRequest(rec['error'], field='paths')
    primary, extras = rec['primary'], rec['extras']
    if rec['exact_reconciliation']:
        logger.debug('[Project] set_project_paths: exact reconciliation no-op roots=%d', 1 + len(extras))
        return get_state()
    set_project(primary, readonly_paths=readonly_paths)
    for rn in rec['to_remove']:
        try:
            remove_project_root(rn)
            logger.info('[Project] set_project_paths: pruned stale extra root %s', rn)
        except Exception as e:
            logger.warning('[Project] set_project_paths: failed to prune %s: %s', rn, e)
    for ep in extras:
        try:
            add_project_root(ep, access='ro' if ep in _ro_set else 'rw')
        except Exception as e:
            logger.debug('[Scanner] add_project_root failed for %s, skipping: %s', ep, e, exc_info=True)
    return get_state()


def add_project_root(path_str, name=None, access='rw'):
    """Add an additional root directory to the workspace (Rust plan)."""
    abs_path = os.path.abspath(os.path.expanduser(path_str))
    if not os.path.isdir(abs_path):
        raise ValueError(f'Directory not found: {abs_path}')
    with _lock:
        plan = _rust_bridge.call('scan_plan_add_root', {
            'abs_path': abs_path, 'name': name, 'access': access,
            'primary_path': _state['path'],
            'roots': {rn: {'path': rs['path']} for rn, rs in _roots.items()},
        })
        rname = plan['name']
        if plan['action'] == 'refresh':
            _roots[rname]['access'] = plan['access']
            return _get_roots_info()
        _roots[rname] = _make_root_state(abs_path, access=plan['access'])
        _roots[rname]['scanning'] = False
        _roots[rname]['scannedAt'] = int(time.time() * 1000)
    logger.info('[Project] add_project_root: [%s] %s', rname, abs_path)
    _warm_tree_indexes(abs_path)
    return _get_roots_info()


def remove_project_root(name):
    """Remove an extra root from the workspace. Cannot remove the primary root (Rust check)."""
    with _lock:
        _rust_bridge.call('scan_remove_root_check', {
            'name': name, 'primary_path': _state['path'],
            'roots': {rn: {'path': rs['path']} for rn, rs in _roots.items()},
        })
        del _roots[name]
    return _get_roots_info()


def list_roots():
    """Return info about all workspace roots."""
    return _get_roots_info()


def _get_roots_info():
    with _lock:
        snap = {rn: {'path': rs['path'], 'fileCount': rs['fileCount'],
                     'dirCount': rs['dirCount'], 'totalSize': rs['totalSize'],
                     'scanning': rs['scanning'], 'access': rs.get('access', 'rw')}
                for rn, rs in _roots.items()}
        primary = _state['path']
    return _rust_bridge.call('scan_format_roots_info', {
        'roots': snap, 'primary_path': primary,
    })



# _scan_root_worker and _scan_worker removed — scanning is no longer performed.
# The LLM uses tools (list_dir, search_files, etc.) to explore projects on demand.


def clear_project():
    with _lock:
        _state.update({
            'path': None, 'tree': None,
            'fileCount': 0, 'dirCount': 0, 'totalSize': 0,
            'languages': {}, 'scannedAt': 0,
            'scanning': False, 'scanProgress': '', 'scanDetail': '',
        })
        _roots.clear()


def rescan():
    """Re-scan is now a no-op since scanning was removed.

    Returns the current state for backward compatibility.
    """
    with _lock:
        path = _state['path']
    if not path:
        raise ValueError('No project set')
    return get_state()


# ═══════════════════════════════════════════════════════
#  Fast scanning with os.scandir + progress callback
# ═══════════════════════════════════════════════════════

def _should_ignore(filename):
    return bool(_rust_bridge.call('scan_should_ignore', {
        'filename': filename,
        'ignore_files': sorted(IGNORE_FILES),
        'binary_exts': sorted(BINARY_EXTENSIONS),
    }))


def _is_data_file(filename, size=0):
    return bool(_rust_bridge.call('scan_is_data_file', {
        'filename': filename,
        'size': int(size),
        'data_exts': sorted(DATA_EXTENSIONS),
    }))


def _is_likely_data_content(text, threshold=0.6):
    return bool(_rust_bridge.call('scan_is_likely_data_content', {
        'text': text, 'threshold': float(threshold),
    }))


def _fmt_size(n):
    return _rust_bridge.call('scan_fmt_size', {'n': int(n)})


def _estimate_lines(size, ext):
    return int(_rust_bridge.call('scan_estimate_lines', {
        'size': int(size), 'ext': ext or '',
    }))


def _safe_path(base, rel):
    if not base:
        raise ValueError('No project base path')
    resolved = _rust_bridge.call('scan_safe_path_resolve', {
        'base': os.path.abspath(base),
        'rel': rel or '',
        'home': os.environ.get('HOME'),
    })
    from lib.project_mod.abs_path_guard import enforce_abs_read
    enforce_abs_read(resolved)
    return resolved

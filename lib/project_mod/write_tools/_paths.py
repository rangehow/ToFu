"""lib/project_mod/write_tools/_paths.py — the write-path CORE.

Containment, temp-scratch classification, same-repo worktree detection, and
modification attribution are backed by ``tofu-project-cli``
(``packages/tofu-project/src/write_paths_core.rs``).
"""

import os
import tempfile
import threading

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.config import _lock, _roots
from lib.project_mod.scanner import _safe_path, add_project_root

logger = get_logger(__name__)


def _temp_roots():
    """Return the normalized set of temp-directory roots (cached on function)."""
    cached = getattr(_temp_roots, '_cache', None)
    if cached is not None:
        return cached
    roots = set()
    try:
        roots.add(os.path.realpath(tempfile.gettempdir()))
    except Exception as e:
        logger.debug('[WriteTools] gettempdir failed: %s', e)
    for fallback in ('/tmp', '/var/tmp'):
        try:
            if os.path.isdir(fallback):
                roots.add(os.path.realpath(fallback))
        except OSError as e:
            logger.debug('[WriteTools] temp fallback %s stat failed: %s', fallback, e)
    roots.discard('')
    _temp_roots._cache = roots
    return roots


def _is_temp_path(abs_path):
    if not abs_path:
        return False
    return bool(_rust_bridge.call('wp_is_temp_path', {
        'abs_path': str(abs_path), 'temp_roots': sorted(_temp_roots()),
    }))


_root_signal = threading.local()


def _signal_root_added(root_name, root_path):
    pending = getattr(_root_signal, 'pending', None)
    if pending is None:
        pending = []
        _root_signal.pending = pending
    pending.append({'rootName': root_name, 'path': root_path})


def drain_root_added_signals():
    pending = getattr(_root_signal, 'pending', None)
    if not pending:
        return []
    _root_signal.pending = []
    return pending


_FORBIDDEN_CREATE_ROOTS = (
    '/', '/etc', '/usr', '/bin', '/sbin', '/boot',
    '/sys', '/proc', '/dev', '/var', '/lib', '/lib32', '/lib64', '/root',
    'C:\\', 'C:\\Windows', 'C:\\Program Files', 'C:\\Program Files (x86)',
)


def _home_dir():
    try:
        home = os.path.expanduser('~')
        return home if home and home != '~' else None
    except (OSError, KeyError):
        return None


def _is_forbidden_create_path(abs_path):
    if not abs_path:
        return True
    return bool(_rust_bridge.call('wp_is_forbidden_create', {
        'abs_path': str(abs_path), 'home': _home_dir(),
    }))


class OutsideWorkspaceError(ValueError):
    """An absolute-path write targets a location outside every registered root."""

    def __init__(self, abs_path, anchor):
        self.abs_path = abs_path
        self.anchor = anchor
        super().__init__(
            f'Refusing to write to {abs_path}: it is outside every registered '
            f'workspace root. Write inside a registered root or a git worktree '
            f'of one, use the temp directory for scratch files, or ask the user '
            f'to add "{anchor}" to the workspace.')


def _git_common_dir(checkout_path):
    if not checkout_path:
        return None
    return _rust_bridge.call('wp_git_common_dir', {'checkout_path': str(checkout_path)})


def _same_repo_checkout_root(anchor, roots_snapshot):
    if not anchor:
        return None
    return _rust_bridge.call('wp_same_repo_checkout_root', {
        'anchor': str(anchor), 'roots_snapshot': [str(r) for r in roots_snapshot],
    })


def _is_same_repo_worktree(abs_path, anchor, roots_snapshot):
    return _same_repo_checkout_root(anchor, roots_snapshot) is not None


def _nearest_existing_dir(abs_path):
    return _rust_bridge.call('wp_nearest_existing_dir', {'abs_path': str(abs_path)})


def _enforce_not_readonly(target, conv_id=None):
    from lib.project_mod.config import ReadOnlyRootError, is_readonly_path
    from lib.project_mod.tool_admission import enforce_workspace_target
    enforce_workspace_target(target)
    if is_readonly_path(target, conv_id=conv_id):
        raise ReadOnlyRootError(
            f'Refusing to write to {target}: it is inside a READ-ONLY '
            f'workspace root. This root was attached for reference only — '
            f'reads/greps are allowed but edits are not. Write to a '
            f'writable root instead (or ask the user to make this root '
            f'writable).')


def _resolve_write_path(base, rel_path, conv_id=None):
    if rel_path and (rel_path.startswith('/') or rel_path.startswith('~')):
        abs_path = os.path.abspath(os.path.expanduser(rel_path))
        _enforce_not_readonly(abs_path, conv_id=conv_id)
        from lib.project_mod.abs_path_guard import enforce_abs_write
        enforce_abs_write(abs_path)
        from lib.project_mod.config import _scoped_root_policy, get_conv_roots
        view = _scoped_root_policy(conv_id)
        with _lock:
            roots_snapshot = [] if view is not None else [rs['path'] for rs in _roots.values()]
        if conv_id:
            roots_snapshot += [rs['path'] for rs in get_conv_roots(conv_id).values()]
        verdict = _rust_bridge.call('wp_classify_abs_write', {
            'abs_path': abs_path,
            'roots_snapshot': roots_snapshot,
            'temp_roots': sorted(_temp_roots()),
            'home': _home_dir(),
        })
        kind = verdict['kind']
        if kind == 'in_root':
            _enforce_not_readonly(abs_path, conv_id=conv_id)
            return abs_path
        if kind == 'temp_scratch':
            logger.debug('[WriteTools] temp-dir scratch write (untracked, no root '
                         'registered): %s', abs_path)
            return abs_path
        if kind == 'forbidden':
            raise ValueError(
                f'Refusing to write to system path {abs_path}. '
                f'Choose a user-writable location.')
        if kind == 'outside':
            raise OutsideWorkspaceError(abs_path, verdict['anchor'])
        if kind == 'worktree_register':
            anchor = verdict['anchor']
            try:
                _anchor_norm = os.path.abspath(anchor).rstrip(os.sep) or anchor
                if conv_id:
                    from lib.project_mod.config import (
                        add_conv_root, get_conv_roots, set_conv_roots,
                    )
                    _existing = any(
                        (os.path.abspath(rs['path']).rstrip(os.sep) or rs['path']) == _anchor_norm
                        for rs in get_conv_roots(conv_id).values()
                    )
                    _rname = add_conv_root(conv_id, anchor, name=os.path.basename(anchor))
                    if _rname is None:
                        _base_abs = os.path.abspath(os.path.expanduser(base)) if base else ''
                        if _base_abs and os.path.isdir(_base_abs):
                            set_conv_roots(conv_id, _base_abs)
                            _rname = add_conv_root(conv_id, anchor, name=os.path.basename(anchor))
                        if _rname is None:
                            logger.warning('[WriteTools] conv=%s has no scoped '
                                           'registry and no usable primary; '
                                           'resolving %s without registering a '
                                           'root (no global pollution)', conv_id, abs_path)
                            _enforce_not_readonly(abs_path, conv_id=conv_id)
                            return abs_path
                    if not _existing:
                        _signal_root_added(_rname or os.path.basename(anchor), anchor)
                else:
                    _new_name = None
                    with _lock:
                        for rn, rs in _roots.items():
                            if (os.path.abspath(rs['path']).rstrip(os.sep) or rs['path']) == _anchor_norm:
                                _new_name = rn
                                break
                    if _new_name is None:
                        try:
                            add_project_root(anchor, name=os.path.basename(anchor))
                            with _lock:
                                for rn, rs in _roots.items():
                                    if (os.path.abspath(rs['path']).rstrip(os.sep)
                                            or rs['path']) == _anchor_norm:
                                        _new_name = rn
                                        break
                        except Exception as e:
                            logger.warning('[WriteTools] global add_project_root '
                                           'failed for %s: %s', anchor, e)
                    _signal_root_added(_new_name or os.path.basename(anchor), anchor)
                _enforce_not_readonly(abs_path, conv_id=conv_id)
                return abs_path
            except Exception as e:
                logger.warning('[WriteTools] Auto-register of %s failed: %s', anchor, e)
                raise ValueError(
                    f'Cannot write to {abs_path}: failed to register a workspace '
                    f'root for it ({e}).'
                ) from e
        raise ValueError(
            f'Absolute path {abs_path} could not be resolved to a writable '
            f'workspace location. Write inside a registered root (or use a '
            f'"rootname:relative" path), a git worktree of one, or the temp '
            f'directory for scratch files.')
    target = _safe_path(base, rel_path)
    _enforce_not_readonly(target, conv_id=conv_id)
    return target


def _mod_attribution(target, base, rel_path, conv_id=None):
    if not (rel_path and (rel_path.startswith('/') or rel_path.startswith('~'))):
        return base, rel_path
    try:
        abs_target = os.path.abspath(os.path.expanduser(target))
    except Exception as e:
        logger.debug('[WriteTools] _mod_attribution abspath failed for %s: %s', target, e)
        return base, rel_path
    try:
        if conv_id:
            from lib.project_mod.config import get_conv_roots
            roots_snapshot = [rs['path'] for rs in get_conv_roots(conv_id).values()]
        else:
            with _lock:
                roots_snapshot = [rs['path'] for rs in _roots.values()]
    except Exception as e:
        logger.debug('[WriteTools] _mod_attribution roots snapshot failed: %s', e)
        roots_snapshot = []
    res = _rust_bridge.call('wp_mod_attribution', {
        'abs_target': abs_target,
        'base': str(base),
        'rel_path': str(rel_path),
        'roots_snapshot': [os.path.abspath(r) for r in roots_snapshot],
    })
    return res[0], res[1]


def _should_record_modification(target, conv_id=None):
    try:
        abs_target = os.path.abspath(os.path.expanduser(target))
    except Exception as e:
        logger.debug('[WriteTools] _should_record_modification abspath failed for %s: %s',
                     target, e)
        return True
    if conv_id:
        from lib.project_mod.config import get_conv_roots
        roots_snapshot = [rs['path'] for rs in get_conv_roots(conv_id).values()]
    else:
        with _lock:
            roots_snapshot = [rs['path'] for rs in _roots.values()]
    return bool(_rust_bridge.call('wp_should_record_mod', {
        'abs_target': abs_target,
        'roots_snapshot': [os.path.abspath(r) for r in roots_snapshot],
        'temp_roots': sorted(_temp_roots()),
    }))

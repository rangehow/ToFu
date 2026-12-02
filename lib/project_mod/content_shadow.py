"""Demand-filled local file cache for indexed project search.

Manifest/owner validation, integrity checking, safe copy, orphan cleanup,
candidate selection, and retention scanning run in Rust (`content_shadow_core.rs`);
Python retains POSIX flock leases, thread scheduling, and test-injectable seams.
"""
from __future__ import annotations

from collections import OrderedDict
from contextlib import contextmanager
from dataclasses import dataclass, field
import base64
import hashlib
import os
from pathlib import Path
import shutil
import stat
import threading
import time

from lib.project_mod import _rust_bridge
from serverctl_pkg import local_placement
from bootstrap_pkg.resource_policy_generated import RESOURCE_FALLBACKS


def _limit(value, default):
    try:
        return max(0, int(value))
    except ValueError:
        return default


_ENABLED = os.environ.get('TOFU_CONTENT_SHADOW', '1').lower() not in ('0', 'false', 'off')
_DEFAULTS = RESOURCE_FALLBACKS['personal']
_MAX_FILE_BYTES = _limit(os.environ.get('TOFU_CONTENT_SHADOW_MAX_FILE_BYTES', ''),
                         _DEFAULTS['TOFU_CONTENT_SHADOW_MAX_FILE_BYTES'])
_MIN_FILE_BYTES = 64 * 1024
_ROOT_MAX_FILES = _limit(os.environ.get('TOFU_CONTENT_SHADOW_ROOT_MAX_FILES', ''),
                         _DEFAULTS['TOFU_CONTENT_SHADOW_ROOT_MAX_FILES'])
_ROOT_MAX_BYTES = _limit(os.environ.get('TOFU_CONTENT_SHADOW_ROOT_MAX_BYTES', ''),
                         _DEFAULTS['TOFU_CONTENT_SHADOW_ROOT_MAX_BYTES'])
_GLOBAL_MAX_BYTES = _limit(os.environ.get('TOFU_CONTENT_SHADOW_GLOBAL_MAX_BYTES', ''),
                           _DEFAULTS['TOFU_CONTENT_SHADOW_GLOBAL_MAX_BYTES'])
_SYNC_ROUND_FILES = 2000
_SYNC_ROUND_BYTES = 64 * 1024 * 1024
_SYNC_ROUND_SECONDS = 0.25
_TTL_SECONDS = 7 * 24 * 60 * 60
_FORMAT = 'tofu.content-shadow/v2'
_HOT_REQUESTS = 3
_HEAT_TTL_SECONDS = 10 * 60
_HEAT_MAX_ENTRIES = 8192
_UNSTABLE_BACKOFF_SECONDS = 60
_lock = threading.Lock()
_workers: dict[str, threading.Thread] = {}
_heat: OrderedDict[tuple[str, str], tuple[int, float]] = OrderedDict()
_unstable: OrderedDict[str, float] = OrderedDict()


def _home(root):
    if os.name != 'posix':
        return None
    override = os.environ.get('TOFU_CONTENT_SHADOW_DIR', '').strip()
    if override:
        path = Path(override)
        if not path.is_absolute():
            return None
    else:
        placement = local_placement.index_cache_placement(root)
        if not placement.selected:
            return None
        path = Path(placement.root) / 'content'
    source = os.path.realpath(root)
    if os.path.commonpath((source, os.path.realpath(path))) == source:
        return None
    local_placement.ensure_private_directory(path)
    return path


def _root_dir(root, home):
    return home / hashlib.sha256(os.fsencode(root)).hexdigest()


def _relative(root, path):
    return _rust_bridge.call('cs_relative', {'root': str(root), 'path': str(path)})


def _identity(path):
    return _rust_bridge.call('cs_identity', {'path': str(path)})


@contextmanager
def _lease(directory, exclusive=False):
    import fcntl
    fd = None
    try:
        name = (directory.parent / ('.lease-' + directory.name[:2])
                if len(directory.name) == 64 else Path(str(directory) + '.lock'))
        fd = os.open(name, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        metadata = os.fstat(fd)
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid()
                or metadata.st_nlink != 1 or stat.S_IMODE(metadata.st_mode) & 0o077):
            raise OSError('unsafe cache lease')
        fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
    except OSError:
        if fd is not None:
            os.close(fd)
        fd = None
    try:
        yield fd is not None
    finally:
        if fd is not None:
            os.close(fd)


def _manifest(directory):
    return _rust_bridge.call('cs_read_manifest', {'directory': str(directory), 'format': _FORMAT})


def _owned(directory, root=None):
    return bool(_rust_bridge.call('cs_owned', {
        'directory': str(directory), 'format': _FORMAT, 'root': root,
    }))


def _claim_root(directory, root):
    return bool(_rust_bridge.call('cs_claim_root', {
        'directory': str(directory), 'format': _FORMAT, 'root': str(root),
    }))


def _publish(directory, manifest):
    _rust_bridge.call('cs_publish_manifest', {'directory': str(directory), 'manifest': manifest})


def _cached_path(directory, relative):
    return directory / hashlib.sha256(os.fsencode(relative)).hexdigest()


def _entry_bytes(size, relative, *, allocated=0):
    return _rust_bridge.call(
        'cs_entry_bytes',
        {'size': int(size), 'relative': str(relative), 'allocated': int(allocated)},
    )


def _hot_candidates(root, candidates):
    now = time.monotonic()
    selected = []
    with _lock:
        for path in candidates:
            key = (root, path)
            count, seen = _heat.pop(key, (0, now))
            count = count + 1 if now - seen <= _HEAT_TTL_SECONDS else 1
            if count >= _HOT_REQUESTS:
                selected.append(path)
            else:
                _heat[key] = (count, now)
        while len(_heat) > _HEAT_MAX_ENTRIES:
            _heat.popitem(last=False)
    return selected


def _valid_cached(directory, relative, state):
    return bool(_rust_bridge.call('cs_valid_cached', {
        'directory': str(directory), 'relative': str(relative), 'state': state,
    }))


@dataclass
class CandidateView:
    paths: list[str]
    root: str = ''
    replacements: dict[str, str] = field(default_factory=dict)
    identities: dict[str, list] = field(default_factory=dict)
    executor: object = None

    def current(self):
        from lib.observability import map_in_io_groups
        try:
            current = all(map_in_io_groups(
                self.executor, list(self.identities.items()),
                lambda item: _identity(item[0]) == item[1]))
        except (OSError, ValueError):
            current = False
        if not current:
            with _lock:
                _unstable[self.root] = time.monotonic() + _UNSTABLE_BACKOFF_SECONDS
                _unstable.move_to_end(self.root)
                while len(_unstable) > 256:
                    _unstable.popitem(last=False)
        return current

    def rewrite(self, raw):
        if not self.replacements:
            return raw
        out_b64 = _rust_bridge.call(
            'cs_rewrite_bytes',
            {'raw_b64': base64.b64encode(raw).decode('ascii'),
             'replacements': self.replacements},
        )
        return base64.b64decode(out_b64)

    def rewrite_withheld(self, withheld):
        if not withheld or not self.replacements:
            return withheld
        rewritten = _rust_bridge.call(
            'cs_rewrite_withheld',
            {'withheld': {**withheld, 'files': [list(row) for row in withheld.get('files', ())]},
             'replacements': self.replacements},
        )
        return {**rewritten, 'files': tuple(tuple(row) for row in rewritten.get('files', ()))}


@contextmanager
def candidate_view(root, candidates, *, entry=None):
    """Keep hits leased until search and freshness verification have finished."""
    root = os.path.abspath(root)
    view = CandidateView(candidates, root=root)
    with _lock:
        cooling = _unstable.get(root, 0) > time.monotonic()
    if cooling:
        yield view
        return
    pending, used = [], []
    home = None
    try:
        home = _home(root) if _ENABLED else None
    except OSError:
        pass
    if home is None:
        yield view
        return
    directory = _root_dir(root, home)
    try:
        with _lease(directory) as held:
            if held:
                entries = _manifest(directory).get('entries', {})
                sel = _rust_bridge.call('cs_select_candidates', {
                    'root': root,
                    'candidates': list(candidates),
                    'entries': entries,
                    'entry_paths': list(entry.paths) if entry is not None else None,
                    'entry_sizes': list(entry.sizes) if entry is not None else None,
                    'min_file_bytes': _MIN_FILE_BYTES,
                    'max_file_bytes': _MAX_FILE_BYTES,
                    'sync_round_files': _SYNC_ROUND_FILES,
                })
                candidates_to_check = sel['candidates_to_check']
                pending = sel['pending']
                hits = (_rust_bridge.call('cs_check_candidates', {
                    'directory': str(directory), 'items': candidates_to_check,
                }) if candidates_to_check else [])
                for item, hit in zip(candidates_to_check, hits):
                    if not hit:
                        if len(pending) < _SYNC_ROUND_FILES:
                            pending.append(item['path'])
                        continue
                    cached = str(_cached_path(directory, item['relative']))
                    if not view.replacements:
                        view.paths = list(candidates)
                    view.paths[item['index']] = cached
                    view.replacements[cached] = item['path']
                    view.identities[item['path']] = item['state']['identity']
                    used.append(item['relative'])
                if view.replacements:
                    try:
                        os.utime(directory / 'manifest.json')
                    except OSError:
                        pass
            yield view
    finally:
        if view.executor is not None:
            view.executor.shutdown(wait=True, cancel_futures=False)
        warm(root, _hot_candidates(root, pending), home=home, used=used)


def _copy(root, path, directory, relative, identity):
    if not local_placement.source_timestamp_is_stable(*identity[3:5]):
        return None
    return _rust_bridge.call('cs_copy_file', {
        'path': str(path), 'directory': str(directory),
        'relative': str(relative), 'identity': list(identity),
        'now_s': time.time(),
    })


def _prune(home, keep=None):
    """Evict idle roots under byte/inode pressure; active readers always win."""
    with _lease(home / '.retention', exclusive=True) as held:
        if not held:
            return
        scanned = _rust_bridge.call('cs_prune_scan', {'home': str(home), 'format': _FORMAT})
        total = scanned['total']
        keep_str = str(keep) if keep is not None else None
        for used, dir_str, size in scanned['roots']:
            if dir_str == keep_str:
                continue
            if (total <= _GLOBAL_MAX_BYTES and time.time() - used < _TTL_SECONDS
                    and local_placement.has_free_space(home)):
                continue
            directory = Path(dir_str)
            with _lease(directory, exclusive=True) as claimed:
                if claimed and not directory.is_symlink():
                    shutil.rmtree(directory)
                    total -= size


def _sync_worker(root, candidates, home, used_paths=()):
    directory = _root_dir(root, home)
    try:
        _prune(home)
        with _lease(directory, exclusive=True) as held:
            if not held:
                return
            local_placement.ensure_private_directory(directory)
            if not _claim_root(directory, root):
                return
            manifest = _manifest(directory)
            if not manifest:
                manifest = {'format': _FORMAT, 'root': root, 'entries': {}}
                _publish(directory, manifest)
            if manifest.get('root') != root:
                return
            entries = manifest.get('entries', {})
            for relative in used_paths:
                if relative in entries:
                    entries[relative]['used'] = time.time()
            _rust_bridge.call('cs_reclaim_orphans', {
                'directory': str(directory), 'entry_relatives': list(entries.keys()),
            })
            used = sum(state['storageBytes'] for state in entries.values())
            copied = copied_bytes = 0
            deadline = time.monotonic() + _SYNC_ROUND_SECONDS
            cap_bytes = min(_ROOT_MAX_BYTES, _GLOBAL_MAX_BYTES)
            for path in candidates:
                if (copied >= _SYNC_ROUND_FILES or copied_bytes >= _SYNC_ROUND_BYTES
                        or time.monotonic() >= deadline):
                    break
                relative = _relative(root, path)
                try:
                    identity = _identity(path)
                    size = identity[2]
                    required = _entry_bytes(size, relative)
                    if not _MIN_FILE_BYTES <= size <= min(_MAX_FILE_BYTES, cap_bytes):
                        continue
                    old = entries.get(relative)
                    if old and old['identity'] == identity and _valid_cached(directory, relative, old):
                        old['used'] = time.time()
                        continue
                    while entries and (used + required > cap_bytes
                            or len(entries) >= _ROOT_MAX_FILES
                            or not local_placement.has_free_space(home, required)):
                        victim = min(entries, key=lambda rel: entries[rel].get('used', 0))
                        state = entries.pop(victim)
                        _cached_path(directory, victim).unlink(missing_ok=True)
                        used -= state['storageBytes']
                    if (not _ROOT_MAX_FILES or used + required > cap_bytes
                            or not local_placement.has_free_space(home, required)):
                        break
                    state = _copy(root, path, directory, relative, identity)
                    if state:
                        if relative in entries:
                            used -= entries[relative]['storageBytes']
                        entries[relative] = state
                        used += state['storageBytes']
                        copied += 1
                        copied_bytes += size
                except (OSError, ValueError):
                    continue
            _publish(directory, {'format': _FORMAT, 'root': root, 'entries': entries})
        _prune(home, keep=directory)
    except (OSError, ValueError, KeyError, TypeError):
        pass
    finally:
        with _lock:
            _workers.pop(root, None)


def warm(root, candidates, *, home=None, used=()):
    if not _ENABLED or not candidates:
        return
    try:
        home = home or _home(root)
        if home is None:
            return
        with _lock:
            if root in _workers or _unstable.get(root, 0) > time.monotonic():
                return
            worker = threading.Thread(target=_sync_worker,
                                      args=(root, list(candidates), home, tuple(used)),
                                      name='content-shadow-sync', daemon=True)
            _workers[root] = worker
            try:
                worker.start()
            except (OSError, RuntimeError):
                _workers.pop(root, None)
    except OSError:
        pass


def invalidate(root):
    """Invalidate only an idle cache. Busy readers verify freshness themselves."""
    try:
        home = _home(root)
        if home is None:
            return
        directory = _root_dir(root, home)
        with _lease(directory, exclusive=True) as held:
            if held and _owned(directory, root):
                shutil.rmtree(directory)
    except OSError:
        pass


def shadow_metrics():
    with _lock:
        return {'enabled': _ENABLED, 'workers': len(_workers)}

"""lib/memory/storage/_files.py — per-memory-file I/O + Rust record assembly/eligibility."""

import os
import stat
import sys
from typing import NamedTuple

from lib.json_store import write_text_atomic
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import MEMORY_FRONTMATTER_READ_MAX_CHARS
from lib.memory.resource_policy import memory_metadata_cache_budget
from lib.observability import (
    IO_GROUP_COUNT, IO_GROUP_MIN_ITEMS, InstrumentedThreadPoolExecutor, map_in_io_groups,
)

from ._dirs import _ensure_dir
from ._frontmatter import _coerce_str_list, _copy_metadata_value, _parse_frontmatter
from ._metadata_cache import (
    MEMORY_METADATA_FINGERPRINT_SETTLE_NS, MemoryFileFingerprint, MemoryMetadataCache,
)

logger = get_logger(__name__)
_cache_entries, _cache_bytes = memory_metadata_cache_budget()
_metadata_cache = MemoryMetadataCache(max_entries=_cache_entries, max_bytes=_cache_bytes)


class _MemoryEnvelopeLimitError(ValueError):
    """A frontmatter envelope exceeded its bounded metadata read budget."""


def _lifecycle_from_meta(meta):
    return _rb.call('storage', {'action': 'lifecycle_from_meta', 'meta': _copy_metadata_value(meta)})


def is_active_lesson(memory) -> bool:
    return bool(_rb.call('storage', {'action': 'is_active_lesson', 'memory': memory or {}}))


def _resolve_env_present(req_env, pkg_id, owner_user_id=None):
    present = []
    for var in req_env:
        if os.environ.get(var):
            present.append(var)
        elif pkg_id:
            try:
                from lib.skills.env import vault_has_env
                if vault_has_env(pkg_id, var, owner_user_id=owner_user_id):
                    present.append(var)
            except Exception as e:
                logger.debug('vault env probe failed for %s: %s', var, e)
    return present


def _check_memory_eligible(mem, owner_user_id=None):
    req_env = _coerce_str_list(mem.get('requires_env'))
    env_present = _resolve_env_present(req_env, mem.get('id') if mem.get('is_package') else '', owner_user_id)
    res = _rb.call('storage', {
        'action': 'check_eligible',
        'memory': {k: mem.get(k) for k in ('always', 'requires_bins', 'requires_any_bins', 'requires_env', 'requires_os')},
        'path_env': os.environ.get('PATH', ''), 'env_present': env_present, 'platform': sys.platform,
    })
    return bool(res[0]), list(res[1])


def _read_memory_source(filepath, *, include_body=True, body_char_limit=None):
    if body_char_limit is not None and (
        isinstance(body_char_limit, bool) or not isinstance(body_char_limit, int) or body_char_limit < 0
    ):
        raise ValueError('body_char_limit must be a non-negative integer')
    with open(filepath, encoding='utf-8') as source:
        if include_body and body_char_limit is None:
            return source.read()
        first_budget = (min(MEMORY_FRONTMATTER_READ_MAX_CHARS, max(4, body_char_limit))
                        if include_body else MEMORY_FRONTMATTER_READ_MAX_CHARS)
        first = source.readline(first_budget + 1)
        if len(first) > first_budget:
            if include_body:
                return first[:body_char_limit]
            if first.startswith('---'):
                raise _MemoryEnvelopeLimitError(
                    f'memory frontmatter exceeds the {MEMORY_FRONTMATTER_READ_MAX_CHARS:,}-character limit')
            return ''
        if first.strip() != '---':
            return '' if not include_body else (first + source.read(max(0, body_char_limit - len(first))))[:body_char_limit]
        lines, retained = [first], len(first)
        while retained <= MEMORY_FRONTMATTER_READ_MAX_CHARS:
            remaining = MEMORY_FRONTMATTER_READ_MAX_CHARS - retained
            line = source.readline(remaining + 1)
            if not line:
                return ''
            if len(line) > remaining:
                raise _MemoryEnvelopeLimitError(
                    f'memory frontmatter exceeds the {MEMORY_FRONTMATTER_READ_MAX_CHARS:,}-character limit')
            lines.append(line)
            retained += len(line)
            if line.strip() == '---':
                env = ''.join(lines)
                return env if not include_body else env + source.read(body_char_limit)
        return ''


def _memory_file_fingerprint_from_stat(st) -> MemoryFileFingerprint:
    return (int(st.st_dev), int(st.st_ino), int(st.st_size), int(st.st_mtime_ns), int(st.st_ctime_ns))


def _memory_file_fingerprint(filepath: str) -> MemoryFileFingerprint:
    return _memory_file_fingerprint_from_stat(os.stat(filepath))


def _validate_memory_record_view(record_view, *, include_body):
    _rb.call('storage', {'action': 'validate_record_view', 'record_view': str(record_view), 'include_body': bool(include_body)})


def _intern_retrieval_record(rec, cached_meta=None):
    name, desc, trig = rec['name'], rec['description'], rec['trigger']
    if cached_meta is not None:
        if isinstance(cached_meta.get('name'), str) and cached_meta['name'] == name:
            name = cached_meta['name']
        if isinstance(cached_meta.get('description'), str) and cached_meta['description'] == desc:
            desc = cached_meta['description']
        if isinstance(cached_meta.get('trigger'), str) and cached_meta['trigger'] == trig:
            trig = cached_meta['trigger']
    tags, scope, pkg = rec['tags'], rec['scope'], rec['package_dir']
    out = {
        'id': name if rec['id'] == name else rec['id'], 'name': name, 'description': desc,
        'trigger': sys.intern(trig) if isinstance(trig, str) and len(trig) <= 16 else trig,
        'enabled': rec['enabled'],
        'tags': [sys.intern(t) if isinstance(t, str) and len(t) <= 32 else t for t in tags] if isinstance(tags, list) else tags,
        'scope': sys.intern(scope) if isinstance(scope, str) else scope,
        'filepath': rec['filepath'], 'is_package': rec['is_package'],
        'package_dir': sys.intern(pkg) if isinstance(pkg, str) and len(pkg) <= 16 else pkg,
        'eligible': rec['eligible'],
    }
    if 'status' in rec:
        out['status'] = sys.intern(rec['status']) if isinstance(rec['status'], str) else rec['status']
    if 'sensitive' in rec:
        out['sensitive'] = rec['sensitive']
    return out


def _project_memory_record(memory, record_view):
    if record_view == 'complete':
        return memory
    projected = _rb.call('storage', {'action': 'project_record', 'memory': memory, 'record_view': record_view})
    return _intern_retrieval_record(projected) if record_view == 'retrieval' else projected


def _memory_from_file(filepath, scope='global', package_dir=None, memory_id_override=None,
                      owner_user_id=None, include_body=True, body_char_limit=None,
                      fingerprint_hint=None, record_view='complete'):
    _validate_memory_record_view(record_view, include_body=include_body)
    cached, identity = False, ''
    try:
        if include_body:
            text = (_read_memory_source(filepath, include_body=True) if body_char_limit is None
                    else _read_memory_source(filepath, include_body=True, body_char_limit=body_char_limit))
            meta, body = _parse_frontmatter(text)
        else:
            identity = os.path.abspath(filepath)
            fp_before = fingerprint_hint if fingerprint_hint is not None else _memory_file_fingerprint(filepath)
            cached, meta = _metadata_cache.lookup_readonly(identity, fp_before)
            body = ''
            if not cached:
                started_ns = _metadata_cache.clock_ns()
                meta, _ = _parse_frontmatter(_read_memory_source(filepath, include_body=False))
                fp_after = _memory_file_fingerprint(filepath)
                if fp_after == fp_before:
                    _metadata_cache.store(identity, fp_after, meta, read_started_ns=started_ns)
    except (OSError, UnicodeError, _MemoryEnvelopeLimitError):
        logger.debug('Failed to read memory file %s', filepath, exc_info=True)
        return None

    env_present = []
    if 'requires_env' in meta or 'metadata' in meta:
        env_req = ({'action': 'required_env_keys', 'cache_handle': _metadata_cache.handle(), 'cache_identity': identity}
                   if cached else {'action': 'required_env_keys', 'meta': _copy_metadata_value(meta)})
        req_env = _rb.call('storage', env_req)
        if req_env:
            pkg_id = (memory_id_override or os.path.splitext(os.path.basename(filepath))[0]) if package_dir else ''
            env_present = _resolve_env_present(req_env, pkg_id, owner_user_id)

    payload = {
        'action': 'assemble_and_check', 'body': body, 'filepath': filepath, 'scope': scope,
        'package_dir': package_dir or '', 'memory_id_override': memory_id_override or '',
        'read_sidecars': bool(package_dir), 'path_env': os.environ.get('PATH', ''),
        'env_present': env_present, 'platform': sys.platform, 'record_view': record_view,
    }
    if cached:
        payload['cache_handle'], payload['cache_identity'] = _metadata_cache.handle(), identity
    else:
        payload['meta'] = _copy_metadata_value(meta)
    mem = _rb.call('storage', payload)
    return _intern_retrieval_record(mem, meta if cached else None) if record_view == 'retrieval' else mem


def _write_memory_file(filepath, mem):
    _ensure_dir(os.path.dirname(filepath))
    res = _rb.call('storage', {'action': 'serialize_markdown', 'memory': mem})
    write_text_atomic(filepath, res['content'])
    return res['updated']


def _sorted_visible_dir_entries(dirpath):
    try:
        with os.scandir(dirpath) as iterator:
            return sorted((e for e in iterator if not e.name.startswith('.')), key=lambda e: e.name)
    except OSError:
        logger.debug('Failed to enumerate memory directory %s', dirpath, exc_info=True)
        return []


def _read_entry_record(is_flat, entry, scope, include_body, record_view='complete'):
    try:
        if is_flat:
            fp = None if include_body else _memory_file_fingerprint_from_stat(entry.stat(follow_symlinks=False))
            return _memory_from_file(entry.path, scope=scope, include_body=include_body,
                                     fingerprint_hint=fp, record_view=record_view)
        if not entry.is_dir(follow_symlinks=False) or (scope == 'project' and entry.name == 'global'):
            return None
        skill_md = os.path.join(entry.path, 'SKILL.md')
        if not (os.path.isfile(skill_md) and not os.path.islink(skill_md)):
            return None
        return _memory_from_file(skill_md, scope=scope, package_dir=entry.path,
                                 memory_id_override=entry.name, include_body=include_body, record_view=record_view)
    except OSError:
        logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
        return None


def _classified_entries(dirpath):
    flats, pkgs = [], []
    for entry in _sorted_visible_dir_entries(dirpath):
        try:
            flat = entry.name.endswith('.md') and entry.is_file(follow_symlinks=False)
        except OSError:
            logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
            continue
        (flats if flat else pkgs).append(entry)
    return [(True, e) for e in flats] + [(False, e) for e in pkgs]


def _read_in_io_groups(items, read):
    executor = None
    if len(items) >= IO_GROUP_MIN_ITEMS:
        try:
            executor = InstrumentedThreadPoolExecutor(
                max_workers=IO_GROUP_COUNT, metric_pool='memory-listing', thread_name_prefix='memory-listing')
        except RuntimeError:
            executor = None
    try:
        return map_in_io_groups(executor, items, read)
    finally:
        if executor is not None:
            executor.shutdown(wait=True)


def _list_skill_packages_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    return [m for e in _sorted_visible_dir_entries(dirpath)
            if (m := _read_entry_record(False, e, scope, include_body, record_view)) is not None]


def _list_memories_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    items = _classified_entries(dirpath)
    return [m for m in _read_in_io_groups(items, lambda p: _read_entry_record(p[0], p[1], scope, include_body, record_view))
            if m is not None]


def _iter_memories_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    for is_flat, entry in _classified_entries(dirpath):
        memory = _read_entry_record(is_flat, entry, scope, include_body, record_view)
        if memory is not None:
            yield memory


class ListedMemoryEntry(NamedTuple):
    name: str
    record: dict
    fingerprint: MemoryFileFingerprint | None
    reusable: bool


def _read_listed_entry(is_flat, entry, scope, previous=None):
    if not is_flat:
        memory = _read_entry_record(False, entry, scope, False, 'complete')
        return None if memory is None else ListedMemoryEntry(entry.name, _project_memory_record(memory, 'retrieval'), None, False)
    observed_ns = _metadata_cache.clock_ns()
    try:
        fp = _memory_file_fingerprint_from_stat(entry.stat(follow_symlinks=False))
    except OSError:
        logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
        return None
    if previous is not None and previous.reusable and previous.fingerprint == fp:
        return previous
    memory = _memory_from_file(entry.path, scope=scope, include_body=False, fingerprint_hint=fp, record_view='complete')
    if memory is None:
        return None
    settled = (observed_ns - max(fp[3], fp[4]) >= MEMORY_METADATA_FINGERPRINT_SETTLE_NS)
    req_free = bool(memory['always']) or not any(memory[k] for k in ('requires_bins', 'requires_any_bins', 'requires_env', 'requires_os'))
    return ListedMemoryEntry(entry.name, _project_memory_record(memory, 'retrieval'), fp, settled and req_free)


def _list_entries_in_dir(dirpath, scope, previous=None, *, overlap=True):
    known = previous or {}
    items = _classified_entries(dirpath)
    read = lambda p: _read_listed_entry(p[0], p[1], scope, known.get(p[1].name))
    entries = _read_in_io_groups(items, read) if overlap else [read(p) for p in items]
    return [entry for entry in entries if entry is not None]


def _read_named_listed_entry(dirpath, scope, name):
    if name.startswith('.'):
        return None
    path = os.path.join(dirpath, name)
    try:
        st = os.lstat(path)
    except OSError:
        return None
    class _E:
        __slots__ = ('name', 'path')
        def stat(self, *, follow_symlinks=True): return st
        def is_file(self, *, follow_symlinks=True): return stat.S_ISREG(st.st_mode)
        def is_dir(self, *, follow_symlinks=True): return stat.S_ISDIR(st.st_mode)
    entry = _E()
    entry.name, entry.path = name, path
    return _read_listed_entry(name.endswith('.md') and stat.S_ISREG(st.st_mode), entry, scope)


def _memory_summary_from_id_in_dir(dirpath, memory_id, scope='global'):
    if memory_id.startswith('.'):
        return None
    flat_path = os.path.join(dirpath, f'{memory_id}.md')
    if os.path.isfile(flat_path) and not os.path.islink(flat_path):
        memory = _memory_from_file(flat_path, scope=scope, include_body=False)
        if memory is not None:
            return memory
    if scope == 'project' and memory_id == 'global':
        return None
    pkg_dir = os.path.join(dirpath, memory_id)
    skill_path = os.path.join(pkg_dir, 'SKILL.md')
    if os.path.isdir(pkg_dir) and not os.path.islink(pkg_dir) and os.path.isfile(skill_path) and not os.path.islink(skill_path):
        return _memory_from_file(skill_path, scope=scope, package_dir=pkg_dir, memory_id_override=memory_id, include_body=False)
    return None


def _make_memory_id(name):
    return _rb.call('storage', {'action': 'make_memory_id', 'name': name})

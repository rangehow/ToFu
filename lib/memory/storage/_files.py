"""lib/memory/storage/_files.py — per-memory-file I/O + Rust record assembly/eligibility."""

from collections.abc import Mapping
import json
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
    IO_GROUP_COUNT,
    IO_GROUP_MIN_ITEMS,
    InstrumentedThreadPoolExecutor,
    map_in_io_groups,
)

from ._dirs import _ensure_dir
from ._frontmatter import _coerce_str_list, _copy_metadata_value, _parse_frontmatter
from ._metadata_cache import (
    MEMORY_METADATA_FINGERPRINT_SETTLE_NS,
    MemoryFileFingerprint,
    MemoryMetadataCache,
)

logger = get_logger(__name__)

_metadata_cache_entries, _metadata_cache_bytes = memory_metadata_cache_budget()
_metadata_cache = MemoryMetadataCache(
    max_entries=_metadata_cache_entries,
    max_bytes=_metadata_cache_bytes,
)

_MEMORY_RETRIEVAL_RECORD_KEYS = (
    'id', 'name', 'description', 'trigger', 'enabled', 'tags',
    'scope', 'filepath', 'is_package', 'package_dir', 'eligible',
)
_RUNTIME_REQUIREMENT_KEYS = ('requires_bins', 'requires_any_bins', 'requires_env', 'requires_os')


class _MemoryEnvelopeLimitError(ValueError):
    """A frontmatter envelope exceeded its bounded metadata read budget."""


def _lifecycle_from_meta(meta):
    return _rb.call('storage', {'action': 'lifecycle_from_meta', 'meta': _copy_metadata_value(meta)})


def is_active_lesson(memory) -> bool:
    return bool(_rb.call('storage', {'action': 'is_active_lesson', 'memory': memory or {}}))


def _check_memory_eligible(mem, owner_user_id=None):
    """Check whether a memory's runtime requirements are satisfied (Rust-backed)."""
    required_env = _coerce_str_list(mem.get('requires_env'))
    env_present = []
    for var in required_env:
        if os.environ.get(var):
            env_present.append(var)
            continue
        if mem.get('is_package') and mem.get('id'):
            try:
                from lib.skills.env import vault_has_env
                if vault_has_env(mem['id'], var, owner_user_id=owner_user_id):
                    env_present.append(var)
            except Exception as e:
                logger.debug('vault env probe failed for %s: %s', var, e)
    res = _rb.call('storage', {
        'action': 'check_eligible',
        'memory': {
            k: mem.get(k) for k in (
                'always', 'requires_bins', 'requires_any_bins', 'requires_env', 'requires_os'
            )
        },
        'path_env': os.environ.get('PATH', ''),
        'env_present': env_present,
        'platform': sys.platform,
    })
    return bool(res[0]), list(res[1])


def _read_memory_source(filepath, *, include_body=True, body_char_limit=None):
    """Read a memory document or only its closed frontmatter envelope."""
    if body_char_limit is not None:
        if isinstance(body_char_limit, bool) or not isinstance(body_char_limit, int) or body_char_limit < 0:
            raise ValueError('body_char_limit must be a non-negative integer')
    with open(filepath, encoding='utf-8') as source:
        if include_body and body_char_limit is None:
            return source.read()
        first_line_budget = (min(MEMORY_FRONTMATTER_READ_MAX_CHARS, max(4, body_char_limit))
                             if include_body else MEMORY_FRONTMATTER_READ_MAX_CHARS)
        first_line = source.readline(first_line_budget + 1)
        if len(first_line) > first_line_budget:
            if include_body:
                return first_line[:body_char_limit]
            if first_line.startswith('---'):
                raise _MemoryEnvelopeLimitError(
                    f'memory frontmatter exceeds the {MEMORY_FRONTMATTER_READ_MAX_CHARS:,}-character limit')
            return ''
        if first_line.strip() != '---':
            if not include_body:
                return ''
            remaining = max(0, body_char_limit - len(first_line))
            return (first_line + source.read(remaining))[:body_char_limit]
        frontmatter_lines = [first_line]
        retained_chars = len(first_line)
        while retained_chars <= MEMORY_FRONTMATTER_READ_MAX_CHARS:
            remaining = MEMORY_FRONTMATTER_READ_MAX_CHARS - retained_chars
            line = source.readline(remaining + 1)
            if not line:
                return ''
            if len(line) > remaining:
                raise _MemoryEnvelopeLimitError(
                    f'memory frontmatter exceeds the {MEMORY_FRONTMATTER_READ_MAX_CHARS:,}-character limit')
            frontmatter_lines.append(line)
            retained_chars += len(line)
            if line.strip() == '---':
                envelope = ''.join(frontmatter_lines)
                return envelope if not include_body else envelope + source.read(body_char_limit)
        return ''


def _memory_file_fingerprint_from_stat(st) -> MemoryFileFingerprint:
    return (int(st.st_dev), int(st.st_ino), int(st.st_size), int(st.st_mtime_ns), int(st.st_ctime_ns))


def _memory_file_fingerprint(filepath: str) -> MemoryFileFingerprint:
    return _memory_file_fingerprint_from_stat(os.stat(filepath))


def _validate_memory_record_view(record_view, *, include_body):
    _rb.call('storage', {
        'action': 'validate_record_view',
        'record_view': str(record_view),
        'include_body': bool(include_body),
    })


def _intern_retrieval_record(rec, cached_meta=None):
    tags = rec['tags']
    trig = rec['trigger']
    scope = rec['scope']
    pkg = rec['package_dir']
    mem_id = rec['id']
    name = rec['name']
    desc = rec['description']
    if cached_meta is not None:
        c_name = cached_meta.get('name')
        if isinstance(c_name, str) and c_name == name:
            name = c_name
        c_desc = cached_meta.get('description')
        if isinstance(c_desc, str) and c_desc == desc:
            desc = c_desc
        c_trig = cached_meta.get('trigger')
        if isinstance(c_trig, str) and c_trig == trig:
            trig = c_trig
    if mem_id == name:
        mem_id = name
    out = {
        'id': mem_id,
        'name': name,
        'description': desc,
        'trigger': sys.intern(trig) if isinstance(trig, str) and len(trig) <= 16 else trig,
        'enabled': rec['enabled'],
        'tags': [sys.intern(t) if isinstance(t, str) and len(t) <= 32 else t for t in tags] if isinstance(tags, list) else tags,
        'scope': sys.intern(scope) if isinstance(scope, str) else scope,
        'filepath': rec['filepath'],
        'is_package': rec['is_package'],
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
    projected = _rb.call('storage', {
        'action': 'project_record', 'memory': memory, 'record_view': record_view,
    })
    return _intern_retrieval_record(projected) if record_view == 'retrieval' else projected


def _openai_yaml_implicit_policy(package_dir):
    path = os.path.join(package_dir, 'agents', 'openai.yaml')
    try:
        if os.path.islink(path) or not os.path.isfile(path) or os.path.getsize(path) > 4_096:
            return None
        with open(path, encoding='utf-8') as handle:
            text = handle.read(4_097)
        if len(text) > 4_096:
            return None
        return _rb.call('frontmatter', {'action': 'parse_openai_yaml_policy', 'text': text})
    except Exception as e:
        logger.debug('Failed to read openai.yaml policy in %s: %s', package_dir, e)
        return None


def _read_package_sidecars(package_dir):
    catalog_id, origin = '', None
    marker = os.path.join(package_dir, '.catalog_id')
    if os.path.isfile(marker):
        try:
            with open(marker, encoding='utf-8') as cf:
                raw = cf.read(129).strip()
            if len(raw) <= 128:
                catalog_id = raw
        except OSError as e:
            logger.debug('Failed to read .catalog_id in %s: %s', package_dir, e)
    origin_path = os.path.join(package_dir, '.skill-origin.json')
    if os.path.isfile(origin_path) and not os.path.islink(origin_path):
        try:
            with open(origin_path, encoding='utf-8') as handle:
                raw_origin = handle.read(4_097)
            if len(raw_origin) <= 4_096:
                parsed = json.loads(raw_origin)
                if isinstance(parsed, dict):
                    origin = parsed
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as e:
            logger.debug('Failed to read skill origin in %s: %s', package_dir, e)
    return catalog_id, origin


def _memory_from_file(filepath, scope='global', package_dir=None,
                      memory_id_override=None, owner_user_id=None,
                      include_body=True, body_char_limit=None,
                      fingerprint_hint=None, record_view='complete'):
    """Read one memory file and assemble its record via Rust."""
    _validate_memory_record_view(record_view, include_body=include_body)
    cached = False
    identity = ''
    try:
        if include_body:
            text = (_read_memory_source(filepath, include_body=True)
                    if body_char_limit is None
                    else _read_memory_source(filepath, include_body=True, body_char_limit=body_char_limit))
            meta, body = _parse_frontmatter(text)
        else:
            identity = os.path.abspath(filepath)
            fingerprint_before = (fingerprint_hint if fingerprint_hint is not None
                                  else _memory_file_fingerprint(filepath))
            cached, meta = _metadata_cache.lookup_readonly(identity, fingerprint_before)
            body = ''
            if not cached:
                read_started_ns = _metadata_cache.clock_ns()
                text = _read_memory_source(filepath, include_body=False)
                meta, _ignored_body = _parse_frontmatter(text)
                fingerprint_after = _memory_file_fingerprint(filepath)
                if fingerprint_after == fingerprint_before:
                    _metadata_cache.store(identity, fingerprint_after, meta,
                                          read_started_ns=read_started_ns)
    except (OSError, UnicodeError, _MemoryEnvelopeLimitError):
        logger.debug('Failed to read memory file %s', filepath, exc_info=True)
        return None

    catalog_id, origin = _read_package_sidecars(package_dir) if package_dir else ('', None)
    sidecar_implicit = (
        _openai_yaml_implicit_policy(package_dir)
        if package_dir and not isinstance(meta.get('allow_implicit_invocation'), bool)
        else None
    )
    req_env = _coerce_str_list(meta.get('requires_env')) if meta.get('requires_env') else []
    if not req_env and isinstance(meta.get('metadata'), Mapping):
        md = meta['metadata']
        block = md.get('openclaw') or md.get('clawdbot')
        if isinstance(block, Mapping) and isinstance(block.get('requires'), Mapping):
            raw_env = block['requires'].get('env')
            if raw_env:
                req_env = _coerce_str_list(raw_env)
    env_present = []
    if req_env:
        pkg_id = memory_id_override or os.path.splitext(os.path.basename(filepath))[0]
        for var in req_env:
            if os.environ.get(var):
                env_present.append(var)
                continue
            if package_dir and pkg_id:
                try:
                    from lib.skills.env import vault_has_env
                    if vault_has_env(pkg_id, var, owner_user_id=owner_user_id):
                        env_present.append(var)
                except Exception as e:
                    logger.debug('vault env probe failed for %s: %s', var, e)
    payload = {
        'action': 'assemble_and_check',
        'body': body,
        'filepath': filepath,
        'scope': scope,
        'package_dir': package_dir or '',
        'memory_id_override': memory_id_override or '',
        'catalog_id': catalog_id,
        'origin': origin,
        'sidecar_allow_implicit': sidecar_implicit,
        'path_env': os.environ.get('PATH', ''),
        'env_present': env_present,
        'platform': sys.platform,
        'record_view': record_view,
    }
    if cached:
        payload['cache_handle'] = _metadata_cache.handle()
        payload['cache_identity'] = identity
    else:
        payload['meta'] = _copy_metadata_value(meta)
    mem = _rb.call('storage', payload)
    return _intern_retrieval_record(mem, meta if cached else None) if record_view == 'retrieval' else mem


def _write_memory_file(filepath, mem):
    """Serialize and atomically write a memory dict to disk via Rust."""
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


def _memory_package_from_entry(entry, scope, include_body, record_view='complete'):
    try:
        if not entry.is_dir(follow_symlinks=False):
            return None
    except OSError:
        return None
    if scope == 'project' and entry.name == 'global':
        return None
    package_dir = entry.path
    skill_md = os.path.join(package_dir, 'SKILL.md')
    if not (os.path.isfile(skill_md) and not os.path.islink(skill_md)):
        return None
    return _memory_from_file(
        skill_md, scope=scope, package_dir=package_dir, memory_id_override=entry.name,
        include_body=include_body, record_view=record_view,
    )


def _list_skill_packages_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    packages = []
    for entry in _sorted_visible_dir_entries(dirpath):
        memory = _memory_package_from_entry(entry, scope, include_body, record_view)
        if memory is not None:
            packages.append(memory)
    return packages


def _read_in_io_groups(readers, read):
    executor = None
    if len(readers) >= IO_GROUP_MIN_ITEMS:
        try:
            executor = InstrumentedThreadPoolExecutor(
                max_workers=IO_GROUP_COUNT, metric_pool='memory-listing',
                thread_name_prefix='memory-listing')
        except RuntimeError:
            executor = None
    try:
        return map_in_io_groups(executor, readers, read)
    finally:
        if executor is not None:
            executor.shutdown(wait=True)


def _list_memories_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    memories = _read_in_io_groups(
        list(_entry_readers(dirpath)),
        lambda pair: pair[0](pair[1], scope, include_body, record_view),
    )
    return [memory for memory in memories if memory is not None]


class ListedMemoryEntry(NamedTuple):
    name: str
    record: dict
    fingerprint: MemoryFileFingerprint | None
    reusable: bool


def _read_listed_entry(reader, entry, scope, previous=None):
    if reader is not _flat_memory_from_entry:
        memory = reader(entry, scope, False, 'complete')
        if memory is None:
            return None
        return ListedMemoryEntry(entry.name, _project_memory_record(memory, 'retrieval'), None, False)
    observed_ns = _metadata_cache.clock_ns()
    try:
        fingerprint = _memory_file_fingerprint_from_stat(entry.stat(follow_symlinks=False))
    except OSError:
        logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
        return None
    if previous is not None and previous.reusable and previous.fingerprint == fingerprint:
        return previous
    memory = _memory_from_file(
        entry.path, scope=scope, include_body=False,
        fingerprint_hint=fingerprint, record_view='complete')
    if memory is None:
        return None
    settled = (observed_ns - max(fingerprint[3], fingerprint[4]) >= MEMORY_METADATA_FINGERPRINT_SETTLE_NS)
    requirement_free = bool(memory['always']) or not any(memory[k] for k in _RUNTIME_REQUIREMENT_KEYS)
    return ListedMemoryEntry(
        entry.name, _project_memory_record(memory, 'retrieval'), fingerprint,
        settled and requirement_free)


def _list_entries_in_dir(dirpath, scope, previous=None, *, overlap=True):
    known = previous or {}
    readers = list(_entry_readers(dirpath))
    read = lambda pair: _read_listed_entry(pair[0], pair[1], scope, known.get(pair[1].name))
    entries = _read_in_io_groups(readers, read) if overlap else [read(p) for p in readers]
    return [entry for entry in entries if entry is not None]


class _NamedEntry:
    __slots__ = ('name', 'path', '_stat')

    def __init__(self, dirpath, name):
        self.name = name
        self.path = os.path.join(dirpath, name)
        self._stat = os.lstat(self.path)

    def stat(self, *, follow_symlinks=True):
        del follow_symlinks
        return self._stat

    def is_file(self, *, follow_symlinks=True):
        del follow_symlinks
        return stat.S_ISREG(self._stat.st_mode)

    def is_dir(self, *, follow_symlinks=True):
        del follow_symlinks
        return stat.S_ISDIR(self._stat.st_mode)


def _read_named_listed_entry(dirpath, scope, name):
    if name.startswith('.'):
        return None
    try:
        entry = _NamedEntry(dirpath, name)
    except OSError:
        return None
    reader = (_flat_memory_from_entry
              if name.endswith('.md') and entry.is_file(follow_symlinks=False)
              else _memory_package_from_entry)
    return _read_listed_entry(reader, entry, scope)


def _iter_memories_in_dir(dirpath, scope='global', include_body=True, record_view='complete'):
    for reader, entry in _entry_readers(dirpath):
        memory = reader(entry, scope, include_body, record_view)
        if memory is not None:
            yield memory


def _entry_readers(dirpath):
    package_entries = []
    for entry in _sorted_visible_dir_entries(dirpath):
        try:
            flat = entry.name.endswith('.md') and entry.is_file(follow_symlinks=False)
        except OSError:
            logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
            continue
        if flat:
            yield _flat_memory_from_entry, entry
        else:
            package_entries.append(entry)
    for entry in package_entries:
        yield _memory_package_from_entry, entry


def _flat_memory_from_entry(entry, scope, include_body, record_view):
    try:
        fingerprint_hint = (None if include_body
                            else _memory_file_fingerprint_from_stat(entry.stat(follow_symlinks=False)))
        return _memory_from_file(
            entry.path, scope=scope, include_body=include_body,
            fingerprint_hint=fingerprint_hint, record_view=record_view,
        )
    except OSError:
        logger.debug('Memory entry disappeared during scan: %s', entry.path, exc_info=True)
        return None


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
    package_dir = os.path.join(dirpath, memory_id)
    if os.path.isdir(package_dir) and not os.path.islink(package_dir):
        skill_path = os.path.join(package_dir, 'SKILL.md')
        if os.path.isfile(skill_path) and not os.path.islink(skill_path):
            return _memory_from_file(
                skill_path, scope=scope, package_dir=package_dir,
                memory_id_override=memory_id, include_body=False,
            )
    return None


def _make_memory_id(name):
    return _rb.call('storage', {'action': 'make_memory_id', 'name': name})

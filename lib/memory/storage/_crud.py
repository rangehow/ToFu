"""lib/memory/storage/_crud.py — List / query / CRUD operations (Rust-backed)."""

import os
from collections.abc import Iterator, Sequence
from contextlib import ExitStack, contextmanager
from typing import NamedTuple

from lib.error_envelope import BadRequest
from lib.json_store import locked_path
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import validate_memory_id
from lib.memory.queued_read_coalescer import QueuedReadCoalescer

from ._dirs import (
    MIN_DESCRIPTION_LENGTH, _ensure_dir, _iter_memory_store_dirs,
    resolve_target_dir, run_storage_migrations,
)
from ._files import (
    _iter_memories_in_dir, _list_memories_in_dir, _memory_file_fingerprint,
    _memory_from_file, _memory_summary_from_id_in_dir,
    _validate_memory_record_view, _write_memory_file,
)
from ._frontmatter import _copy_metadata_value
from ._resident_listing import resident_listing

logger = get_logger(__name__)
_CREATE_MEMORY_ALLOCATION_LOCK = '.memory-create-allocation'
_MEMORY_MUTATION_LOCK_SHARDS = 16
_MEMORY_MUTATION_LOCK_RETRIES = 3


class MemoryRevisionConflict(ValueError):
    """A durable memory changed between discovery and mutation."""


def _revision_conflict(memory_id):
    return MemoryRevisionConflict(f"Memory '{memory_id}' changed; retry the operation")


def _memory_mutation_lock_path(filepath, package_dir=''):
    return _rb.call('storage', {'action': 'mutation_lock_path', 'filepath': filepath, 'package_dir': package_dir or ''})


@contextmanager
def _memory_mutation_locks(record_paths):
    lock_paths = _rb.call('storage', {
        'action': 'mutation_lock_paths',
        'record_paths': [[fp or '', pkg or ''] for fp, pkg in record_paths if fp],
    })
    with ExitStack() as stack:
        for lp in lock_paths:
            stack.enter_context(locked_path(lp))
        yield frozenset(lock_paths)


class _MemoryListingRequest(NamedTuple):
    store_dirs: tuple[tuple[str, str], ...]
    include_body: bool
    record_view: str


def _iter_unique_memories(store_dirs, read_dir, *, include_body, record_view):
    seen = set()
    for directory, store_scope in store_dirs:
        for mem in read_dir(directory, scope=store_scope, include_body=include_body, record_view=record_view):
            if mem['id'] not in seen:
                seen.add(mem['id'])
                yield mem


def _scan_memory_listing(request):
    return list(_iter_unique_memories(
        request.store_dirs, _list_memories_in_dir,
        include_body=request.include_body, record_view=request.record_view,
    ))


def _copy_memory_records(memories):
    return [{k: (_copy_metadata_value(v) if isinstance(v, (list, dict)) else v) for k, v in m.items()}
            for m in memories]


_memory_listing_reads = QueuedReadCoalescer()


def list_all_memories(project_path=None, extra_paths=None, *, include_body=True, record_view='complete'):
    _validate_memory_record_view(record_view, include_body=include_body)
    run_storage_migrations(project_path, extra_paths)
    request = _MemoryListingRequest(tuple(_iter_memory_store_dirs(project_path, extra_paths)), bool(include_body), record_view)
    return _memory_listing_reads.run(request, _scan_memory_listing, copy=_copy_memory_records)


def resident_eligible_memories(project_path=None, extra_paths=None, *, details=None):
    run_storage_migrations(project_path, extra_paths)
    return resident_listing.eligible(_iter_memory_store_dirs(project_path, extra_paths), details)


def _note_memory_written(memory):
    location = memory.get('package_dir') or memory['filepath']
    resident_listing.note_write(os.path.dirname(location), memory['scope'], os.path.basename(location))


def list_memories(project_path=None, scope='all', extra_paths=None, *, include_body=True):
    all_memories = list_all_memories(project_path, extra_paths=extra_paths, include_body=include_body)
    if scope not in ('global', 'project'):
        return all_memories
    return _rb.call('storage', {'action': 'filter_records', 'memories': all_memories, 'mode': 'scope', 'scope': scope})


def _find_memory_summaries(memory_ids, project_path=None, extra_paths=None):
    remaining = list(dict.fromkeys(validate_memory_id(mid) for mid in memory_ids))
    found = {}
    run_storage_migrations(project_path, extra_paths)
    for directory, store_scope in _iter_memory_store_dirs(project_path, extra_paths):
        if not remaining:
            break
        if not os.path.isdir(directory):
            continue
        unresolved = []
        for mid in remaining:
            memory = _memory_summary_from_id_in_dir(directory, mid, scope=store_scope)
            (unresolved.append(mid) if memory is None else found.__setitem__(mid, memory))
        remaining = unresolved
    return found


def _read_summary_record(summary, *, include_body, body_char_limit=None):
    filepath = str(summary.get('filepath') or '')
    if not filepath or os.path.islink(filepath):
        return None
    kw = {'scope': summary.get('scope', 'global'), 'package_dir': summary.get('package_dir') or None,
          'memory_id_override': summary.get('id') if summary.get('is_package') else None, 'include_body': include_body}
    if body_char_limit is not None:
        kw['body_char_limit'] = body_char_limit
    return _memory_from_file(filepath, **kw)


def _refresh_memory_summary(summary):
    filepath = str(summary.get('filepath') or '')
    try:
        before = _memory_file_fingerprint(filepath)
        current = _read_summary_record(summary, include_body=False)
        after = _memory_file_fingerprint(filepath)
    except OSError as exc:
        raise _revision_conflict(summary.get('id', '')) from exc
    if current is None or before != after:
        raise _revision_conflict(summary.get('id', ''))
    return current, after


@contextmanager
def _locked_memory_revisions(memory_ids, project_path=None, extra_paths=None):
    ids = list(dict.fromkeys(validate_memory_id(mid) for mid in memory_ids))
    for _ in range(_MEMORY_MUTATION_LOCK_RETRIES):
        candidates = _find_memory_summaries(ids, project_path, extra_paths=extra_paths)
        paths = [(s.get('filepath', ''), s.get('package_dir', '')) for s in candidates.values()]
        with _memory_mutation_locks(paths) as held:
            current = _find_memory_summaries(ids, project_path, extra_paths=extra_paths)
            required = set(_rb.call('storage', {
                'action': 'mutation_lock_paths',
                'record_paths': [[s['filepath'], s.get('package_dir', '')] for s in current.values()],
            }))
            if not required.issubset(held):
                continue
            yield {mid: _refresh_memory_summary(s) for mid, s in current.items()}
            return
    raise _revision_conflict(ids[0] if ids else '')


def _hydrate_memory_at_revision(summary, revision):
    filepath = str(summary.get('filepath') or '')
    try:
        if _memory_file_fingerprint(filepath) != revision:
            raise _revision_conflict(summary.get('id', ''))
        memory = _read_summary_record(summary, include_body=True)
        if memory is None or _memory_file_fingerprint(filepath) != revision:
            raise _revision_conflict(summary.get('id', ''))
        return memory
    except OSError as exc:
        raise _revision_conflict(summary.get('id', '')) from exc


def _revision_is_current(memory, revision):
    try:
        return _memory_file_fingerprint(memory['filepath']) == revision
    except (KeyError, OSError):
        return False


def get_memory(memory_id, project_path=None, extra_paths=None):
    try:
        memory_id = validate_memory_id(memory_id)
    except ValueError:
        return None
    for _ in range(2):
        try:
            summary = _find_memory_summaries([memory_id], project_path, extra_paths=extra_paths).get(memory_id)
            return None if summary is None else _hydrate_memory_at_revision(*_refresh_memory_summary(summary))
        except MemoryRevisionConflict:
            continue
    return None


def get_enabled_memories(project_path=None, extra_paths=None, *, include_body=True, record_view='complete'):
    return [m for m in list_all_memories(project_path, extra_paths=extra_paths,
                                         include_body=include_body, record_view=record_view)
            if m.get('enabled', True)]


def get_eligible_memories(project_path=None, extra_paths=None, include_packages=False, *,
                          include_body=True, record_view='complete'):
    return [m for m in get_enabled_memories(project_path, extra_paths=extra_paths,
                                            include_body=include_body, record_view=record_view)
            if _rb.call('storage', {'action': 'is_eligible_memory', 'memory': m, 'include_packages': bool(include_packages)})]


def has_eligible_memories(project_path=None, extra_paths=None):
    run_storage_migrations(project_path, extra_paths)
    store_dirs = tuple(_iter_memory_store_dirs(project_path, extra_paths))
    return any(
        _rb.call('storage', {'action': 'is_eligible_memory', 'memory': m, 'include_packages': False})
        for m in _iter_unique_memories(store_dirs, _iter_memories_in_dir, include_body=False, record_view='retrieval')
    )


def _hydrate_applicable(summary, *, body_char_limit):
    filepath = str(summary.get('filepath') or '')
    if not filepath or summary.get('is_package') or os.path.islink(filepath):
        return None
    memory = _read_summary_record(summary, include_body=True, body_char_limit=body_char_limit)
    if not memory or memory.get('is_package') or not _rb.call('storage', {'action': 'is_applicable_lesson', 'memory': memory}):
        return None
    return memory


def iter_eligible_memories(project_path=None, extra_paths=None, *, body_char_limit, scope=None) -> Iterator[dict]:
    limit = int(_rb.call('storage', {'action': 'prepare_iter_eligible', 'body_char_limit': body_char_limit, 'scope': scope}))
    for summary in get_eligible_memories(project_path, extra_paths=extra_paths, include_body=False, record_view='retrieval'):
        if scope is not None and summary.get('scope') != scope:
            continue
        if (memory := _hydrate_applicable(summary, body_char_limit=limit)) is not None:
            yield memory


def iter_lesson_records(project_path=None, extra_paths=None, *, body_char_limit) -> Iterator[dict]:
    limit = int(_rb.call('storage', {'action': 'validated_body_char_limit', 'body_char_limit': body_char_limit}))
    for summary in get_enabled_memories(project_path, extra_paths=extra_paths, include_body=False, record_view='retrieval'):
        if summary.get('is_package') or not summary.get('eligible', True):
            continue
        sensitive = bool(summary.get('sensitive'))
        memory = _read_summary_record(summary, include_body=not sensitive, body_char_limit=None if sensitive else limit)
        if memory is not None and memory.get('enabled', True) and not memory.get('is_package'):
            yield memory


def load_eligible_memories(memory_ids, project_path=None, extra_paths=None, *, body_char_limit) -> list[dict]:
    if not isinstance(memory_ids, Sequence) or isinstance(memory_ids, (str, bytes, bytearray)):
        raise BadRequest('memory_ids must be an array of memory IDs', field='memory_ids')
    prep = _rb.call('storage', {'action': 'prepare_load_eligible', 'memory_ids': list(memory_ids), 'body_char_limit': body_char_limit})
    requested_ids, limit = prep['ids'], int(prep['body_char_limit'])
    by_id = _find_memory_summaries(requested_ids, project_path, extra_paths=extra_paths)
    loaded = []
    for mid in requested_ids:
        summary = by_id.get(mid)
        if summary is None or summary.get('is_package') or not _rb.call('storage', {'action': 'is_applicable_lesson', 'memory': summary}):
            continue
        if (memory := _hydrate_applicable(summary, body_char_limit=limit)) is not None:
            loaded.append(memory)
    return loaded


def _guard_not_package(target, memory_id, op):
    _rb.call('storage', {'action': 'guard_not_package', 'target': target, 'memory_id': memory_id, 'op': op})


def _write_provenance(provenance):
    return _rb.call('storage', {'action': 'write_provenance', 'provenance': provenance})


def _publish_new_memory(mem, dirpath):
    _ensure_dir(dirpath)
    with locked_path(os.path.join(dirpath, _CREATE_MEMORY_ALLOCATION_LOCK)):
        base_id = mem['id']
        if not (os.path.lexists(os.path.join(dirpath, f'{base_id}.md')) or os.path.lexists(os.path.join(dirpath, base_id))):
            candidate = base_id
        else:
            candidate = _rb.call('storage', {'action': 'choose_free_memory_id', 'base_memory_id': base_id, 'entries': list(os.listdir(dirpath))})
        filepath = os.path.join(dirpath, f'{candidate}.md')
        mem['id'] = candidate
        mem['updated'] = _write_memory_file(filepath, mem)
        mem.update(filepath=filepath, is_package=False, package_dir='')
        _note_memory_written(mem)
    return mem


def _mutate_locked(memory_id, project_path, extra_paths, transform, *, guard_op=None):
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return None
        summary, revision = located
        if guard_op:
            _guard_not_package(summary, memory_id, guard_op)
        target = _hydrate_memory_at_revision(summary, revision)
        if guard_op:
            _guard_not_package(target, memory_id, guard_op)
        updated = transform(target)
        if updated is None:
            return None
        if not _revision_is_current(updated, revision):
            raise _revision_conflict(memory_id)
        updated['updated'] = _write_memory_file(updated['filepath'], updated)
        _note_memory_written(updated)
        return updated


def create_memory(name, description='', body='', tags=None, scope='global', project_path=None, *, provenance=None, trigger=''):
    prep = _rb.call('storage', {
        'action': 'prepare_create', 'name': name, 'description': description, 'body': body,
        'tags': tags, 'scope': scope, 'provenance': provenance, 'trigger': trigger,
    })
    record = prep['record']
    if prep.get('short_desc_warning'):
        logger.warning('Memory "%s" has a very short description (%d chars). Consider making it ≥%d chars for discoverability.',
                       record['name'], len(record['description'].strip()), MIN_DESCRIPTION_LENGTH)
    if prep.get('auto_desc'):
        logger.info('Memory "%s" had no description; auto-set to: %s', record['name'], record['description'])
    return _publish_new_memory(record, resolve_target_dir(record['scope'], project_path))


def update_memory(memory_id, updates, project_path=None, extra_paths=None, *, provenance=None):
    prep = _rb.call('storage', {'action': 'prepare_update', 'memory_id': memory_id, 'updates': updates, 'provenance': provenance})
    return _mutate_locked(
        prep['memory_id'], project_path, extra_paths,
        lambda target: _rb.call('storage', {'action': 'apply_update', 'target': target, 'updates': prep['updates'], 'edit': prep['edit']}),
        guard_op='update',
    )


def supersede_memory(memory_id, updates, project_path=None, extra_paths=None, *, provenance, recurrence=False):
    prep = _rb.call('storage', {'action': 'validate_supersede', 'memory_id': memory_id, 'updates': updates, 'provenance': provenance})
    memory_id, updates, edit = prep['memory_id'], prep['updates'], prep['edit']
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return None
        summary, revision = located
        _guard_not_package(summary, memory_id, 'correct')
        old = _hydrate_memory_at_revision(summary, revision)
        _guard_not_package(old, memory_id, 'correct')
        successor_rec = _rb.call('storage', {
            'action': 'build_supersede_successor', 'old': old, 'memory_id': memory_id,
            'updates': updates, 'edit': edit, 'recurrence': bool(recurrence),
        })
        if not _revision_is_current(old, revision):
            raise _revision_conflict(memory_id)
        successor = _publish_new_memory(successor_rec, os.path.dirname(old['filepath']))
        old = _rb.call('storage', {'action': 'apply_supersede_old', 'old': old, 'successor_id': successor['id'], 'edit': edit})
        if not _revision_is_current(old, revision):
            os.remove(successor['filepath'])
            _note_memory_written(successor)
            raise _revision_conflict(memory_id)
        old['updated'] = _write_memory_file(old['filepath'], old)
        _note_memory_written(old)
        return successor, old


def verify_memory(memory_id, verification, project_path=None, extra_paths=None):
    prep = _rb.call('storage', {'action': 'prepare_verify', 'memory_id': memory_id, 'verification': verification})
    return _mutate_locked(
        prep['memory_id'], project_path, extra_paths,
        lambda target: _rb.call('storage', {'action': 'apply_verify', 'target': target, 'stamp': prep['stamp']}),
    )


def delete_memory(memory_id, project_path=None, extra_paths=None):
    memory_id = validate_memory_id(memory_id)
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return False
        target, revision = located
        _guard_not_package(target, memory_id, 'delete')
        if not _revision_is_current(target, revision):
            raise _revision_conflict(memory_id)
        try:
            os.remove(target['filepath'])
        except OSError:
            logger.warning('Failed to delete memory id=%s', memory_id, exc_info=True)
            return False
        _note_memory_written(target)
        return True


def clear_memories(project_path=None, extra_paths=None, *, dry_run=False):
    plan = _rb.call('storage', {
        'action': 'filter_records', 'mode': 'clear_plan',
        'memories': list_all_memories(project_path, extra_paths=extra_paths, include_body=False),
    })
    counts = {k: plan[k] for k in ('total', 'global', 'project')}
    if dry_run:
        return {**counts, 'deleted_ids': [], 'failed_ids': []}
    deleted_ids, failed_ids = [], []
    for mid in plan['ids']:
        try:
            with _locked_memory_revisions([mid], project_path, extra_paths=extra_paths) as records:
                located = records.get(mid)
                if located is None or located[0].get('is_package') or not _revision_is_current(*located):
                    failed_ids.append(mid)
                    continue
                os.remove(located[0]['filepath'])
                _note_memory_written(located[0])
                deleted_ids.append(mid)
        except (MemoryRevisionConflict, OSError):
            logger.warning('Failed to clear memory id=%s', mid, exc_info=True)
            failed_ids.append(mid)
    return {**counts, 'deleted_ids': deleted_ids, 'failed_ids': failed_ids}


def merge_memories(memory_ids, name, description, body, tags=None, scope='project', project_path=None,
                   extra_paths=None, *, provenance=None, trigger=''):
    prep = _rb.call('storage', {
        'action': 'validate_merge', 'memory_ids': memory_ids, 'name': name,
        'description': description, 'body': body, 'tags': tags, 'scope': scope,
    })
    mids, tags = prep['memory_ids'], prep['tags']
    with _locked_memory_revisions(mids, project_path, extra_paths=extra_paths) as records:
        missing = [sid for sid in mids if sid not in records]
        if missing:
            raise ValueError(f"Memories not found: {', '.join(missing)}")
        for sid in mids:
            _guard_not_package(records[sid][0], sid, 'merge')
        if tags is None:
            tags = _rb.call('storage', {'action': 'union_merge_tags', 'sources': [records[sid][0] for sid in mids]})
        merged = create_memory(name=prep['name'], description=prep['description'], body=prep['body'],
                               tags=tags, scope=prep['scope'], project_path=project_path,
                               provenance=provenance, trigger=trigger)
        deleted_ids, failed_ids = [], []
        for sid in mids:
            source, rev = records[sid]
            if not _revision_is_current(source, rev):
                failed_ids.append(sid)
                continue
            try:
                os.remove(source['filepath'])
            except OSError:
                logger.warning('Failed to delete merged source id=%s', sid, exc_info=True)
                failed_ids.append(sid)
                continue
            _note_memory_written(source)
            deleted_ids.append(sid)
        if failed_ids:
            logger.warning('[Memory] merge_memories: %d source memory(ies) could not be deleted and remain as duplicates of the merged memory %s: %s',
                           len(failed_ids), merged['id'], ', '.join(failed_ids))
        return {'merged_memory': merged, 'deleted_ids': deleted_ids, 'failed_ids': failed_ids}


def toggle_memory(memory_id, enabled=None, project_path=None, extra_paths=None):
    prep = _rb.call('storage', {'action': 'prepare_toggle', 'memory_id': memory_id, 'enabled': enabled})
    return _mutate_locked(
        prep['memory_id'], project_path, extra_paths,
        lambda target: _rb.call('storage', {'action': 'apply_toggle', 'target': target, 'enabled': prep['enabled']}),
    )

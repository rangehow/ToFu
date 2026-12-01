"""lib/memory/storage/_crud.py — List / query / CRUD operations (Rust-backed transforms)."""

import os
from collections.abc import Iterator, Sequence
from contextlib import ExitStack, contextmanager
from typing import NamedTuple

from lib.error_envelope import BadRequest
from lib.json_store import locked_path
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import (
    MEMORY_SEARCH_TOP_K_MAX,
    normalize_memory_updates,
    validate_memory_id,
)
from lib.memory.queued_read_coalescer import QueuedReadCoalescer
from lib.memory.secret_scan import refuse_secret_shapes

from ._dirs import (
    MIN_DESCRIPTION_LENGTH,
    _ensure_dir,
    _iter_memory_store_dirs,
    resolve_target_dir,
    run_storage_migrations,
)
from ._files import (
    _iter_memories_in_dir,
    _list_memories_in_dir,
    _memory_file_fingerprint,
    _memory_from_file,
    _memory_summary_from_id_in_dir,
    _validate_memory_record_view,
    _write_memory_file,
    is_active_lesson,
)
from ._frontmatter import _copy_metadata_value
from ._resident_listing import resident_listing

logger = get_logger(__name__)

_CREATE_MEMORY_ALLOCATION_LOCK = '.memory-create-allocation'
_MEMORY_MUTATION_LOCK_SHARDS = 16
_MEMORY_MUTATION_LOCK_RETRIES = 3
_CONTENT_KEYS = ('name', 'description', 'trigger', 'body', 'tags')


class MemoryRevisionConflict(ValueError):
    """A durable memory changed between discovery and mutation."""


def _revision_conflict(memory_id):
    return MemoryRevisionConflict(f"Memory '{memory_id}' changed; retry the operation")


def _memory_mutation_lock_path(filepath, package_dir=''):
    canonical_path = os.path.normcase(os.path.realpath(os.path.abspath(filepath)))
    lock_directory = (
        os.path.dirname(os.path.normcase(os.path.realpath(os.path.abspath(package_dir))))
        if package_dir else os.path.dirname(canonical_path)
    )
    shard = int(_rb.call('storage', {'action': 'mutation_lock_shard', 'canonical_path': canonical_path}))
    return os.path.join(lock_directory, f'.memory-mutation-{shard:02d}')


@contextmanager
def _memory_mutation_locks(record_paths):
    lock_paths = sorted({
        _memory_mutation_lock_path(fp, pkg) for fp, pkg in record_paths if fp
    })
    with ExitStack() as stack:
        for lock_path in lock_paths:
            stack.enter_context(locked_path(lock_path))
        yield frozenset(lock_paths)


class _MemoryListingRequest(NamedTuple):
    store_dirs: tuple[tuple[str, str], ...]
    include_body: bool
    record_view: str


def _iter_unique_memories(store_dirs, read_dir, *, include_body, record_view):
    seen_ids = set()
    for directory, store_scope in store_dirs:
        for mem in read_dir(directory, scope=store_scope, include_body=include_body, record_view=record_view):
            if mem['id'] in seen_ids:
                continue
            seen_ids.add(mem['id'])
            yield mem


def _scan_memory_listing(request):
    return list(_iter_unique_memories(
        request.store_dirs, _list_memories_in_dir,
        include_body=request.include_body, record_view=request.record_view,
    ))


def _copy_memory_records(memories):
    copied = []
    for m in memories:
        d = m.copy()
        for k, v in d.items():
            if isinstance(v, (list, dict)):
                d[k] = _copy_metadata_value(v)
        copied.append(d)
    return copied


_memory_listing_reads = QueuedReadCoalescer()


def list_all_memories(project_path=None, extra_paths=None, *, include_body=True, record_view='complete'):
    _validate_memory_record_view(record_view, include_body=include_body)
    run_storage_migrations(project_path, extra_paths)
    request = _MemoryListingRequest(
        tuple(_iter_memory_store_dirs(project_path, extra_paths)),
        bool(include_body), record_view,
    )
    return _memory_listing_reads.run(request, _scan_memory_listing, copy=_copy_memory_records)


def resident_eligible_memories(project_path=None, extra_paths=None, *, details=None):
    run_storage_migrations(project_path, extra_paths)
    return resident_listing.eligible(_iter_memory_store_dirs(project_path, extra_paths), details)


def _note_memory_written(memory):
    location = memory.get('package_dir') or memory['filepath']
    resident_listing.note_write(os.path.dirname(location), memory['scope'], os.path.basename(location))


def list_memories(project_path=None, scope='all', extra_paths=None, *, include_body=True):
    all_memories = list_all_memories(project_path, extra_paths=extra_paths, include_body=include_body)
    if scope in ('global', 'project'):
        return [s for s in all_memories if s['scope'] == scope]
    return all_memories


def _find_memory_summaries(memory_ids, project_path=None, extra_paths=None):
    remaining_ids = list(dict.fromkeys(validate_memory_id(mid) for mid in memory_ids))
    found = {}
    run_storage_migrations(project_path, extra_paths)
    for directory, store_scope in _iter_memory_store_dirs(project_path, extra_paths):
        if not remaining_ids:
            break
        if not os.path.isdir(directory):
            continue
        unresolved = []
        for memory_id in remaining_ids:
            memory = _memory_summary_from_id_in_dir(directory, memory_id, scope=store_scope)
            if memory is None:
                unresolved.append(memory_id)
            else:
                found[memory_id] = memory
        remaining_ids = unresolved
    return found


def _find_memory_summary(memory_id, project_path=None, extra_paths=None):
    return _find_memory_summaries([memory_id], project_path, extra_paths=extra_paths).get(memory_id)


def _read_summary_record(summary, *, include_body, body_char_limit=None):
    filepath = str(summary.get('filepath') or '')
    if not filepath or os.path.islink(filepath):
        return None
    is_package = bool(summary.get('is_package'))
    kwargs = {
        'scope': summary.get('scope', 'global'),
        'package_dir': summary.get('package_dir') or None,
        'memory_id_override': summary.get('id') if is_package else None,
        'include_body': include_body,
    }
    if body_char_limit is not None:
        kwargs['body_char_limit'] = body_char_limit
    return _memory_from_file(filepath, **kwargs)


def _refresh_memory_summary(summary):
    filepath = str(summary.get('filepath') or '')
    try:
        revision_before = _memory_file_fingerprint(filepath)
        current = _read_summary_record(summary, include_body=False)
        revision_after = _memory_file_fingerprint(filepath)
    except OSError as exc:
        raise _revision_conflict(summary.get('id', '')) from exc
    if current is None or revision_before != revision_after:
        raise _revision_conflict(summary.get('id', ''))
    return current, revision_after


@contextmanager
def _locked_memory_revisions(memory_ids, project_path=None, extra_paths=None):
    normalized_ids = list(dict.fromkeys(validate_memory_id(mid) for mid in memory_ids))
    for _attempt in range(_MEMORY_MUTATION_LOCK_RETRIES):
        candidates = _find_memory_summaries(normalized_ids, project_path, extra_paths=extra_paths)
        candidate_paths = [(s.get('filepath', ''), s.get('package_dir', '')) for s in candidates.values()]
        with _memory_mutation_locks(candidate_paths) as held_lock_paths:
            current = _find_memory_summaries(normalized_ids, project_path, extra_paths=extra_paths)
            required = {_memory_mutation_lock_path(s['filepath'], s.get('package_dir', '')) for s in current.values()}
            if not required.issubset(held_lock_paths):
                continue
            yield {mid: _refresh_memory_summary(s) for mid, s in current.items()}
            return
    raise _revision_conflict(normalized_ids[0] if normalized_ids else '')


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


def _locate_stable_memory(memory_id, project_path=None, extra_paths=None):
    summary = _find_memory_summary(memory_id, project_path, extra_paths=extra_paths)
    return _refresh_memory_summary(summary) if summary is not None else None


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
    for _attempt in range(2):
        try:
            located = _locate_stable_memory(memory_id, project_path, extra_paths=extra_paths)
            if located is None:
                return None
            return _hydrate_memory_at_revision(*located)
        except MemoryRevisionConflict:
            continue
    return None


def _is_eligible_memory(memory, include_packages):
    return bool(_rb.call('storage', {
        'action': 'is_eligible_memory', 'memory': memory, 'include_packages': bool(include_packages),
    }))


def _is_applicable_lesson(memory):
    return bool(_rb.call('storage', {'action': 'is_applicable_lesson', 'memory': memory}))


def get_enabled_memories(project_path=None, extra_paths=None, *, include_body=True, record_view='complete'):
    return [m for m in list_all_memories(project_path, extra_paths=extra_paths,
                                         include_body=include_body, record_view=record_view)
            if m.get('enabled', True)]


def get_eligible_memories(project_path=None, extra_paths=None, include_packages=False, *,
                          include_body=True, record_view='complete'):
    return [s for s in get_enabled_memories(project_path, extra_paths=extra_paths,
                                            include_body=include_body, record_view=record_view)
            if _is_eligible_memory(s, include_packages)]


def has_eligible_memories(project_path=None, extra_paths=None):
    run_storage_migrations(project_path, extra_paths)
    store_dirs = tuple(_iter_memory_store_dirs(project_path, extra_paths))
    return any(
        _is_eligible_memory(m, include_packages=False)
        for m in _iter_unique_memories(store_dirs, _iter_memories_in_dir,
                                       include_body=False, record_view='retrieval')
    )


def _validated_body_char_limit(body_char_limit):
    return int(_rb.call('storage', {'action': 'validated_body_char_limit', 'body_char_limit': body_char_limit}))


def _hydrate_memory_summary(summary, *, body_char_limit):
    filepath = str(summary.get('filepath') or '')
    if not filepath or summary.get('is_package') or os.path.islink(filepath):
        return None
    memory = _read_summary_record(summary, include_body=True, body_char_limit=body_char_limit)
    if not memory or memory.get('is_package') or not _is_applicable_lesson(memory):
        return None
    return memory


def iter_eligible_memories(project_path=None, extra_paths=None, *, body_char_limit, scope=None) -> Iterator[dict]:
    body_char_limit = _validated_body_char_limit(body_char_limit)
    if scope not in (None, 'global', 'project'):
        raise BadRequest("scope must be 'global', 'project', or None", field='scope')
    for summary in get_eligible_memories(project_path, extra_paths=extra_paths,
                                         include_body=False, record_view='retrieval'):
        if scope is not None and summary.get('scope') != scope:
            continue
        memory = _hydrate_memory_summary(summary, body_char_limit=body_char_limit)
        if memory is not None:
            yield memory


def iter_lesson_records(project_path=None, extra_paths=None, *, body_char_limit) -> Iterator[dict]:
    body_char_limit = _validated_body_char_limit(body_char_limit)
    for summary in get_enabled_memories(project_path, extra_paths=extra_paths,
                                        include_body=False, record_view='retrieval'):
        if summary.get('is_package') or not summary.get('eligible', True):
            continue
        sensitive = bool(summary.get('sensitive'))
        memory = _read_summary_record(summary, include_body=not sensitive,
                                      body_char_limit=None if sensitive else body_char_limit)
        if memory is not None and memory.get('enabled', True) and not memory.get('is_package'):
            yield memory


def load_eligible_memories(memory_ids, project_path=None, extra_paths=None, *, body_char_limit) -> list[dict]:
    if not isinstance(memory_ids, Sequence) or isinstance(memory_ids, (str, bytes, bytearray)):
        raise BadRequest('memory_ids must be an array of memory IDs', field='memory_ids')
    if len(memory_ids) > MEMORY_SEARCH_TOP_K_MAX:
        raise BadRequest(f'memory_ids accepts at most {MEMORY_SEARCH_TOP_K_MAX} IDs', field='memory_ids')
    body_char_limit = _validated_body_char_limit(body_char_limit)
    requested_ids = list(dict.fromkeys(validate_memory_id(mid) for mid in memory_ids))
    summaries_by_id = _find_memory_summaries(requested_ids, project_path, extra_paths=extra_paths)
    loaded = []
    for memory_id in requested_ids:
        summary = summaries_by_id.get(memory_id)
        if summary is None or summary.get('is_package') or not _is_applicable_lesson(summary):
            continue
        memory = _hydrate_memory_summary(summary, body_char_limit=body_char_limit)
        if memory is not None:
            loaded.append(memory)
    return loaded


def _guard_not_package(target, memory_id, op):
    if target and target.get('is_package'):
        raise BadRequest(
            f"Cannot {op} '{memory_id}': it is an installed skill package, not a memory. "
            "Skill packages are managed by the user in the Settings → Skills tab; use load_skill to load one.",
            field='memory_id',
        )


def _collision_memory_id(base_memory_id, counter):
    return _rb.call('storage', {
        'action': 'collision_memory_id', 'base_memory_id': base_memory_id, 'counter': int(counter),
    })


def _memory_id_is_allocated(dirpath, memory_id):
    return (os.path.lexists(os.path.join(dirpath, f'{memory_id}.md'))
            or os.path.lexists(os.path.join(dirpath, memory_id)))


def _allocate_memory_path(dirpath, base_memory_id):
    if not _memory_id_is_allocated(dirpath, base_memory_id):
        return base_memory_id, os.path.join(dirpath, f'{base_memory_id}.md')
    entries = list(os.listdir(dirpath))
    candidate = _rb.call('storage', {
        'action': 'choose_free_memory_id', 'base_memory_id': base_memory_id, 'entries': entries,
    })
    return candidate, os.path.join(dirpath, f'{candidate}.md')


def _write_provenance(provenance):
    return _rb.call('storage', {'action': 'write_provenance', 'provenance': provenance})


def _edited_provenance(target, edit):
    return _rb.call('storage', {'action': 'edited_provenance', 'target': target, 'edit': edit})


def _publish_new_memory(mem, dirpath):
    _ensure_dir(dirpath)
    with locked_path(os.path.join(dirpath, _CREATE_MEMORY_ALLOCATION_LOCK)):
        mem['id'], filepath = _allocate_memory_path(dirpath, mem['id'])
        mem['updated'] = _write_memory_file(filepath, mem)
        mem['filepath'] = filepath
        mem['is_package'] = False
        mem['package_dir'] = ''
        _note_memory_written(mem)
    return mem


def create_memory(name, description='', body='', tags=None, scope='global', project_path=None,
                  *, provenance=None, trigger=''):
    prep = _rb.call('storage', {
        'action': 'prepare_create',
        'name': name, 'description': description, 'body': body,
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
    memory_id = validate_memory_id(memory_id)
    updates = normalize_memory_updates(updates)
    refuse_secret_shapes({k: updates[k] for k in _CONTENT_KEYS if k in updates})
    edit = _write_provenance(provenance)
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return None
        summary, revision = located
        _guard_not_package(summary, memory_id, 'update')
        target = _hydrate_memory_at_revision(summary, revision)
        _guard_not_package(target, memory_id, 'update')
        target = _rb.call('storage', {
            'action': 'apply_update', 'target': target, 'updates': updates, 'edit': edit,
        })
        if not _revision_is_current(target, revision):
            raise _revision_conflict(memory_id)
        target['updated'] = _write_memory_file(target['filepath'], target)
        _note_memory_written(target)
        return target


def supersede_memory(memory_id, updates, project_path=None, extra_paths=None,
                     *, provenance, recurrence=False):
    prep = _rb.call('storage', {
        'action': 'validate_supersede',
        'memory_id': memory_id, 'updates': updates, 'provenance': provenance,
    })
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
            'action': 'build_supersede_successor',
            'old': old, 'memory_id': memory_id, 'updates': updates,
            'edit': edit, 'recurrence': bool(recurrence),
        })
        if not _revision_is_current(old, revision):
            raise _revision_conflict(memory_id)
        successor = _publish_new_memory(successor_rec, os.path.dirname(old['filepath']))
        old.update(status='superseded', status_reason='stale',
                   superseded_by={'item_id': successor['id']},
                   provenance=_edited_provenance(old, edit))
        if not _revision_is_current(old, revision):
            os.remove(successor['filepath'])
            _note_memory_written(successor)
            raise _revision_conflict(memory_id)
        old['updated'] = _write_memory_file(old['filepath'], old)
        _note_memory_written(old)
        return successor, old


def verify_memory(memory_id, verification, project_path=None, extra_paths=None):
    memory_id = validate_memory_id(memory_id)
    stamp = _rb.call('storage', {'action': 'validate_verification_stamp', 'verification': verification})
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return None
        summary, revision = located
        target = _hydrate_memory_at_revision(summary, revision)
        if target.get('is_package') or not is_active_lesson(target):
            return None
        target['provenance'] = {**(target.get('provenance') or {}), **stamp}
        if not _revision_is_current(target, revision):
            raise _revision_conflict(memory_id)
        target['updated'] = _write_memory_file(target['filepath'], target)
        _note_memory_written(target)
        return target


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
    memories = [m for m in list_all_memories(project_path, extra_paths=extra_paths, include_body=False)
                if not m.get('is_package')]
    counts = {
        'total': len(memories),
        'global': sum(1 for m in memories if m.get('scope') == 'global'),
        'project': sum(1 for m in memories if m.get('scope') == 'project'),
    }
    if dry_run:
        return {**counts, 'deleted_ids': [], 'failed_ids': []}
    deleted_ids, failed_ids = [], []
    for memory in memories:
        memory_id = memory.get('id', '')
        try:
            with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
                located = records.get(memory_id)
                if located is None:
                    failed_ids.append(memory_id)
                    continue
                current, revision = located
                if current.get('is_package') or not _revision_is_current(current, revision):
                    failed_ids.append(memory_id)
                    continue
                os.remove(current['filepath'])
                _note_memory_written(current)
                deleted_ids.append(memory_id)
        except (MemoryRevisionConflict, OSError):
            logger.warning('Failed to clear memory id=%s', memory_id, exc_info=True)
            failed_ids.append(memory_id)
    return {**counts, 'deleted_ids': deleted_ids, 'failed_ids': failed_ids}


def merge_memories(memory_ids, name, description, body, tags=None, scope='project', project_path=None,
                   extra_paths=None, *, provenance=None, trigger=''):
    prep = _rb.call('storage', {
        'action': 'validate_merge',
        'memory_ids': memory_ids, 'name': name, 'description': description,
        'body': body, 'tags': tags, 'scope': scope,
    })
    memory_ids = prep['memory_ids']
    name, description, body, tags, scope = (
        prep['name'], prep['description'], prep['body'], prep['tags'], prep['scope'],
    )
    with _locked_memory_revisions(memory_ids, project_path, extra_paths=extra_paths) as records:
        missing = [sid for sid in memory_ids if sid not in records]
        if missing:
            raise ValueError(f"Memories not found: {', '.join(missing)}")
        stable_memories, source_revisions = {}, {}
        for sid in memory_ids:
            memory, revision = records[sid]
            _guard_not_package(memory, sid, 'merge')
            stable_memories[sid] = memory
            source_revisions[sid] = revision
        if tags is None:
            tags = _rb.call('storage', {
                'action': 'union_merge_tags',
                'sources': [stable_memories[sid] for sid in memory_ids],
            })
        merged = create_memory(
            name=name, description=description, body=body, tags=tags, scope=scope,
            project_path=project_path, provenance=provenance, trigger=trigger,
        )
        deleted_ids, failed_ids = [], []
        for sid in memory_ids:
            source = stable_memories[sid]
            if not _revision_is_current(source, source_revisions[sid]):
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
            logger.warning(
                '[Memory] merge_memories: %d source memory(ies) could not be deleted and remain as duplicates of the merged memory %s: %s',
                len(failed_ids), merged['id'], ', '.join(failed_ids))
        return {'merged_memory': merged, 'deleted_ids': deleted_ids, 'failed_ids': failed_ids}


def toggle_memory(memory_id, enabled=None, project_path=None, extra_paths=None):
    memory_id = validate_memory_id(memory_id)
    if enabled is not None and not isinstance(enabled, bool):
        raise BadRequest('enabled must be a boolean or null', field='enabled')
    with _locked_memory_revisions([memory_id], project_path, extra_paths=extra_paths) as records:
        located = records.get(memory_id)
        if located is None:
            return None
        summary, revision = located
        mem = _hydrate_memory_at_revision(summary, revision)
        mem['enabled'] = (not mem.get('enabled', True)) if enabled is None else enabled
        if not _revision_is_current(mem, revision):
            raise _revision_conflict(memory_id)
        mem['updated'] = _write_memory_file(mem['filepath'], mem)
        _note_memory_written(mem)
        return mem

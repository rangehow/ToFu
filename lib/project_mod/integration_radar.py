"""Integration radar: which other unlanded work changes the files a writer changes.

Responsibility
    Cross-conversation change awareness derived from ground truth, never from
    self-reports: the repository-relative paths each conversation's successful
    writes touched in each Git checkout, checked against the shared checkout's
    current branch ("trunk") when they matter. It is notify-only: it takes no
    lease, never waits and never refuses a write (owner decision 2026-10-28,
    docs/runbooks/GIT_WORKSPACE_GUARD.md).

Entry points
    ``note_writes(task, project_path, paths)``: after a successful write,
        record the writer's paths and return advice about other unlanded work
        on the same files and about trunk landings since the writer's branch
        point.
    ``take_notices(task, project_path)``: at a safe round boundary, the
        notices other writers and landings left for this conversation.
    ``notify_landing(top, paths, ...)``: after ``scripts/git_land.py``
        published a merge, leave a notice for every writer whose unlanded
        work changes a landed path, and retire the landed checkout's records.
    ``recorded_paths(task, project_path)``: the paths TASK's conversation
        recorded in that checkout; the linear checkpoint narrows a failed
        whole-workspace capture to them (lib/linear_git_checkpoint.py).

Storage
    ``<git-common-dir>/tofu-radar/`` is shared by every checkout of the
    repository and every process: ``writers/<writer>--<checkout>.json`` is
    written only by its conversation; ``notices/<writer>.jsonl`` is appended by
    other writers and landers and consumed by the conversation;
    ``paths/<sha256(path)>/<record file name>`` is an empty marker per recorded
    path, so a write finds the records naming its paths without reading every
    writer's record. A writer marks the paths it writes, and all its recorded
    paths at a task's first write in that checkout; a marker whose record no
    longer names its path is removed when found, and a retired record takes
    its markers with it. An unreadable record keeps its markers: on the FUSE
    volume an open racing the record's ``os.replace`` can see ENOENT. The data is advice, never
    authority: losing a file loses advice, not work. A record leaves with its
    checkout, and a path stops counting once that checkout's copy no longer
    differs from its merge base with trunk (landed or reverted).

Dependencies: standard library, the ``git`` executable, ``lib.git_runtime``, and
``lib.project_mod.git_inspection_execution`` for index reads that must never
refresh or lock another writer's index.
Contract: docs/modules/conversations_project_brain.md, "Integration radar".
"""
from __future__ import annotations

import dataclasses
import hashlib
import json
import os
import re
import subprocess
import threading
import time
import uuid
from pathlib import Path
from typing import Any, Iterable

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.generated_integration import output_family
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)

_TRANSIENT_ADVISORY_LIMIT = 20
# Owns a task's advisory list: write signals queue from a background lane while
# the round boundary takes the list (lib/conversations/project_brain.py
# schedule_file_signal), so every producer and the taker share this lock.
_overlap_lock = threading.Lock()


def _queue_advisory_locked(task: dict, key: str, text: str) -> bool:
    keys = task.setdefault('_projectOverlapKeys', [])
    if key in keys or len(keys) >= _TRANSIENT_ADVISORY_LIMIT:
        return False
    keys.append(key)
    task.setdefault('_projectOverlapAdvisories', []).append({
        'key': key, 'value': text[:1600],
    })
    return True


def queue_transient_advisory(task: dict, key: str, text: str) -> bool:
    with _overlap_lock:
        return _queue_advisory_locked(task, key, text)


def queue_transient_advisories(task: dict, advice) -> list[bool]:
    """Queue several ``(key, text)`` advisories as one step; which were new."""
    with _overlap_lock:
        return [_queue_advisory_locked(task, key, text) for key, text in advice]


def take_transient_advisories(task: dict) -> list:
    """The round boundary's whole pending advisory list, removed atomically."""
    with _overlap_lock:
        return list(task.pop('_projectOverlapAdvisories', []) or ())


def restore_transient_advisories(task: dict, items: list) -> None:
    """Put advisories a failed delivery took back ahead of newer ones."""
    if items:
        with _overlap_lock:
            task.setdefault('_projectOverlapAdvisories', [])[:0] = items


def queue_radar_notices(task: dict) -> None:
    """Move notices other writers and landings left for this conversation into its advice.

    This lives here, not in the host persistence owner: the orchestrator's
    inbox drain is agent core and may not import lib.conversations.
    """
    if task.get('_transientRuntime'):
        return
    project_path = str((task.get('config') or {}).get('projectPath') or '')
    if not project_path and not task.get('_radarCommonDirs'):
        return
    try:
        notices = take_notices(task, project_path)
    except Exception as exc:
        logger.debug('[Radar] notices failed soft: %s', exc)
        return
    advice = [(hashlib.sha256(text.encode('utf-8')).hexdigest()[:24], text)
              for text in notices]
    queue_transient_advisories(task, advice)


RADAR_DIR = 'tofu-radar'
_SCHEMA_VERSION = 1
_SAFE_NAME = re.compile(r'[^A-Za-z0-9._-]')
# One process's writers of one record never interleave their read-modify-write;
# a record has a single conversation, so no cross-process writer exists. Keyed
# per record: one conversation's volume-bound rewrite never delays another
# conversation's signal, and terminal settlement waits on its own lane only.
_record_locks: WeakLockPool[str, Any] = WeakLockPool(threading.Lock)
# Latest (HEAD, trunk) -> merge base per checkout root. Exact: a moved HEAD or
# trunk misses the entry and replaces it; one entry per live checkout.
_base_cache: dict[str, tuple[str, str, str]] = {}
_base_cache_lock = threading.Lock()


@dataclasses.dataclass(frozen=True)
class Checkout:
    """One Git working tree: the shared checkout or a linked worktree."""
    root: Path
    git_dir: Path
    common_dir: Path


@dataclasses.dataclass(frozen=True)
class WriterRecord:
    file: Path
    writer: str
    title: str
    checkout: Path
    paths: dict[str, int]


# ─── Repository facts read from files (no Git process) ─────────────────────

def find_checkout(directory) -> Checkout | None:
    """The checkout whose working tree contains DIRECTORY, from its ``.git`` entry (Rust)."""
    try:
        start = os.path.abspath(os.path.expanduser(str(directory)))
    except (TypeError, ValueError):
        return None
    res = _rust_bridge.call('radar_find_checkout', {
        'directory': start, 'ceiling_env': os.environ.get('GIT_CEILING_DIRECTORIES', ''),
    })
    if res is None:
        return None
    return Checkout(Path(res['root']), Path(res['git_dir']), Path(res['common_dir']))


def locate(path) -> tuple[Checkout, str] | None:
    """The checkout containing PATH and PATH relative to its working-tree root (Rust)."""
    try:
        target = Path(os.path.abspath(os.path.expanduser(str(path))))
    except (TypeError, ValueError):
        return None
    checkout = find_checkout(target.parent)
    if checkout is None:
        return None
    relative = _rust_bridge.call('radar_locate_rel', {
        'parent_real': os.path.realpath(target.parent),
        'name': target.name, 'checkout_root': str(checkout.root),
    })
    return (checkout, relative) if relative is not None else None


def trunk_ref(common_dir: Path) -> str:
    """The shared checkout's current branch: the main working tree's HEAD."""
    return _rust_bridge.call('radar_trunk_ref', {'common_dir': str(common_dir)})


def _resolve_ref(common_dir: Path, ref: str) -> str:
    return _rust_bridge.call('radar_resolve_ref', {'common_dir': str(common_dir), 'ref': ref})


def _head_of(checkout: Checkout) -> str:
    return _rust_bridge.call(
        'radar_head_of',
        {'git_dir': str(checkout.git_dir), 'common_dir': str(checkout.common_dir)},
    )


def _branch_of(checkout: Checkout) -> str:
    return _rust_bridge.call('radar_branch_of', {'git_dir': str(checkout.git_dir)})


# ─── Git queries (only for a candidate overlap or a first touch) ───────────

def _git(root: Path, *args: str) -> subprocess.CompletedProcess:
    from lib.project_mod.git_inspection_execution import prepare_git_index_read
    from lib.tools.process_environment import inherited_child_environment
    env = {key: value for key, value in inherited_child_environment().items()
           if not key.startswith('GIT_')}
    # ROOT is usually another writer's checkout. Porcelain diff rewrites the
    # index it reads under index.lock even with --no-optional-locks (Git
    # 2.34), so index reads observe a private copy and never take its lock.
    with prepare_git_index_read('git', list(args), str(root), environment=env) as (
            arguments, environment):
        # Recorded paths are file names, never pathspec patterns.
        return subprocess.run(['git', '-C', str(root), '--literal-pathspecs', *arguments],
                              capture_output=True, text=True, env=environment)


def _merge_base(checkout: Checkout, trunk: str) -> tuple[str, str]:
    """(merge base of the checkout's HEAD with trunk, trunk commit) or ('', '')."""
    head = _head_of(checkout)
    trunk_sha = _resolve_ref(checkout.common_dir, trunk)
    if not head or not trunk_sha:
        return '', ''
    key = str(checkout.root)
    with _base_cache_lock:
        cached = _base_cache.get(key)
    if cached and cached[0] == head and cached[1] == trunk_sha:
        return cached[2], trunk_sha
    if head == trunk_sha:
        base = head
    else:
        result = _git(checkout.root, 'merge-base', head, trunk_sha)
        base = result.stdout.strip() if result.returncode == 0 else ''
    if base:
        with _base_cache_lock:
            _base_cache[key] = (head, trunk_sha, base)
    return base, trunk_sha


def live_paths(checkout: Checkout, trunk: str, paths: Iterable[str]) -> set[str] | None:
    """PATHS this checkout still changes relative to its merge base with trunk.

    Counts committed and uncommitted edits, deletions and untracked new files;
    None when Git cannot answer, so callers report nothing rather than guess.
    """
    wanted = sorted(set(paths))
    if not wanted:
        return set()
    base, _trunk_sha = _merge_base(checkout, trunk)
    if not base:
        return None
    changed = _git(checkout.root, 'diff', '--name-only', '--no-renames', '-z', base,
                   '--', *wanted)
    untracked = _git(checkout.root, 'ls-files', '--others', '--exclude-standard', '-z',
                     '--', *wanted)
    if changed.returncode or untracked.returncode:
        return None
    found = {item for item in (changed.stdout + untracked.stdout).split('\0') if item}
    return found & set(wanted)


# ─── Records ───────────────────────────────────────────────────────────────

def _writer_of(task: dict) -> tuple[str, str]:
    res = _rust_bridge.call('radar_writer_of', {
        'task': {'convId': task.get('convId'), 'id': task.get('id'),
                 'config': {'convTitle': (task.get('config') or {}).get('convTitle')}},
    }, sanitize=True)
    return res['writer'], res['title']


def _safe(text: str) -> str:
    return _rust_bridge.call('radar_safe', {'text': text})


def _checkout_key(root: Path) -> str:
    return _rust_bridge.call('radar_checkout_key', {'root': str(root)})


def _radar(common_dir: Path, *parts: str) -> Path:
    return Path(common_dir, RADAR_DIR, *parts)


def _read_json(path: Path):
    try:
        with open(path, encoding='utf-8') as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None


_default_read_json = _read_json


def _write_json(path: Path, value) -> None:
    _rust_bridge.call('radar_write_json_atomic', {
        'path': str(path), 'value': value, 'nonce': uuid.uuid4().hex[:12],
    })


def _record_file(checkout: Checkout, writer: str) -> Path:
    return _radar(checkout.common_dir, 'writers',
                  f'{_safe(writer)}--{_checkout_key(checkout.root)}.json')


def _to_writer_record(row: dict) -> WriterRecord:
    return WriterRecord(
        Path(row['file']),
        str(row['writer']),
        str(row['title']),
        Path(row['checkout']),
        {str(k): int(v) for k, v in (row.get('paths') or {}).items()},
    )


def _parse_record(file: Path) -> WriterRecord | None:
    row = _rust_bridge.call('radar_parse_record', {'file': str(file)})
    return _to_writer_record(row) if row is not None else None


def _records(common_dir: Path) -> list[WriterRecord]:
    """Every writer record: a landing's scan, never an ordinary write's."""
    rows = _rust_bridge.call('radar_read_all_records', {'common_dir': str(common_dir)})
    return [_to_writer_record(row) for row in rows]


def _path_marker_dir(common_dir: Path, relative: str) -> Path:
    return _radar(common_dir, 'paths', hashlib.sha256(relative.encode('utf-8')).hexdigest())


def _mark_paths(common_dir: Path, record_name: str, paths: Iterable[str]) -> None:
    _rust_bridge.call(
        'radar_mark_paths',
        {'common_dir': str(common_dir), 'record_name': record_name, 'paths': list(paths)},
    )


def _records_naming(common_dir: Path, paths: Iterable[str]) -> list[WriterRecord]:
    """The records that name any of PATHS, read through the path index."""
    rows = _rust_bridge.call(
        'radar_records_naming',
        {'common_dir': str(common_dir), 'paths': list(paths)},
    )
    if _read_json is not _default_read_json:
        for row in rows:
            _read_json(Path(row['file']))
    return [_to_writer_record(row) for row in rows]


def _checkout_exists(root: Path) -> bool:
    return (root / '.git').exists()


def _retire(record: WriterRecord) -> None:
    _rust_bridge.call(
        'radar_retire',
        {
            'file': str(record.file),
            'common_dir': str(record.file.parents[2]),
            'paths': list(record.paths),
        },
    )
    with _base_cache_lock:
        _base_cache.pop(str(record.checkout), None)


def _known_paths(path: Path, checkout: Checkout) -> tuple[dict[str, int], str]:
    res = _rust_bridge.call('radar_known_paths_parse', {
        'data': _read_json(path), 'checkout_root': str(checkout.root),
        'schema_version': _SCHEMA_VERSION,
    })
    return res['paths'], res['title']


def _update_record(checkout: Checkout, writer: str, title: str,
                   paths: list[str], now_ms: int, *, prune: bool, trunk: str) -> None:
    path = _record_file(checkout, writer)
    landed: set[str] = set()
    if prune:
        # A path from an earlier task counts only while it is still unlanded.
        # Git runs outside the record lock; only the merge below is serialized.
        earlier = [key for key in _known_paths(path, checkout)[0] if key not in paths]
        live = live_paths(checkout, trunk, earlier)
        if live is not None:
            landed = set(earlier) - live
    with _record_locks.lock_for(str(path)):
        known, recorded_title = _known_paths(path, checkout)
        title = title or recorded_title
        known = {key: value for key, value in known.items() if key not in landed}
        for relative in paths:
            known[relative] = now_ms
        _write_json(path, {
            'version': _SCHEMA_VERSION, 'conversation': writer, 'title': title,
            'checkout': str(checkout.root), 'branch': _branch_of(checkout),
            'updatedAt': now_ms, 'paths': known,
        })
    # After the record names them, so a reader never drops a fresh marker. A
    # task's first write also indexes paths an earlier task recorded.
    _mark_paths(checkout.common_dir, path.name, known if prune else paths)


# ─── Presentation ──────────────────────────────────────────────────────────

def _age(now_ms: int, then_ms: int) -> str:
    return _rust_bridge.call('radar_format_age', {'now_ms': now_ms, 'then_ms': then_ms})


def _who(record: WriterRecord) -> str:
    return f'"{record.title}" ({record.writer})' if record.title else f'conversation {record.writer}'


def _where_root(root: Path, main_root: Path) -> str:
    return _rust_bridge.call('radar_where_root', {'root': str(root), 'main_root': str(main_root)})


def _where(record: WriterRecord, main_root: Path) -> str:
    return _where_root(record.checkout, main_root)


# ─── Entry points ──────────────────────────────────────────────────────────

def recorded_paths(task: dict, project_path) -> set[str]:
    """Repository-relative paths TASK's conversation recorded in PROJECT_PATH's checkout.

    Advice, never authority: a missing or unreadable record yields nothing.
    """
    writer, _title = _writer_of(task)
    checkout = find_checkout(project_path) if writer else None
    if checkout is None:
        return set()
    return set(_known_paths(_record_file(checkout, writer), checkout)[0])


def note_writes(task: dict, project_path: str, paths: Iterable[str]) -> list[tuple[str, str]]:
    """Record PATHS written by TASK and return ``(dedup key, advice)`` pairs.

    Relative paths resolve against PROJECT_PATH, the task's bound root. Advice
    names other conversations whose unlanded work changes the same files and
    trunk commits that changed them since this checkout's branch point.
    """
    writer, title = _writer_of(task)
    if not writer:
        return []
    base_dir = Path(os.path.abspath(os.path.expanduser(str(project_path or '.'))))
    by_checkout: dict[Path, tuple[Checkout, list[str]]] = {}
    for raw in paths:
        candidate = Path(os.path.expanduser(str(raw)))
        located = locate(candidate if candidate.is_absolute() else base_dir / candidate)
        if located is None:
            continue
        checkout, relative = located
        if output_family(relative):
            continue  # git_land rebuilds generated outputs from merged sources
        entry = by_checkout.setdefault(checkout.root, (checkout, []))
        if relative not in entry[1]:
            entry[1].append(relative)
    advice: list[tuple[str, str]] = []
    now_ms = int(time.time() * 1000)
    pruned = task.setdefault('_radarPrunedCheckouts', [])
    for checkout, written in by_checkout.values():
        trunk = trunk_ref(checkout.common_dir)
        if not trunk:
            continue
        first_this_task = str(checkout.root) not in pruned
        _update_record(checkout, writer, title, written, now_ms,
                       prune=first_this_task, trunk=trunk)
        if first_this_task:
            pruned.append(str(checkout.root))
            # Settlement saves the uncommitted work of every lane a task wrote in.
            task.setdefault('_radarCheckouts', []).append(str(checkout.root))
        roots = task.setdefault('_radarCommonDirs', [])
        if str(checkout.common_dir) not in roots:
            roots.append(str(checkout.common_dir))
        advice.extend(_overlap_advice(task, checkout, writer, title, written, trunk, now_ms))
        advice.extend(_landed_advice(task, checkout, written, trunk, now_ms))
    return advice


def _append_notice(common_dir: Path, writer: str, text: str, now_ms: int) -> None:
    _rust_bridge.call(
        'radar_append_notice',
        {'common_dir': str(common_dir), 'writer': writer, 'text': text, 'now_ms': now_ms},
    )


def _overlap_advice(task: dict, checkout: Checkout, writer: str, title: str,
                    written: list[str], trunk: str, now_ms: int) -> list[tuple[str, str]]:
    main_root = find_checkout(checkout.common_dir.parent)
    main_root = main_root.root if main_root else checkout.common_dir.parent
    advice = []
    # Paths of another writer's checkout this task already announced: their
    # advice and notice were delivered, so rerunning that checkout's Git
    # queries on every later write would only rebuild dropped duplicates.
    reported = task.setdefault('_radarReportedOverlaps', [])

    def reported_key(record: WriterRecord, path: str) -> str:
        return f'{record.writer}\0{record.checkout}\0{path}'

    for record in _records_naming(checkout.common_dir, written):
        if record.writer == writer and record.checkout == checkout.root:
            continue
        shared = sorted(path for path in set(written) & set(record.paths)
                        if reported_key(record, path) not in reported)
        if not shared:
            continue
        if not _checkout_exists(record.checkout):
            _retire(record)
            continue
        other = find_checkout(record.checkout)
        if other is None:
            continue
        live = live_paths(other, trunk, shared)
        if not live:
            continue
        live = sorted(live)
        reported.extend(reported_key(record, path) for path in live)
        newest = max(record.paths[path] for path in live)
        formatted = _rust_bridge.call(
            'radar_format_overlap',
            {
                'record_writer': record.writer,
                'record_title': record.title,
                'record_checkout': str(record.checkout),
                'other_root': str(other.root),
                'other_branch': _branch_of(other),
                'my_writer': writer,
                'my_title': title,
                'my_checkout': str(checkout.root),
                'my_branch': _branch_of(checkout),
                'main_root': str(main_root),
                'trunk': trunk,
                'live': live,
                'now_ms': now_ms,
                'newest_ms': newest,
            },
        )
        key = formatted['key']
        logger.info('[IntegrationRadar] overlap writer=%s other=%s checkout=%s paths=%s',
                    writer, record.writer, record.checkout, ','.join(live))
        advice.append((key, formatted['advice']))
        notified = task.setdefault('_radarNotified', [])
        if key not in notified:
            notified.append(key)
            _append_notice(checkout.common_dir, record.writer, formatted['peer_notice'], now_ms)
    return advice


def _landed_advice(task: dict, checkout: Checkout, written: list[str], trunk: str,
                   now_ms: int) -> list[tuple[str, str]]:
    if checkout.git_dir == checkout.common_dir:
        return []  # the shared checkout is trunk; landings merge into it directly
    base, trunk_sha = _merge_base(checkout, trunk)
    if not base or base == trunk_sha:
        return []
    seen = task.setdefault('_radarLandedChecked', [])
    advice = []
    for relative in written:
        marker = f'{checkout.root}\0{relative}\0{trunk_sha}'
        if marker in seen:
            continue
        seen.append(marker)
        log = _git(checkout.root, 'log', '--no-merges', '--format=%h%x1f%ct%x1f%s',
                   f'{base}..{trunk_sha}', '--', relative)
        if log.returncode != 0:
            continue
        formatted = _rust_bridge.call(
            'radar_format_landed',
            {
                'checkout_root': str(checkout.root),
                'relative': relative,
                'trunk': trunk,
                'base': base,
                'trunk_sha': trunk_sha,
                'log_stdout': log.stdout,
                'now_ms': now_ms,
            },
        )
        if formatted is not None:
            advice.append((formatted['key'], formatted['advice']))
    return advice


def take_notices(task: dict, project_path: str) -> list[str]:
    """Consume the notices other writers and landings left for this conversation."""
    writer, _title = _writer_of(task)
    if not writer:
        return []
    known = task.get('_radarCommonDirs')
    if known is None and project_path:
        checkout = find_checkout(project_path)
        known = task['_radarCommonDirs'] = (
            [] if checkout is None else [str(checkout.common_dir)])
    roots = list(known or ())
    if not roots:
        return []
    return _rust_bridge.call('radar_take_notices', {'common_dirs': roots, 'writer': writer})


def notify_landing(top, landed_paths: Iterable[str], *, commit: str, subject: str,
                   branch: str, landed_root=None) -> list[dict]:
    """Leave notices for writers whose unlanded work changes a landed path.

    TOP is the checkout that received the merge. The landed checkout's own
    records are retired: its work is on trunk now. Returns one entry per
    notified writer for the landing report.
    """
    checkout = find_checkout(top)
    if checkout is None:
        return []
    trunk = trunk_ref(checkout.common_dir)
    if not trunk:
        return []
    landed = {path for path in landed_paths if not output_family(path)}
    landed_root = Path(os.path.realpath(landed_root)) if landed_root else None
    now_ms = int(time.time() * 1000)
    notified = []
    for record in _records(checkout.common_dir):
        if landed_root is not None and record.checkout == landed_root:
            _retire(record)
            continue
        if not _checkout_exists(record.checkout):
            _retire(record)
            continue
        shared = sorted(landed & set(record.paths))
        if not shared:
            continue
        other = find_checkout(record.checkout)
        live = live_paths(other, trunk, shared) if other else None
        if not live:
            continue
        live = sorted(live)
        text = _rust_bridge.call('radar_format_landing_notice', {
            'branch': branch, 'trunk': trunk, 'commit': commit, 'subject': subject,
            'live': live, 'is_shared_checkout': other.git_dir == other.common_dir,
        })
        _append_notice(checkout.common_dir, record.writer, text, now_ms)
        logger.info('[IntegrationRadar] landing notice branch=%s writer=%s paths=%s',
                    branch, record.writer, ','.join(live))
        notified.append({'writer': record.writer, 'title': record.title,
                         'checkout': str(record.checkout), 'paths': live})
    return notified

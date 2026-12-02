"""Project evolution-journal maintenance: injection budgeting + rotation.

Parsing, budgeting, injection rendering, and rotation planning are delegated to
``tofu-project-cli`` (``packages/tofu-project/src/journal_core.rs``).
"""

from __future__ import annotations

import os

from lib.json_store import locked_path, read_text, write_text_atomic
from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name)
    if not raw:
        return default
    try:
        val = int(raw)
        return val if val > 0 else default
    except (ValueError, TypeError) as e:
        logger.debug('[Journal] bad %s=%r (%s) — using default %d', name, raw, e, default)
        return default


RECENT_INJECT_BYTES = _env_int('TOFU_JOURNAL_RECENT_BYTES', 24_000)
INJECT_INDEX_MAX = _env_int('TOFU_JOURNAL_INDEX_MAX', 80)
_HEADER_CAP = 2_000
_TITLE_CAP = 160
ROTATE_THRESHOLD_BYTES = _env_int('TOFU_JOURNAL_ROTATE_THRESHOLD', 512 * 1024)
ROTATE_KEEP_BYTES = _env_int('TOFU_JOURNAL_ROTATE_KEEP', 200 * 1024)
_READ_CAP_BYTES = _env_int('TOFU_JOURNAL_READ_CAP', 1_500_000)


def split_entries(text: str) -> tuple[str, list[str]]:
    res = _rust_bridge.call('journal_split_entries', {'text': text})
    return res[0], list(res[1])


def _partition_by_budget(entries: list[str], max_bytes: int) -> tuple[list[str], list[str]]:
    res = _rust_bridge.call('journal_partition_by_budget', {
        'entries': list(entries), 'max_bytes': int(max_bytes),
    })
    return list(res[0]), list(res[1])


def _entry_title(entry: str) -> str:
    return _rust_bridge.call('journal_entry_title', {'entry': entry})


def _month_of(entry: str) -> str:
    return _rust_bridge.call('journal_month_of', {'entry': entry})


def build_injection(text: str, *, recent_bytes: int = RECENT_INJECT_BYTES,
                    index_max: int = INJECT_INDEX_MAX) -> str:
    return _rust_bridge.call('journal_build_injection', {
        'text': text,
        'recent_bytes': int(recent_bytes),
        'index_max': int(index_max),
    })


def read_for_injection(journal_path: str) -> str:
    try:
        with open(journal_path, encoding='utf-8', errors='replace') as f:
            raw = f.read(_READ_CAP_BYTES)
    except OSError as e:
        logger.warning('[Journal] read failed for %s: %s', journal_path, e)
        return ''
    return build_injection(raw)


def _archive_dir(project_root: str) -> str:
    return os.path.join(project_root, '.tofu', 'journal-archive')


def _archive_entries(project_root: str, entries: list[str]) -> None:
    adir = _archive_dir(project_root)
    by_month: dict[str, list[str]] = {}
    for e in entries:
        by_month.setdefault(_month_of(e), []).append(e)
    _write_archive_batches(adir, by_month)


def _write_archive_batches(adir: str, by_month: dict[str, list[str]]) -> None:
    for month, es in by_month.items():
        path = os.path.join(adir, f'JOURNAL-{month}.md')
        with locked_path(path):
            existing = read_text(path, default='')
            if not existing.strip():
                existing = (f'# Journal archive — {month}\n\n'
                            '> Entries rotated out of the live JOURNAL.md, kept for '
                            'grep / history. Cold storage; ordering within a file is '
                            'per-rotation-batch, not strictly global.\n')
            block = ''.join(es).rstrip('\n')
            new = existing.rstrip('\n') + '\n\n' + block + '\n'
            write_text_atomic(path, new)


def maybe_rotate(journal_path: str, project_root: str, *,
                 threshold: int = ROTATE_THRESHOLD_BYTES,
                 keep_bytes: int = ROTATE_KEEP_BYTES) -> int | None:
    try:
        size = os.path.getsize(journal_path)
    except OSError as e:
        logger.debug('[Journal] size probe failed for %s: %s', journal_path, e)
        return None
    if size < threshold:
        return None
    try:
        with locked_path(journal_path):
            text = read_text(journal_path, default='')
            plan = _rust_bridge.call('journal_plan_rotation', {
                'text': text,
                'threshold': int(threshold),
                'keep_bytes': int(keep_bytes),
            })
            if not plan:
                return None
            _write_archive_batches(_archive_dir(project_root), plan['by_month'])
            write_text_atomic(journal_path, plan['new_text'])
            archived_count = int(plan['archived_count'])
    except OSError as e:
        logger.warning('[Journal] rotation failed for %s: %s', journal_path, e)
        return None
    logger.info('[Journal] Rotated %d oldest entries out of %s (kept newest ~%d KB)',
                archived_count, journal_path, keep_bytes // 1024)
    return archived_count

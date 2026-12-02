"""Per-turn net-diff builder (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _turn_mods(task: dict, roots: list[str]) -> list[dict]:
    """Task-scoped journal mods, deduped to the first record per (root, path)."""
    from lib.project_mod import get_modifications
    from lib.project_mod.modifications import _get_session_dir
    from lib.project_mod.undo_payloads import hydrate_record

    conv_id = (task or {}).get('convId')
    task_id = (task or {}).get('id')
    task_start = float((task or {}).get('created_at') or 0)

    mods: list[dict] = []
    seen: set[tuple[str, str]] = set()
    for root in roots:
        root_mods = get_modifications(root, conv_id=conv_id, include_content=False) or []
        if not root_mods:
            continue
        filtered = _rust_bridge.call(
            'commit_round.filter_own_mods',
            {
                'root_mods': root_mods,
                'task_id': task_id if isinstance(task_id, str) else None,
                'task_start': task_start,
                'is_configured_root': True,
                'recover_conversation_journal': False,
                'has_conv_id': bool(conv_id),
            },
            sanitize=True,
        )
        for m in filtered.get('mods') or []:
            key = (root, m.get('path', ''))
            if key in seen:
                continue
            seen.add(key)
            mods.append(hydrate_record(_get_session_dir(root), m))
    return mods


def _decode_baseline(mod: dict):
    if not mod.get('existed', True):
        return None, 'created'
    if 'originalContent' not in mod:
        return None, 'no_preimage'
    try:
        from lib.project_mod.modifications import _decode_original
        original = _decode_original(mod)
    except Exception as e:
        logger.debug('[TurnDiff] baseline decode failed for %s: %s', mod.get('path'), e)
        return None, 'binary'
    if isinstance(original, bytes):
        return None, 'binary'
    return original, 'ok'


def _read_current(base_path: str, path: str, max_file_chars: int):
    target = path if os.path.isabs(path) else os.path.join(base_path, path)
    try:
        size = os.path.getsize(target)
    except OSError:
        return None, 'missing'
    if size > max_file_chars * 2:
        return None, 'too_big'
    try:
        with open(target, 'rb') as f:
            raw = f.read(max_file_chars * 2 + 1)
    except OSError as e:
        logger.debug('[TurnDiff] read failed for %s: %s', path, e)
        return None, 'missing'
    try:
        text = raw.decode('utf-8')
    except UnicodeDecodeError:
        return None, 'binary'
    return text, 'ok'


def build_turn_diff_block(
    task: dict | None,
    project_path: str | None,
    project_paths: list[str] | None = None,
    *,
    max_files: int = 6,
    max_file_chars: int = 64_000,
    max_diff_lines: int = 60,
    max_total_chars: int = 6_000,
) -> str | None:
    """Build a markdown block with this turn's net per-file unified diffs."""
    if not task:
        return None
    roots: list[str] = []
    for p in ([project_path] + list((project_paths or [])[1:])):
        if p and p not in roots:
            roots.append(p)
    if not roots:
        return None

    try:
        mods = _turn_mods(task, roots)
    except Exception as e:
        logger.debug('[TurnDiff] journal scan failed: %s', e)
        return None
    if not mods:
        return None

    entries = []
    for mod in mods:
        path = mod.get('path', '')
        if not path:
            continue
        base = mod.get('basePath') or roots[0]
        baseline, base_status = _decode_baseline(mod)
        current, cur_status = _read_current(base, path, max_file_chars)
        entries.append({
            'path': path,
            'baseline': baseline,
            'baseStatus': base_status,
            'current': current,
            'curStatus': cur_status,
        })

    res = _rust_bridge.call(
        'commit_round.build_turn_diff_markdown',
        {
            'entries': entries,
            'max_files': max_files,
            'max_file_chars': max_file_chars,
            'max_diff_lines': max_diff_lines,
            'max_total_chars': max_total_chars,
        },
        sanitize=True,
    )
    block = res.get('block')
    if not block:
        return None
    logger.info(
        '[TurnDiff] task=%s files=%d +%d/−%d omitted=%d chars=%d',
        task.get('id') or '',
        int(res.get('filesChanged') or 0),
        int(res.get('totalAdded') or 0),
        int(res.get('totalRemoved') or 0),
        int(res.get('filesOmitted') or 0),
        len(block),
    )
    return block

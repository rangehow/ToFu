"""Resolve landing conflicts that have exactly one resolution keeping both sides.

Entry point: ``resolve_insertion_conflicts(paths, run, causes=None)``.
All conflict parsing, append-only math, marker sizing, diff3 hunk merging,
and conflict-line reporting run in pure Rust (``packages/tofu-project``).
"""
from __future__ import annotations

import base64
from pathlib import Path
import tempfile

from lib.project_mod import _rust_bridge

APPEND_ONLY_ATTRIBUTE = 'tofu-append-only'
APPEND_ONLY_DEFAULT = frozenset({'JOURNAL.md'})


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode('ascii')


def resolve_insertion_conflicts(paths, run, causes=None) -> list[str]:
    """Stage every conflict with one both-sides resolution; return the paths still unmerged."""
    append_only = _append_only(paths, run)
    remaining = []
    for path in paths:
        cause = _resolve(path, run, path in append_only)
        if cause:
            remaining.append(path)
            if causes is not None:
                causes[path] = cause
    return remaining


def _append_only(paths, run) -> set[str]:
    if not paths:
        return set()
    listed = run(['check-attr', '--cached', '-z', APPEND_ONLY_ATTRIBUTE, '--', *paths])
    return set(_rust_bridge.call('ic_parse_append_only', {
        'paths': list(paths),
        'stdout_b64': _b64(listed.stdout),
        'returncode': int(listed.returncode),
    }))


def _stages(path, run) -> dict[int, tuple[str, str]]:
    listed = run(['ls-files', '-u', '-z', '--', path])
    raw = _rust_bridge.call('ic_parse_stages', {
        'path': path,
        'stdout_b64': _b64(listed.stdout),
    })
    return {int(k): (v[0], v[1]) for k, v in raw.items()}


def _stages_payload(stages: dict[int, tuple[str, str]]) -> dict[str, list[str]]:
    return {str(k): [v[0], v[1]] for k, v in stages.items()}


def _resolve(path, run, append_only) -> str:
    """'' once PATH is staged resolved, else the cause it stays unmerged."""
    stages = _stages(path, run)
    if append_only and 1 not in stages and {2, 3} <= set(stages) and stages[2][0] == stages[3][0]:
        stages[1] = (stages[2][0], '')
    if set(stages) != {1, 2, 3}:
        return _rust_bridge.call('ic_stage_cause', {'stages': _stages_payload(stages)})
    mode = _rust_bridge.call('ic_resolve_mode', {'stages': _stages_payload(stages)})
    if mode is None:
        return 'file mode or type changed on both sides'
    blobs: list[bytes] = []
    for stage in (2, 1, 3):
        if not stages[stage][1]:
            blobs.append(b'')
            continue
        read = run(['cat-file', 'blob', stages[stage][1]])
        if read.returncode:
            return 'a conflicting version is unreadable'
        blobs.append(read.stdout)
    if any(b'\0' in blob for blob in blobs):
        return 'binary content changed on both sides'
    content: bytes | None = None
    if append_only:
        appended_b64 = _rust_bridge.call('ic_appended', {
            'ours_b64': _b64(blobs[0]),
            'base_b64': _b64(blobs[1]),
            'theirs_b64': _b64(blobs[2]),
        })
        if appended_b64 is not None:
            content = base64.b64decode(appended_b64)
    with tempfile.TemporaryDirectory(prefix='tofu-insertion-merge-') as directory:
        if content is None:
            if not stages[1][1]:
                return 'both sides created the file'
            size = int(_rust_bridge.call('ic_marker_size', {
                'blobs_b64': [_b64(b) for b in blobs],
            }))
            names = []
            for name, blob in zip(('ours', 'base', 'theirs'), blobs):
                (Path(directory) / name).write_bytes(blob)
                names.append(str(Path(directory) / name))
            merged = run(['merge-file', '-p', '--diff3', f'--marker-size={size}',
                          '-L', 'ours', '-L', 'base', '-L', 'theirs', *names])
            if merged.returncode < 0 or merged.returncode >= 128:
                return 'git merge-file failed'
            if merged.returncode == 0:
                content = merged.stdout
            else:
                res = _rust_bridge.call('ic_merge_hunks', {
                    'merged_b64': _b64(merged.stdout),
                    'size': size,
                    'base_b64': _b64(blobs[1]),
                })
                if res['content_b64'] is None:
                    return res['cause']
                content = base64.b64decode(res['content_b64'])
        (Path(directory) / 'resolved').write_bytes(content)
        written = run(['hash-object', '-w', '--no-filters', '--', str(Path(directory) / 'resolved')])
    if written.returncode:
        return 'the resolution could not be written'
    oid = written.stdout.decode().strip()
    if run(['update-index', '--cacheinfo', f'{mode},{oid},{path}']).returncode:
        return 'the resolution could not be staged'
    return ''

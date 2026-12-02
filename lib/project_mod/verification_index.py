"""Content-addressed test discovery for immutable verification snapshots.

Path selection, Git ls-tree / cat-file parsing, checksums, and atomic cache
reads/writes are backed by ``tofu-project-cli``
(``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

import base64
import dataclasses
import hashlib
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

from lib.project_mod import _rust_bridge

TEST_DIRECTORY = 'tests'


class UnsupportedIndex(ValueError):
    """A selector/filesystem feature needs the selector's ordinary discovery."""


@dataclasses.dataclass
class IndexResult:
    index: dict
    parsed: int
    reused: int
    seconds: float
    cache_error: str = ''


def select_paths(inventory, paths=None) -> list[str]:
    return list(_rust_bridge.call('vi_select_paths', {
        'inventory': list(inventory), 'paths': [os.fspath(p) for p in (paths or ())],
    }))


def _git(root, *args, input=None):
    from lib.tools.process_environment import inherited_child_environment
    env = {key: value for key, value in inherited_child_environment().items()
           if not key.startswith('GIT_')}
    env.update(LC_ALL='C', GIT_OPTIONAL_LOCKS='0')
    return subprocess.run(['git', *args], cwd=root, env=env, input=input,
                          capture_output=True, check=True).stdout


def is_test_root_path(path) -> bool:
    return bool(_rust_bridge.call('vi_is_test_root_path', {'path': os.fspath(path)}))


def test_inventory(root, revision):
    raw = _git(root, 'ls-tree', '-r', '-z', '--full-tree', revision)
    try:
        return _rust_bridge.call('vi_parse_ls_tree', {
            'stdout_b64': base64.b64encode(raw).decode('ascii'),
        })
    except ValueError as err:
        msg = str(err)
        if msg.startswith('UNSUPPORTED_INDEX:'):
            raise UnsupportedIndex(msg[len('UNSUPPORTED_INDEX:'):]) from err
        raise


def _sources(root, blobs):
    if not blobs:
        return {}
    output = _git(root, 'cat-file', '--batch', input=('\n'.join(blobs) + '\n').encode('ascii'))
    return _rust_bridge.call('vi_parse_cat_file_batch', {
        'blobs': list(blobs),
        'output_b64': base64.b64encode(output).decode('ascii'),
    })


def _checksum(entries):
    return _rust_bridge.call('vi_checksum', {'entries': entries})


def _read_cache(path, extractor):
    return _rust_bridge.call('vi_read_cache', {'path': os.fspath(path), 'extractor': extractor})


def _publish(path, payload):
    return _rust_bridge.call('vi_publish_cache', {'path': os.fspath(path), 'payload': payload})


def build_index(root, revision, selector, cache_path, paths=None) -> IndexResult:
    started = time.perf_counter()
    if not callable(getattr(selector, 'refs_of_test_file', None)):
        raise UnsupportedIndex('selector has no pure reference extractor')
    inventory = test_inventory(root, revision)
    selected = select_paths(inventory, paths)
    extractor = hashlib.sha256(Path(selector.__file__).read_bytes()
                               + sys.implementation.cache_tag.encode()).hexdigest()
    saved = _read_cache(cache_path, extractor) if cache_path else {}
    by_blob = {entry['blob']: entry['refs'] for entry in saved.values()}
    missing = sorted({inventory[path] for path in selected} - by_blob.keys())
    for blob, source in _sources(root, missing).items():
        by_blob[blob] = sorted(selector.refs_of_test_file(source))
    entries = {path: {'blob': blob, 'refs': by_blob[blob]}
               for path, blob in inventory.items() if blob in by_blob}
    error = ''
    if cache_path and entries != saved:
        error = _publish(cache_path, {'version': 1, 'extractor': extractor, 'entries': entries,
                                      'checksum': _checksum(entries)})
    resolve = getattr(selector, 'resolve_references', None) or (lambda path, refs: refs)
    return IndexResult({path: {'refs': resolve(path, entries[path]['refs'])} for path in selected},
                       len(missing), len(selected) - len(missing),
                       time.perf_counter() - started, error)


def measure(root, revision='HEAD', repetitions=3):
    from lib.project_mod import landing_verification as landing

    head = landing._git(root, 'rev-parse', '--verify', f'{revision}^{{commit}}')
    if head.returncode:
        raise ValueError(head.stderr.strip())
    head = head.stdout.strip()
    timings = {name: [] for name in ('ordinary_cold', 'content_cold', 'content_warm', 'scoped_cold')}
    with landing.merge_checkout(root, head) as checkout, tempfile.TemporaryDirectory() as temporary:
        selector = landing._load_selector(checkout)
        expected = None
        parsed = []
        for repeat in range(repetitions):
            cache = Path(temporary) / f'index-{repeat}.json'
            order = ('ordinary_cold', 'content_cold') if repeat % 2 == 0 else ('content_cold', 'ordinary_cold')
            for kind in order:
                started = time.perf_counter()
                if kind == 'ordinary_cold':
                    index = selector.build_index(str(checkout / 'tests'), None)
                else:
                    result = build_index(root, head, selector, cache)
                    index = result.index
                    parsed.append(result.parsed)
                timings[kind].append(time.perf_counter() - started)
                refs = {path: row['refs'] for path, row in index.items()}
                if expected is None:
                    expected = refs
                if refs != expected:
                    raise AssertionError('index reference sets differ')
            started = time.perf_counter()
            warm = build_index(root, head, selector, cache)
            timings['content_warm'].append(time.perf_counter() - started)
            assert warm.parsed == 0 and {p: row['refs'] for p, row in warm.index.items()} == expected
            first = sorted(expected)[0]
            started = time.perf_counter()
            scoped = build_index(root, head, selector,
                Path(temporary) / f'scoped-{repeat}.json', [first])
            timings['scoped_cold'].append(time.perf_counter() - started)
            assert scoped.index == {first: {'refs': expected[first]}} and scoped.parsed == 1
        return {'revision': head, 'python': sys.version, 'files': len(expected),
                'equivalent_reference_sets': True, 'cold_blobs_parsed': parsed,
                'cache_bytes': cache.stat().st_size,
                'samples_seconds': timings,
                'median_seconds': {name: statistics.median(values) for name, values in timings.items()},
                'scope': 'Index preparation only; scoped mode selects one test file.'}

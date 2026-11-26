#!/usr/bin/env python3
"""Read-only census of Cargo build output and caches on this host.

Responsibility: count files and allocated bytes of every Cargo target
directory and Cargo cache Tofu's agents create, split by filesystem
(node-local ``/tmp`` versus the DolphinFS account whose quota counts files),
and name the checkout each target belongs to. It never writes, deletes or
locks anything; ``docs/RUST_BUILDS.md`` records its before/after numbers.

Entry point: ``python3 scripts/cargo_footprint.py [--project <checkout>] [--json]``.
Dependencies: standard library only.
"""

from __future__ import annotations

import argparse
import json
import os
import stat
import sys
import time
from pathlib import Path

PROFILE_DIRS = ('debug', 'release', '.fingerprint')


def is_cargo_target(path: str, names: set[str]) -> bool:
    """Cargo's own markers, or a ``target``/``target-*`` directory holding a profile."""
    if '.rustc_info.json' in names:
        return True
    has_profile = any(name in names for name in PROFILE_DIRS)
    named_target = os.path.basename(path) == 'target' or os.path.basename(path).startswith('target-')
    return has_profile and ('CACHEDIR.TAG' in names or named_target)


def measure_tree(root: str) -> tuple[int, int]:
    """(entries, bytes) below ROOT: allocated bytes locally, apparent bytes on DolphinFS,
    whose FUSE mount under-reports ``st_blocks`` (a 1.3 GB toolchain shows 183 KiB)."""
    apparent = filesystem_of(root) == 'dolphinfs'
    files = 0
    blocks = 0
    seen: set[tuple[int, int]] = set()
    stack = [root]
    while stack:
        current = stack.pop()
        try:
            entries = list(os.scandir(current))
        except OSError:
            continue
        for entry in entries:
            try:
                info = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if stat.S_ISDIR(info.st_mode):
                stack.append(entry.path)
            files += 1
            if info.st_nlink > 1:
                key = (info.st_dev, info.st_ino)
                if key in seen:
                    continue
                seen.add(key)
            blocks += info.st_size if apparent else info.st_blocks * 512
    return files, blocks


def find_targets(root: str) -> list[str]:
    """Every Cargo target directory below ``root``; does not descend into one."""
    found: list[str] = []
    stack = [root]
    while stack:
        current = stack.pop()
        try:
            entries = [entry for entry in os.scandir(current)]
        except OSError:
            continue
        names = {entry.name for entry in entries}
        if is_cargo_target(current, names):
            found.append(current)
            continue
        for entry in entries:
            if entry.name in ('.git', 'node_modules', '.venv') or entry.is_symlink():
                continue
            if entry.is_dir(follow_symlinks=False):
                stack.append(entry.path)
    return found


def live_target_dirs() -> dict[str, list[int]]:
    """Target directories a running cargo/rustc names (CARGO_TARGET_DIR or cwd)."""
    live: dict[str, list[int]] = {}
    uid = os.getuid()
    for pid in filter(str.isdigit, os.listdir('/proc')):
        try:
            if os.stat(f'/proc/{pid}').st_uid != uid:
                continue
            name = Path(f'/proc/{pid}/comm').read_text().strip()
            if name not in ('cargo', 'rustc', 'remote_cargo'):
                continue
            environ = Path(f'/proc/{pid}/environ').read_bytes().split(b'\0')
            cwd = os.readlink(f'/proc/{pid}/cwd')
        except OSError:
            continue
        target = next((item[len(b'CARGO_TARGET_DIR='):].decode() for item in environ
                       if item.startswith(b'CARGO_TARGET_DIR=')), os.path.join(cwd, 'target'))
        live.setdefault(os.path.realpath(target), []).append(int(pid))
    return live


def owner_checkout(path: str) -> str | None:
    parts = Path(path).parts
    for index, part in enumerate(parts):
        if part.startswith('project-worker-') or part.startswith('.spare-'):
            return str(Path(*parts[:index + 1]))
    return None


def scan_roots(project: Path) -> list[tuple[str, str]]:
    """(label, root) pairs: node-local placements, then DolphinFS ones."""
    uid = os.getuid()
    home = Path.home()
    tmp = Path('/tmp')
    local = [str(path) for path in sorted(tmp.glob(f'tofu-{uid}-*')) if path.is_dir()]
    local += [str(path) for path in sorted(tmp.glob('*target*')) if path.is_dir()]
    local += [str(path) for path in sorted(home.glob('.cache/*target*')) if path.is_dir()]
    local += [str(home / 'target')] if (home / 'target').is_dir() else []
    dolphin = [str(path) for path in sorted(project.glob('packages/*')) if path.is_dir()]
    dolphin += [str(path) for path in sorted(project.glob('benchmarks/**/target*')) if path.is_dir()]
    dolphin += [str(path) for path in sorted(project.glob('target*')) if path.is_dir()]
    return [('local', root) for root in local] + [('dolphinfs', root) for root in dolphin]


def cargo_caches() -> list[str]:
    cargo_home = Path(os.environ.get('CARGO_HOME') or Path.home() / '.cargo')
    rustup_home = Path(os.environ.get('RUSTUP_HOME') or cargo_home.parent / '.rustup')
    caches = [cargo_home / 'registry', cargo_home / 'git', rustup_home]
    sccache = os.environ.get('SCCACHE_DIR')
    if sccache:
        caches.append(Path(sccache))
    return [str(path) for path in caches if path.is_dir()]


def filesystem_of(path: str) -> str:
    return 'dolphinfs' if os.path.realpath(path).startswith('/mnt/dolphinfs/') else 'local'


def census(project: Path) -> dict:
    started = time.time()
    live = live_target_dirs()
    targets: list[dict] = []
    seen: set[str] = set()
    for _label, root in scan_roots(project):
        for target in find_targets(root):
            real = os.path.realpath(target)
            if real in seen:
                continue
            seen.add(real)
            files, size = measure_tree(target)
            targets.append({'path': target, 'filesystem': filesystem_of(target), 'files': files,
                            'bytes': size, 'checkout': owner_checkout(target),
                            'live_pids': live.get(real, [])})
    caches = []
    for cache in cargo_caches():
        files, size = measure_tree(cache)
        caches.append({'path': cache, 'filesystem': filesystem_of(cache), 'files': files, 'bytes': size})
    totals: dict[str, dict[str, int]] = {}
    for row in targets + caches:
        bucket = totals.setdefault(row['filesystem'], {'files': 0, 'bytes': 0, 'entries': 0})
        bucket['files'] += row['files']
        bucket['bytes'] += row['bytes']
        bucket['entries'] += 1
    return {'observed_at': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'seconds': round(time.time() - started, 1),
            'targets': sorted(targets, key=lambda row: -row['files']), 'caches': caches, 'totals': totals}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--project', type=Path, default=Path(__file__).resolve().parents[1],
                        help='checkout whose packages/ and benchmarks/ hold DolphinFS targets')
    parser.add_argument('--json', action='store_true', help='print the full census as JSON')
    args = parser.parse_args(argv)
    result = census(args.project)
    if args.json:
        json.dump(result, sys.stdout, indent=1)
        print()
        return 0
    for row in result['targets'] + result['caches']:
        live = f" live={row['live_pids']}" if row.get('live_pids') else ''
        print(f"{row['filesystem']:9} {row['files']:>9} files {row['bytes'] / 2**30:8.2f} GiB  {row['path']}{live}")
    for name, bucket in result['totals'].items():
        print(f"TOTAL {name}: {bucket['entries']} dirs, {bucket['files']} files, {bucket['bytes'] / 2**30:.2f} GiB")
    print(f"observed_at={result['observed_at']} seconds={result['seconds']}")
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

"""Pruned discovery walk for managed repository preparation, resumable through a journal.

Journal loading, validation, and boundary summarization are backed by
``tofu-project-cli`` (``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

from dataclasses import dataclass, field
import json
import os
from pathlib import Path

from lib.project_mod import _rust_bridge

PROJECT_MANIFESTS = frozenset({
    'pyproject.toml', 'setup.py', 'package.json', 'deno.json', 'deno.jsonc', 'Cargo.toml',
    'go.mod', 'pom.xml', 'build.gradle', 'build.gradle.kts', 'build.sbt', 'composer.json',
    'Gemfile', 'mix.exs', 'pubspec.yaml', 'Package.swift', 'CMakeLists.txt', 'meson.build',
    'MODULE.bazel', 'cabal.project', 'stack.yaml',
})
_JOURNAL_FORMAT = 1


@dataclass
class Discovery:
    """What the walk found; paths are folder-relative with '/' separators."""
    declared: bool = False
    units: dict[str, str] = field(default_factory=dict)
    projects: list[str] = field(default_factory=list)
    project_folders: dict[str, int] = field(default_factory=dict)
    listed: int = 0
    resumed: int = 0

    def project_shares(self) -> dict[str, str]:
        return _rust_bridge.call('disc_project_shares', {
            'project_folders': [[p, c] for p, c in self.project_folders.items()],
            'projects': self.projects,
        })


class Journal:
    """Append-only listings of one discovery, outside the folder; ``path=None`` keeps none."""

    def __init__(self, path: Path | None, *, root: str, rules: str):
        self._path = path
        self._header = {'journal': _JOURNAL_FORMAT, 'root': root, 'rules': rules}
        self._stream = None

    def load(self) -> dict[str, dict]:
        if self._path is None:
            return {}
        return _rust_bridge.call('disc_journal_load', {
            'path': os.fspath(self._path), 'header': self._header,
        })

    def append(self, record: dict) -> None:
        if self._path is None:
            return
        if self._stream is None:
            self._path.parent.mkdir(parents=True, exist_ok=True)
            self._stream = open(self._path, 'ab')
            if self._stream.tell() == 0:
                self._write(self._header)
        self._write(record)

    def _write(self, value: dict) -> None:
        self._stream.write(json.dumps(value, ensure_ascii=True, separators=(',', ':')).encode() + b'\n')
        self._stream.flush()

    def close(self) -> None:
        if self._stream is not None:
            self._stream.close()
            self._stream = None

    def discard(self) -> None:
        self.close()
        if self._path is not None:
            self._path.unlink(missing_ok=True)


def _valid(record) -> bool:
    return bool(_rust_bridge.call('disc_valid_record', {'record': record}))


def _list(root: Path, directory: str, skip) -> dict:
    try:
        with os.scandir(root / directory if directory else root) as entries:
            listing = [(entry.name, entry.is_dir(follow_symlinks=False),
                        entry.is_file(follow_symlinks=False)) for entry in entries]
    except OSError:
        return {'d': directory, 'k': 'unlisted'}
    directories = {name for name, is_directory, _ in listing if is_directory}
    files = {name for name, _, is_file in listing if is_file}
    if directory:
        if '.git' in directories or '.git' in files:
            return {'d': directory, 'k': 'repository'}
        if 'pyvenv.cfg' in files or 'conda-meta' in directories:
            return {'d': directory, 'k': 'environment'}
        if files & PROJECT_MANIFESTS:
            return {'d': directory, 'k': 'project'}
    children, others = [], len(listing) > len(directories)
    for name in sorted(directories):
        child = f'{directory}/{name}' if directory else name
        if skip(child):
            others = True
        else:
            children.append(child)
    record = {'d': directory, 'k': 'directory', 'c': children, 'x': others}
    if not directory:
        record['m'] = bool(files & PROJECT_MANIFESTS)
    return record


def discover(root: Path, journal: Journal, *, skip, advanced) -> Discovery:
    records = journal.load()
    found = Discovery()
    order, stack = [], ['']
    try:
        while stack:
            directory = stack.pop()
            record = records.get(directory)
            if record is None:
                record = _list(root, directory, skip)
                journal.append(record)
                records[directory] = record
                found.listed += 1
            else:
                found.resumed += 1
            order.append(directory)
            stack.extend(reversed(record.get('c', [])))
            advanced()
    finally:
        journal.close()
    summary = _rust_bridge.call('disc_summarize', {'order': order, 'records': records})
    found.declared = bool(summary['declared'])
    found.units = dict(summary['units'])
    found.projects = list(summary['projects'])
    found.project_folders = {k: int(v) for k, v in summary['project_folders'].items()}
    return found

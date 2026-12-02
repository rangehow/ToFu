"""Lazy imports load the application source this process pinned near boot."""
from __future__ import annotations

import base64
from collections.abc import Iterable, Iterator
import importlib.machinery
import importlib.util
import linecache
import os
import sys
import threading
import time

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)
_PACKAGE_INIT, SNAPSHOT_FORMAT, _BOOTSTRAPPED = '__init__.py', 'tofu.execution-source-snapshot/v1', None
NON_APPLICATION_PACKAGES = frozenset({'tests'})


def source_identity(sources: Iterable[tuple[str, bytes]]) -> dict:
    return _rust_call('runtime.pinned_import.source_identity', {
        'sources': [[p, base64.b64encode(b).decode('ascii')] for p, b in sources],
    })


def _read_pin(path: str) -> dict | None:
    return _rust_call('runtime.pinned_import.read_pin', {'path': path})


_DEFAULT_READ_PIN = _read_pin
_DEFAULT_SCANDIR = os.scandir


def application_sources(root: str) -> Iterator[str]:
    return _importable_sources(root, recurse=True, ignore_errors=False, skip_packages=NON_APPLICATION_PACKAGES)


def _importable_sources(directory: str, *, recurse: bool, ignore_errors: bool = True,
                        skip_packages: frozenset[str] = frozenset()) -> Iterator[str]:
    root, skip, exts = os.fspath(directory), sorted(skip_packages), list(importlib.machinery.EXTENSION_SUFFIXES)
    if os.scandir is _DEFAULT_SCANDIR:
        return iter(_rust_call('runtime.pinned_import.importable_sources', {
            'directory': root, 'recurse': recurse, 'ignore_errors': ignore_errors,
            'skip_packages': skip, 'extension_suffixes': exts,
        }))
    pending, out = [root], []
    while pending:
        current = pending.pop()
        try:
            with os.scandir(current) as entries:
                names = [entry.name for entry in entries]
        except OSError:
            if not ignore_errors:
                raise
            continue
        step = _rust_call('runtime.pinned_import.classify_dir_entries', {
            'current': current, 'root': root, 'names': names,
            'recurse': recurse, 'skip_packages': skip, 'extension_suffixes': exts,
        })
        out.extend(step['sources'])
        pending.extend(step['subdirs'])
    return iter(out)


class _PinnedSourceLoader(importlib.machinery.SourceFileLoader):
    def __init__(self, fullname: str, path: str, store_id: int, mtime: float, size: int) -> None:
        super().__init__(fullname, path)
        self._store_id, self._mtime, self._size = store_id, mtime, size

    def _on_disk(self) -> bool:
        return bool(_rust_call('runtime.pinned_import.pin_on_disk', {'id': self._store_id, 'path': self.path}))

    def path_stats(self, path):
        return {'mtime': self._mtime, 'size': self._size} if path == self.path else super().path_stats(path)

    def get_data(self, path):
        if path != self.path:
            return super().get_data(path)
        return base64.b64decode(_rust_call('runtime.pinned_import.pin_source',
                                           {'id': self._store_id, 'path': self.path})['source_b64'])

    def set_data(self, path, data, *, _mode=0o666):
        if self._on_disk():
            super().set_data(path, data, _mode=_mode)

    def exec_module(self, module):
        if not self._on_disk():
            source = importlib.util.decode_source(self.get_data(self.path))
            linecache.cache[self.path] = (self._size, None, source.splitlines(True), self.path)
        super().exec_module(module)


class PinnedImportSource:
    """Meta-path finder serving application modules from their pinned source."""

    def __init__(self, roots: Iterable[str], *, _store_id: int | None = None) -> None:
        self._roots = frozenset(os.path.abspath(root) for root in roots)
        self._root_prefixes = tuple(r + os.sep for r in self._roots)
        self._store_id: int = (_store_id if _store_id is not None else int(
            _rust_call('runtime.pinned_import.create_store', {'roots': sorted(self._roots)})['id']))
        self._packages: set[str] = set()
        self._sweeps: list[threading.Thread] = []
        self._lock, self._frozen, self.loaded_modules = threading.Lock(), False, ()

    def _call(self, op: str, **kw):
        return _rust_call(f'runtime.pinned_import.{op}', {'id': self._store_id, **kw})

    def _insert_meta_path(self) -> None:
        pos = next((i for i, f in enumerate(sys.meta_path)
                    if f is importlib.machinery.PathFinder), len(sys.meta_path))
        sys.meta_path.insert(pos, self)

    def install(self) -> None:
        trees = []
        for name, module in list(sys.modules.items()):
            directory = self._application_package(name, getattr(module, '__spec__', None))
            if directory is not None:
                self._packages.add(name)
                self._call('adopt_package', name=name)
                trees.append(directory)
        self._insert_meta_path()
        self._sweep(sorted(self._roots), trees)

    def uninstall(self) -> None:
        if self in sys.meta_path:
            sys.meta_path.remove(self)

    def join(self) -> None:
        with self._lock:
            sweeps = list(self._sweeps)
        for sweep in sweeps:
            sweep.join()

    def freeze(self) -> dict:
        self.join()
        if _read_pin is not _DEFAULT_READ_PIN:
            sources = sorted({os.path.abspath(p) for r in self._roots for p in application_sources(r)})
            existing = set(self._call('pin_paths'))
            for path in sources:
                if path not in existing:
                    pin = _read_pin(path)
                    if pin is None:
                        raise RuntimeError(f'Could not pin execution source: {path}')
                    self._call('insert_pin', path=path, **pin)
            identity = self._call('finalize_freeze', sources=sources)
        else:
            identity = self._call('freeze', extension_suffixes=list(importlib.machinery.EXTENSION_SUFFIXES),
                                  skip_packages=sorted(NON_APPLICATION_PACKAGES))
        self._packages.update(self._call('packages'))
        self._frozen = True
        return identity

    def snapshot(self) -> dict:
        if not self._frozen:
            raise RuntimeError('Only a frozen execution generation can be exported')
        raw = self._call('export_snapshot', loaded=self.loaded_module_names())
        raw['pins'] = {p: (f[0], f[1], f[2], base64.b64decode(f[3])) for p, f in raw['pins'].items()}
        return raw

    def loaded_module_names(self) -> list[str]:
        pins = set(self._call('pin_paths'))
        return sorted(name for name, module in list(sys.modules.items())
                      if getattr(getattr(module, '__spec__', None), 'origin', None) in pins)

    @classmethod
    def from_snapshot(cls, snapshot: dict) -> 'PinnedImportSource':
        if not isinstance(snapshot, dict) or snapshot.get('format') != SNAPSHOT_FORMAT:
            raise RuntimeError('Not an execution source snapshot')
        store_id = int(_rust_call('runtime.pinned_import.restore_snapshot', {
            'format': snapshot['format'], 'roots': list(snapshot['roots']),
            'packages': list(snapshot['packages']),
            'pins': {p: [f[0], f[1], f[2], base64.b64encode(f[3]).decode('ascii')]
                     for p, f in snapshot['pins'].items()},
        })['id'])
        source = cls(snapshot['roots'], _store_id=store_id)
        source._packages, source.loaded_modules, source._frozen = (
            set(snapshot['packages']), tuple(snapshot.get('loaded', ())), True)
        return source

    def install_frozen(self) -> None:
        if not self._frozen:
            raise RuntimeError('install_frozen requires a frozen source')
        self._insert_meta_path()

    def identity(self) -> dict:
        return self._call('identity')

    def unchanged_since_freeze(self) -> bool:
        return self._frozen and bool(self._call(
            'unchanged_since_freeze', extension_suffixes=list(importlib.machinery.EXTENSION_SUFFIXES),
            skip_packages=sorted(NON_APPLICATION_PACKAGES)))

    def find_spec(self, fullname, path=None, target=None):
        if self._frozen:
            return self._frozen_spec(fullname, path)
        if target is not None:
            return None
        top = fullname.partition('.')[0]
        if top == fullname:
            return self._top_level(fullname, importlib.machinery.PathFinder.find_spec(fullname, path))
        if top not in self._packages:
            return None
        hit = self._call('lookup_spec', fullname=fullname, entries=list(path or ()),
                         cwd=os.getcwd(), filter_to_roots=False)
        return None if hit is None else self._spec(fullname, hit['origin'], hit, hit['locations'])

    def _frozen_spec(self, fullname, path):
        top, _, tail = fullname.partition('.')
        if top in NON_APPLICATION_PACKAGES or (tail and top not in self._packages):
            return None
        hit = self._call('lookup_spec', fullname=fullname,
                         entries=list(path if path is not None else sys.path),
                         cwd=os.getcwd(), filter_to_roots=path is None)
        if hit is not None:
            return self._spec(fullname, hit['origin'], hit, hit['locations'])
        spec = importlib.machinery.PathFinder.find_spec(fullname, path)
        if spec is not None and spec.origin and not isinstance(spec.loader, importlib.machinery.ExtensionFileLoader):
            if self._call('classify_frozen_miss', fullname=fullname, origin=os.path.abspath(spec.origin),
                          has_submodule_search_locations=spec.submodule_search_locations is not None)['outside_generation']:
                raise ModuleNotFoundError(f'Module {fullname} is outside the prepared execution generation')
        return None

    def _top_level(self, name, spec):
        if spec is None or not spec.has_location:
            return spec
        directory = self._application_package(name, spec)
        if directory is not None:
            with self._lock:
                adopted = name not in self._packages
                self._packages.add(name)
            if adopted:
                self._call('adopt_package', name=name)
                self._sweep((), [directory])
        origin_abs = os.path.abspath(spec.origin)
        if not origin_abs.startswith(self._root_prefixes):
            return spec
        hit = self._call('lookup_pin', path=origin_abs)
        return spec if hit is None else self._spec(name, spec.origin, hit, spec.submodule_search_locations)

    def _application_package(self, name, spec) -> str | None:
        if ('.' in name or name in NON_APPLICATION_PACKAGES or spec is None or not spec.origin
                or not spec.submodule_search_locations):
            return None
        directory, base = os.path.split(os.path.abspath(spec.origin))
        return directory if base == _PACKAGE_INIT and os.path.dirname(directory) in self._roots else None

    def _spec(self, fullname, origin, hit: dict, locations):
        loader = _PinnedSourceLoader(fullname, origin, self._store_id, hit['mtime'], hit['size'])
        return importlib.util.spec_from_file_location(fullname, origin, loader=loader, submodule_search_locations=locations)

    def _sweep(self, roots: Iterable[str], packages: Iterable[str]) -> None:
        sweep = threading.Thread(target=self._pin_sources, args=(tuple(roots), tuple(packages)),
                                 name='tofu-pinned-import-source', daemon=True)
        with self._lock:
            self._sweeps.append(sweep)
        sweep.start()

    def _pin_sources(self, roots: tuple[str, ...], packages: tuple[str, ...]) -> None:
        started = time.monotonic()
        stats = self._call('sweep', roots=list(roots), packages=list(packages),
                           extension_suffixes=list(importlib.machinery.EXTENSION_SUFFIXES))
        scope = [os.path.basename(package) for package in packages] + (['root modules'] if roots else [])
        logger.info('[PinnedImportSource] pinned %d source files of %s (%.1f MiB, %.1f MiB compressed) '
                    'in %.1fs; %d unreadable or rewritten while read load from the checkout',
                    stats['pinned'], ', '.join(scope), stats['source_bytes'] / 2**20,
                    stats['compressed_bytes'] / 2**20, time.monotonic() - started, stats['unpinned'])


def adopt_bootstrapped(source: PinnedImportSource) -> None:
    global _BOOTSTRAPPED
    if _BOOTSTRAPPED is not None:
        raise RuntimeError('A bootstrapped execution source is already installed')
    _BOOTSTRAPPED = source


def bootstrapped() -> PinnedImportSource | None:
    return _BOOTSTRAPPED

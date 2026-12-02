"""In-memory file tree and deterministic archive writer (README §2)."""
from __future__ import annotations

import base64
from dataclasses import dataclass
import hashlib
import os
from pathlib import Path, PurePosixPath
import shutil
import tarfile
import tempfile

from .elf import _call_rust

MANIFEST_NAME = '.manifest.json'
MANIFEST_FORMAT = 1
# A gzip stream named .tgz, never .gz: AGP un-gzips every *.gz asset (contract v1.1).
ARCHIVE_SUFFIX = '.tgz'
ENTRY_TYPES = ('file', 'dir', 'symlink', 'hardlink')
VERSION_DIGEST_HEX = 12
SYMLINK_HOPS = 40
_READ_CHUNK = 1024 * 1024


class TreeError(RuntimeError):
    """A source cannot be represented under the archive contract."""


def canonical_json(value) -> str:
    """Compact, key-sorted JSON: the one serialization of manifests and digests."""
    return _call_rust('android.canonical_json', {'value': value})


def sha256_file(path: Path) -> tuple[str, int]:
    result = _call_rust('android.sha256_file', {'path': os.fspath(path)})
    return result['sha256'], result['size']


@dataclass
class Entry:
    path: str
    type: str
    mode: int
    target: str = ''
    source: Path | None = None
    size: int = 0
    sha256: str = ''

    def _to_rpc(self) -> dict:
        return {
            'path': self.path,
            'type': self.type,
            'mode': self.mode,
            'target': self.target,
            'source': os.fspath(self.source) if self.source is not None else None,
            'size': self.size,
            'sha256': self.sha256,
        }

    def manifest_row(self) -> dict:
        return _call_rust('android.manifest_rows', {'entries': [self._to_rpc()]})[0]


def normalize_path(path: str) -> str:
    """Archive path form: relative, '/'-separated, no '.', '..' or empty parts."""
    return _call_rust('android.normalize_path', {'path': path}, error_cls=TreeError)


class BlobStore:
    """Content-addressed copies of streamed file content (one per digest)."""

    def __init__(self, root: Path) -> None:
        self.root = root
        root.mkdir(parents=True, exist_ok=True)

    def put_stream(self, stream) -> tuple[Path, str, int]:
        digest = hashlib.sha256()
        size = 0
        with tempfile.NamedTemporaryFile(dir=self.root, delete=False) as handle:
            for chunk in iter(lambda: stream.read(_READ_CHUNK), b''):
                digest.update(chunk)
                size += len(chunk)
                handle.write(chunk)
        temporary = Path(handle.name)
        final = self.root / digest.hexdigest()
        if final.exists():
            temporary.unlink()
        else:
            os.replace(temporary, final)
        return final, digest.hexdigest(), size

    def put_bytes(self, data: bytes) -> tuple[Path, str, int]:
        final = self.root / hashlib.sha256(data).hexdigest()
        if not final.exists():
            with tempfile.NamedTemporaryFile(dir=self.root, delete=False) as handle:
                handle.write(data)
            os.replace(handle.name, final)
        return final, final.name, len(data)


class Tree:
    """Archive entries keyed by path. Parents are directory entries."""

    def __init__(self, blobs: BlobStore) -> None:
        self.blobs = blobs
        self.entries: dict[str, Entry] = {}

    def get(self, path: str) -> Entry | None:
        return self.entries.get(path)

    def resolve_parent(self, path: str) -> str:
        symlinks = {k: e.target for k, e in self.entries.items() if e.type == 'symlink'}
        return _call_rust(
            'android.resolve_parent', {'path': path, 'symlinks': symlinks}, error_cls=TreeError
        )

    def _ensure_parents(self, path: str) -> None:
        parent = PurePosixPath(path).parent
        missing = []
        while str(parent) not in ('.', ''):
            entry = self.entries.get(str(parent))
            if entry is not None:
                if entry.type != 'dir':
                    raise TreeError(f'{path}: parent {parent} is a {entry.type}')
                break
            missing.append(str(parent))
            parent = parent.parent
        for directory in reversed(missing):
            self.entries[directory] = Entry(directory, 'dir', 0o755)

    def _place(self, entry: Entry, *, replace: bool) -> None:
        existing = self.entries.get(entry.path)
        if existing is not None:
            if existing.type == 'dir' and entry.type == 'dir':
                existing.mode = entry.mode
                return
            if not replace:
                raise TreeError(f'{entry.path}: already present as {existing.type}')
            if existing.type == 'dir':
                self.remove(entry.path)
        self._ensure_parents(entry.path)
        self.entries[entry.path] = entry

    def add_dir(self, path: str, mode: int = 0o755, *, replace: bool = False) -> None:
        self._place(Entry(normalize_path(path), 'dir', mode), replace=replace)

    def add_file(self, path: str, mode: int, source: Path, *, sha256: str = '',
                 size: int = -1, replace: bool = False) -> None:
        if not sha256 or size < 0:
            sha256, size = sha256_file(source)
        self._place(Entry(normalize_path(path), 'file', mode, source=source,
                          size=size, sha256=sha256), replace=replace)

    def add_bytes(self, path: str, data: bytes, mode: int = 0o644, *,
                  replace: bool = False) -> None:
        source, digest, size = self.blobs.put_bytes(data)
        self.add_file(path, mode, source, sha256=digest, size=size, replace=replace)

    def add_symlink(self, path: str, target: str, *, replace: bool = False) -> None:
        if not target:
            raise TreeError(f'{path}: empty symlink target')
        self._place(Entry(normalize_path(path), 'symlink', 0o777, target=target), replace=replace)

    def add_hardlink(self, path: str, target: str, *, replace: bool = False) -> None:
        target = normalize_path(target)
        origin = self.entries.get(target)
        if origin is None or origin.type not in ('file', 'hardlink'):
            raise TreeError(f'{path}: hard link target {target} is not a regular file')
        if origin.type == 'hardlink':
            target = origin.target
            origin = self.entries[target]
        self._place(Entry(normalize_path(path), 'hardlink', origin.mode, target=target,
                          source=origin.source, size=origin.size, sha256=origin.sha256),
                    replace=replace)

    def remove(self, path: str) -> None:
        path = normalize_path(path)
        prefix = path + '/'
        for key in [key for key in self.entries if key == path or key.startswith(prefix)]:
            del self.entries[key]

    def ensure_dir(self, path: str, mode: int = 0o755) -> None:
        path = normalize_path(path)
        if path not in self.entries:
            self.add_dir(path, mode)

    def import_tar(self, archive: tarfile.TarFile, *, prefix: str = '',
                   follow_parent_links: bool = False, replace: bool = False,
                   skip=None) -> list[str]:
        imported: list[str] = []
        for member in archive:
            raw = member.name
            stripped = raw[2:] if raw.startswith('./') else raw
            if stripped.strip('/') in ('', '.'):
                continue
            name = normalize_path(f'{prefix}/{stripped}' if prefix else stripped)
            imported.append(name)
            if skip is not None and skip(name, member):
                continue
            if follow_parent_links:
                name = self.resolve_parent(name)
            mode = member.mode & 0o7777
            if member.isdir():
                existing = self.entries.get(name)
                if existing is not None and existing.type == 'symlink':
                    continue
                self.add_dir(name, mode, replace=replace)
            elif member.isfile():
                source, digest, size = self.blobs.put_stream(archive.extractfile(member))
                self.add_file(name, mode, source, sha256=digest, size=size, replace=replace)
            elif member.issym():
                self.add_symlink(name, member.linkname, replace=replace)
            elif member.islnk():
                link = member.linkname[2:] if member.linkname.startswith('./') else member.linkname
                target = normalize_path(f'{prefix}/{link}' if prefix else link)
                if follow_parent_links:
                    target = self.resolve_parent(target)
                self.add_hardlink(name, target, replace=replace)
            else:
                raise TreeError(f'{raw}: unsupported tar member type {member.type!r}')
        return imported

    def import_dir(self, root: Path, *, prefix: str, file_mode=None, skip=None) -> None:
        rows = _call_rust(
            'android.import_dir', {'root': os.fspath(root), 'prefix': prefix}, error_cls=TreeError
        )
        skipped_dirs: set[str] = set()
        for row in rows:
            rel = row['relative']
            if any(rel.startswith(d + '/') for d in skipped_dirs):
                continue
            if skip is not None and skip(rel):
                if row['type'] == 'dir':
                    skipped_dirs.add(rel)
                continue
            kind, path = row['type'], row['path']
            if kind == 'symlink':
                self.add_symlink(path, row['target'])
            elif kind == 'dir':
                self.add_dir(path, row['mode'])
            elif kind == 'hardlink' and row['target'] in self.entries:
                self.add_hardlink(path, row['target'])
            else:
                mode = file_mode(rel, row['raw_mode']) if file_mode is not None else row['mode']
                self.add_file(path, mode, Path(row['source']), sha256=row['sha256'], size=row['size'])

    def ordered(self) -> list[Entry]:
        rows = _call_rust(
            'android.order_tree_entries',
            {'entries': [entry._to_rpc() for entry in self.entries.values()]},
            error_cls=TreeError,
        )
        ordered: list[Entry] = []
        for row in rows:
            entry = self.entries[row['path']]
            entry.type, entry.target = row['type'], row['target']
            ordered.append(entry)
        return ordered


def manifest_rows(entries: list[Entry]) -> list[dict]:
    return _call_rust('android.manifest_rows', {'entries': [entry._to_rpc() for entry in entries]})


def version_for(label: str, body: dict) -> str:
    return _call_rust('android.version_for', {'label': label, 'body': body})


def write_tar_stream(sink, entries: list[Entry], manifest: bytes | None) -> int:
    """Write the deterministic pax tar; return the uncompressed byte count."""
    payload: dict = {'entries': [entry._to_rpc() for entry in entries]}
    if manifest is not None:
        payload['manifest_b64'] = base64.b64encode(manifest).decode('ascii')
    with tempfile.NamedTemporaryFile(delete=False) as handle:
        temp_path = Path(handle.name)
    try:
        payload['out_path'] = os.fspath(temp_path)
        result = _call_rust('android.write_pax_tar', payload, error_cls=TreeError)
        with open(temp_path, 'rb') as source:
            shutil.copyfileobj(source, sink, _READ_CHUNK)
        sink.flush()
        return result['tar_size']
    finally:
        if temp_path.exists():
            temp_path.unlink()


@dataclass
class ArchiveResult:
    kind: str
    version: str
    path: Path
    sha256: str
    size: int
    tar_size: int
    manifest: dict


def gzip_command() -> list[str]:
    gzip = shutil.which('gzip')
    if gzip is None:
        raise TreeError('the gzip executable is required (gzip -n -9)')
    return [gzip, '-n', '-9']


def write_archive(tree: Tree, *, kind: str, abi: str, label: str, inputs: dict,
                  out_dir: Path) -> ArchiveResult:
    """Write ``<kind>-<version>.tgz`` with its manifest first."""
    entries = tree.ordered()
    result = _call_rust(
        'android.write_archive',
        {
            'entries': [entry._to_rpc() for entry in entries],
            'kind': kind,
            'abi': abi,
            'label': label,
            'inputs': inputs,
            'out_dir': os.fspath(out_dir),
        },
        error_cls=TreeError,
    )
    return ArchiveResult(
        result['kind'],
        result['version'],
        Path(result['path']),
        result['sha256'],
        result['size'],
        result['tar_size'],
        result['manifest'],
    )

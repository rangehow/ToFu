"""Descriptor-pinned reads shared by publication and explicit file provenance."""

import codecs
from dataclasses import dataclass
import hashlib
import os
import stat

from lib.error_envelope._rust_bridge import call as _call


@dataclass(frozen=True)
class FileSnapshot:
    root: str
    path: str
    relative_path: str
    size: int
    sha256: str
    found_quotes: frozenset[str]
    content: bytes | None
    root_identity: tuple[int, int]


def _st(s):
    return [s.st_dev, s.st_ino, s.st_mode, s.st_size, s.st_mtime_ns, s.st_ctime_ns]


def read_project_snapshot(
    path, roots, *, check=None, include_bytes=False, fingerprint=True,
    quotes=(), expected_root_identity=None, utf8_text=False, allow_empty=False,
):
    if check is not None:
        check()
    res = _call('art_resolve_snapshot_path', {'path': path, 'roots': list(roots or [])}, sanitize=True)
    parts, root_depth = res['parts'], int(res['root_parts_len'])
    needles = {q: q.encode('utf-8') for q in quotes if q}
    overlap = max((len(n) - 1 for n in needles.values()), default=0)
    found, tail = set(), b''
    digest = hashlib.sha256() if fingerprint else None
    decoder = codecs.getincrementaldecoder('utf-8')() if utf8_text else None
    chunks = [] if include_bytes else None
    fds, edges = [os.open('/', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)], []
    try:
        for i, part in enumerate(parts):
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | (os.O_DIRECTORY if i < len(parts) - 1 else 0)
            child = os.open(part, flags, dir_fd=fds[-1])
            edges.append((fds[-1], part, child))
            fds.append(child)
            if len(fds) == root_depth and expected_root_identity is not None:
                rs = os.fstat(child)
                if (rs.st_dev, rs.st_ino) != tuple(expected_root_identity):
                    raise PermissionError('Verified project root changed')
        before = os.fstat(fds[-1])
        if not stat.S_ISREG(before.st_mode) or (before.st_size == 0 and not allow_empty):
            raise ValueError('Only nonempty regular files supported')
        size = 0
        while size <= before.st_size:
            if check is not None:
                check()
            chunk = os.read(fds[-1], min(65536, before.st_size + 1 - size))
            if not chunk:
                break
            if decoder is not None:
                decoder.decode(chunk)
                if b'\x00' in chunk:
                    raise ValueError('File sources require UTF-8 text without NUL bytes')
            if chunks is not None:
                chunks.append(chunk)
            if digest is not None:
                digest.update(chunk)
            if needles:
                window = tail + chunk
                found.update(q for q, n in needles.items() if n in window)
                tail = window[-overlap:] if overlap else b''
            size += len(chunk)
        if decoder is not None:
            decoder.decode(b'', final=True)
        edge_stats = [
            [[c.st_dev, c.st_ino, c.st_mode], [p.st_dev, p.st_ino, p.st_mode]]
            for parent, part, child in edges
            for c, p in ((os.stat(part, dir_fd=parent, follow_symlinks=False), os.fstat(child)),)
        ]
        _call('art_verify_snapshot_stats', {'size': size, 'before': _st(before), 'after': _st(os.fstat(fds[-1])), 'edges': edge_stats})
        if check is not None:
            check()
        rs = os.fstat(fds[root_depth - 1])
        return FileSnapshot(res['root'], res['candidate'], res['relative_path'], size,
                            digest.hexdigest() if digest else '', frozenset(found),
                            b''.join(chunks) if chunks is not None else None, (rs.st_dev, rs.st_ino))
    finally:
        for fd in reversed(fds):
            os.close(fd)

"""Build-bound SyncTeX normalization and forward location in PDF points.

The layout parser remains the shared geometric decoder. Published source labels
are logical manifest paths, so queries never depend on deleted staging paths
or mistake identically named package files for a user's source file.
"""
from __future__ import annotations

import gzip
import os
import tempfile
import zlib
from pathlib import Path

from lib.paper._rust_bridge import call as _rust_call
from .errors import BuildError


def _lines(stream):
    while True:
        line = stream.readline()
        if not line:return
        yield line


def normalize(source: Path, destination: Path, *, source_root: Path,
              source_files: tuple[dict, ...], working_directory: Path | None = None) -> None:
    known = {row['path'] for row in source_files}
    temporary = None
    try:
        descriptor, name = tempfile.mkstemp(prefix='.synctex-normalize-', dir=destination.parent)
        temporary = Path(name)
        with os.fdopen(descriptor, 'wb') as staged, gzip.open(source, 'rb') as incoming:
            with gzip.GzipFile(fileobj=staged, mode='wb', filename='', mtime=0) as outgoing:
                for raw in _lines(incoming):
                    if raw.startswith(b'Input:'):
                        _, tag, label = raw.decode('utf-8', errors='replace').rstrip('\r\n').split(':', 2)
                        path = Path(label)
                        if not path.is_absolute():
                            path = (working_directory or source_root) / path
                        try:
                            relative = path.resolve().relative_to(source_root.resolve()).as_posix()
                        except ValueError:
                            relative = ''
                        normalized = relative if relative in known else f'@toolchain/{tag}'
                        raw = f'Input:{tag}:{normalized}\n'.encode()
                    outgoing.write(raw)
            staged.flush()
            os.fsync(staged.fileno())
        os.replace(temporary, destination)
        temporary = None
    except (OSError, EOFError, ValueError, zlib.error) as exc:
        raise BuildError('synctex_invalid', 'Cannot decode build SyncTeX') from exc
    finally:
        if temporary is not None:temporary.unlink(missing_ok=True)


def locate(path: Path, *, build_id: str, file: str, line: int) -> dict:
    if not path.is_file():
        return _location_result(build_id, file, line)
    with path.open('rb') as stream:
        return locate_stream(stream, build_id=build_id, file=file, line=line)


def _location_result(build_id, file, line):
    from .contract import validate
    return validate({'build_id': build_id, 'file': file, 'line': line, 'page': None, 'rects': []}, 'PaperBuildLocationV1')


def _decoded_lines(source):
    """Read through gzip EOF/CRC without assembling another full text copy."""
    try:
        with gzip.GzipFile(fileobj=source, mode='rb') as stream:
            for raw in _lines(stream):yield raw.decode('utf-8', errors='replace')
    except (OSError, EOFError, zlib.error) as exc:
        raise BuildError('synctex_invalid', 'Cannot decode build SyncTeX') from exc


def locate_stream(source, *, build_id: str, file: str, line: int) -> dict:
    from .contract import validate
    raw = ''.join(_decoded_lines(source))
    result = _rust_call(
        'synctex_locate',
        {'raw': raw, 'build_id': build_id, 'file': file, 'line': int(line)},
    )
    return validate(result, 'PaperBuildLocationV1')


def inverse_stream(source, *, build_id: str, page: int, h: float, v: float) -> dict:
    """Map a PDF point (bp, origin top-left) back to its nearest source line."""
    from .contract import validate
    raw = ''.join(_decoded_lines(source))
    result = _rust_call(
        'synctex_inverse',
        {
            'raw': raw,
            'build_id': build_id,
            'page': int(page),
            'h': float(h),
            'v': float(v),
        },
    )
    return validate(result, 'PaperBuildInverseLocationV1')

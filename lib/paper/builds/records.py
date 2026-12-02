"""Freeze application-owned source records for the shared paper compiler — Rust-backed validation."""
from __future__ import annotations

import hashlib
from dataclasses import dataclass
from pathlib import Path

from lib.paper._rust_bridge import call as _rust_call

from .errors import BuildError, check_cancelled
from .sources import SourceSnapshot, manifest_digest


@dataclass(frozen=True)
class SourceRecords:
    files: tuple[tuple[str, bytes], ...]
    main_file: str

    @classmethod
    def from_text(cls, files: list[dict], *, main_file: str = 'main.tex') -> 'SourceRecords':
        encoded_rows = []
        for row in (files or ()):
            if not isinstance(row, dict):
                encoded_rows.append(None)
                continue
            path = row.get('path')
            content = row.get('content')
            encoded_rows.append({
                'path': path if isinstance(path, str) else None,
                'content': content if isinstance(content, str) else None,
            })
        res = _rust_call(
            'validate_source_records',
            {'files': encoded_rows, 'main_file': main_file},
        )
        records = tuple((path, content.encode('utf-8')) for path, content in res['files'])
        return cls(records, res['main_file'])

    @property
    def manifest(self) -> list[dict]:
        return [{'path': path, 'size_bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()}
                for path, data in self.files]

    def freeze(self, destination: Path, *, cancel=None) -> SourceSnapshot:
        check_cancelled(cancel)
        destination.mkdir(parents=True, exist_ok=False)
        for path, data in self.files:
            check_cancelled(cancel)
            output = destination / path
            output.parent.mkdir(parents=True, exist_ok=True)
            with output.open('xb') as stream:
                stream.write(data)
            output.chmod(0o444)
        rows = self.manifest
        return SourceSnapshot(destination, self.main_file, manifest_digest(rows),
                              tuple(rows), sum(row['size_bytes'] for row in rows))

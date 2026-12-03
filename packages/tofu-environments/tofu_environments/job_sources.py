"""Owned ZIP input boundary for batch providers; caller owns staging lifecycle."""
from __future__ import annotations
import hashlib
import os
from pathlib import Path
import tempfile
import zipfile
from .contracts import EnvironmentError, _rpc


def extract_job_source(actor, source, destination, *, byte_limit, file_limit, reserved=()):
    validated = _rpc('environments.job_source_validate_request', {
        'byte_limit': byte_limit, 'file_limit': file_limit,
        'project_root': os.path.abspath(actor.project_root) if actor.project_root else '',
        'source_uri': source['uri'], 'destination': os.path.abspath(str(destination)),
    })
    path, target, written = Path(validated['source_path']), Path(destination), []
    try:
        with path.open('rb') as original, tempfile.NamedTemporaryFile(dir=target, prefix='.source-snapshot-') as stream:
            if os.fstat(original.fileno()).st_size > byte_limit:
                raise EnvironmentError('source_limit', 'Archive exceeds source byte bound')
            digest, copied = hashlib.sha256(), 0
            for chunk in iter(lambda: original.read(1024 * 1024), b''):
                copied += len(chunk)
                if copied > byte_limit:
                    raise EnvironmentError('source_limit', 'Source grew beyond archive bound')
                digest.update(chunk)
                stream.write(chunk)
            stream.flush()
            if digest.hexdigest() != source['sha256']:
                raise EnvironmentError('source_changed', 'Source archive differs from its pinned hash')
            stream.seek(0)
            with zipfile.ZipFile(stream) as archive:
                entries = archive.infolist()
                plan = _rpc('environments.job_source_validate_entries', {
                    'entries': [{'filename': e.filename, 'is_dir': e.is_dir(), 'external_attr': e.external_attr,
                                 'flag_bits': e.flag_bits, 'file_size': e.file_size} for e in entries],
                    'byte_limit': byte_limit, 'file_limit': file_limit, 'reserved': list(reserved),
                })
                receipts, actual_total = [], 0
                for item in plan['files']:
                    entry = entries[item['index']]
                    output = target.joinpath(*item['parts'])
                    output.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                    if any(p.is_symlink() for p in [output, *output.parents] if p != target.parent):
                        raise EnvironmentError('source_path_invalid', 'Staging contains a symbolic link')
                    h, count = hashlib.sha256(), 0
                    with archive.open(entry) as incoming, output.open('xb') as outgoing:
                        written.append(output)
                        for chunk in iter(lambda: incoming.read(1024 * 1024), b''):
                            count += len(chunk)
                            actual_total += len(chunk)
                            if count > entry.file_size or actual_total > byte_limit:
                                raise EnvironmentError('source_limit', 'Actual expansion exceeds declared bounds')
                            h.update(chunk)
                            outgoing.write(chunk)
                        outgoing.flush()
                        os.fsync(outgoing.fileno())
                    if count != entry.file_size:
                        raise EnvironmentError('source_changed', 'Archive entry length mismatch')
                    output.chmod(item['chmod_mode'])
                    receipts.append({'path': item['name'], 'bytes': count, 'sha256': h.hexdigest()})
                return {'source_sha256': source['sha256'], 'files': receipts, 'total_bytes': actual_total}
    except Exception:
        for output in reversed(written):
            output.unlink(missing_ok=True)
        raise

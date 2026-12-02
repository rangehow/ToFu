"""Demand-owned artifact leases over anonymous temporary files."""
from __future__ import annotations

import asyncio
import base64
from contextlib import suppress
from dataclasses import dataclass, field
import hashlib
import hmac
import secrets
import tempfile
import time
from typing import BinaryIO

from .contract import ExportError, limit, _export_rpc
from .main_file import compiled_main_file


@dataclass
class _Entry:
    identity: dict
    expected_main: str | None = None
    token: str = field(default_factory=lambda: secrets.token_hex(32))
    files: dict[str, BinaryIO] = field(default_factory=dict)
    artifacts: list[dict] = field(default_factory=list)
    size: int = 0
    expires: float = 0
    manifest: dict | None = None
    task: asyncio.Task | None = None
    completion: asyncio.Future | None = None

    def close(self):
        for stream in self.files.values():
            with suppress(OSError):
                stream.close()


class ExportStore:
    def __init__(self, transport, *, clock=time.monotonic, cache_bytes=None,
                 compile_seconds=None, file_factory=tempfile.TemporaryFile):
        self.transport, self.clock, self.file_factory = transport, clock, file_factory
        self.compile_seconds = compile_seconds
        try:
            _export_rpc('overleaf_mcp.export_validate_config',
                        {'cache_bytes': cache_bytes, 'compile_seconds': compile_seconds})
        except ExportError:
            raise
        except (ValueError, TypeError) as exc:
            raise ExportError('export_configuration') from exc
        self.entries: dict[tuple, _Entry] = {}
        self.closed = False
        self.retirement: asyncio.Task | None = None

    @staticmethod
    def _lease_info(request, schema_name=None):
        try:
            info = _export_rpc('overleaf_mcp.export_lease_identity',
                               {'request': request, 'schema_name': schema_name})
        except ExportError:
            raise
        except (ValueError, TypeError, RecursionError) as exc:
            raise ExportError('export_contract') from exc
        return info['identity'], tuple(info['key'])

    def _prune(self):
        now = self.clock()
        for key, entry in list(self.entries.items()):
            if entry.manifest is not None and entry.expires <= now:
                entry.close()
                del self.entries[key]

    async def __aenter__(self):
        async def retire():
            while True:
                await asyncio.sleep(min(30, limit('mcp_export_lease_seconds')))
                self._prune()
        self.retirement = asyncio.create_task(retire(), name='paper-artifact-leases')
        return self

    async def __aexit__(self, *_args):
        await self.aclose()

    async def aclose(self):
        self.closed = True
        tasks = {entry.task for entry in self.entries.values() if entry.task is not None}
        if self.retirement is not None:
            tasks.add(self.retirement)
        tasks.discard(asyncio.current_task())
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        for entry in self.entries.values():
            entry.close()
        self.entries.clear()

    def _manifest(self, entry):
        return _export_rpc('overleaf_mcp.export_refresh_manifest',
                           {'manifest': entry.manifest, 'expires': entry.expires, 'now': self.clock()})

    async def build(self, request: dict) -> dict:
        identity, key = self._lease_info(request, 'PaperMcpBuildRequestV1')
        self._prune()
        if self.closed:
            raise ExportError('export_closed')
        previous = self.entries.get(key)
        if previous is not None:
            if previous.expected_main != request.get('main_file'):
                raise ExportError('export_request_mismatch')
            if previous.manifest is None:
                await asyncio.shield(previous.completion)
                if self.closed or self.entries.get(key) is not previous:
                    raise ExportError('export_lease_missing')
            return self._manifest(previous)
        completion = asyncio.get_running_loop().create_future()
        completion.add_done_callback(lambda done: None if done.cancelled() else done.exception())
        entry = _Entry(identity, expected_main=request.get('main_file'),
                       task=asyncio.current_task(), completion=completion)
        self.entries[key] = entry

        async def write_artifact(name, chunks):
            if self.closed:
                raise ExportError('export_closed')
            if name not in ('document.pdf', 'document.synctex.gz', 'build.log') or name in entry.files:
                raise ExportError('export_artifact')
            stream = self.file_factory(mode='w+b')
            entry.files[name] = stream
            digest, size = hashlib.sha256(), 0
            async for chunk in chunks:
                if self.closed:
                    raise ExportError('export_closed')
                if not isinstance(chunk, bytes) or len(chunk) > limit('transfer_chunk_bytes'):
                    raise ExportError('export_artifact_limit')
                stream.write(chunk)
                digest.update(chunk)
                size += len(chunk)
                entry.size += len(chunk)
            if not size:
                raise ExportError('export_artifact_empty')
            stream.flush()
            entry.artifacts.append({'name': name, 'size_bytes': size, 'sha256': digest.hexdigest()})

        try:
            async with asyncio.timeout(self.compile_seconds):
                build_id, status = await self.transport.compile(request['project_id'], write_artifact)
            if self.closed:
                raise ExportError('export_closed')
            main_file = None
            log = entry.files.get('build.log')
            if log is not None:
                log.seek(0)
                with suppress(ExportError):
                    main_file = compiled_main_file(log)
            lease_seconds = limit('mcp_export_lease_seconds')
            entry.manifest = _export_rpc('overleaf_mcp.export_build_manifest', {
                'identity': entry.identity, 'lease_token': entry.token, 'build_id': build_id,
                'status': status, 'files': list(entry.files), 'artifacts': entry.artifacts,
                'main_file': main_file, 'expected_main': entry.expected_main,
                'lease_seconds': lease_seconds,
            })
            entry.expires = self.clock() + lease_seconds
            entry.task = None
            completion.set_result(None)
            return self._manifest(entry)
        except BaseException as error:
            original_error = error
            if isinstance(error, OSError) and not isinstance(error, TimeoutError):
                error = ExportError('export_storage_unavailable')
                error.__cause__ = original_error
            if self.entries.get(key) is entry:
                self.entries.pop(key, None)
            entry.close()
            if not completion.done():
                if isinstance(error, asyncio.CancelledError):
                    completion.cancel()
                else:
                    completion.set_exception(error)
            if error is not original_error:
                raise error from original_error
            raise

    def _lookup(self, key, lease_token):
        self._prune()
        entry = self.entries.get(key)
        if (self.closed or entry is None or entry.manifest is None
                or not hmac.compare_digest(entry.token, lease_token)):
            raise ExportError('export_lease_missing')
        return entry

    def read(self, request: dict) -> dict:
        _, key = self._lease_info(request, 'PaperMcpReadRequestV1')
        entry = self._lookup(key, request['lease_token'])
        prepared = _export_rpc('overleaf_mcp.export_prepare_read',
                               {'request': request, 'artifacts': entry.artifacts})
        stream = entry.files[prepared['artifact']]
        stream.seek(prepared['offset'])
        chunk = stream.read(limit('transfer_chunk_bytes'))
        return _export_rpc('overleaf_mcp.export_build_chunk', {
            'identity': entry.identity, 'artifact': prepared['artifact'],
            'offset': prepared['offset'], 'data_b64': base64.b64encode(chunk).decode('ascii'),
            'chunk_len': len(chunk), 'size_bytes': prepared['size_bytes'],
        })

    def release(self, request: dict) -> dict:
        identity, key = self._lease_info(request, 'PaperMcpLeaseV1')
        try:
            entry = self._lookup(key, request['lease_token'])
        except ExportError:
            released = False
        else:
            self.entries.pop(key)
            entry.close()
            released = True
        return _export_rpc('overleaf_mcp.export_build_release',
                           {'identity': identity, 'released': released})

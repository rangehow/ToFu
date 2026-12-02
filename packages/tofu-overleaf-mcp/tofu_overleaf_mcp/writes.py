"""Acknowledged Git file writes for the pinned upstream MCP implementation."""
from __future__ import annotations

import asyncio
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import lru_cache
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import threading
import time
from typing import Any
import uuid

from git import Repo

from . import _ops_rust_bridge as _ops_bridge
from .git_push import push_commit


@lru_cache(maxsize=1)
def contract():
    return json.loads(Path(__file__).with_name('file_receipts.generated.json').read_text())


CONTROL = contract()['x-mcp-write-protocol']['control_field']
META = contract()['x-mcp-write-protocol']['metadata_key']


class WriteError(ValueError):
    pass


def _write_rpc(op: str, payload: dict[str, Any] | None = None) -> Any:
    try:
        return _ops_bridge.call(op, payload)
    except _ops_bridge.RustRpcError as exc:
        if exc.error_type == 'WriteError':
            raise WriteError(exc.message) from None
        raise


def definition(name):
    return _write_rpc('overleaf_mcp.writes_definition', {'name': name})


def _path(value):
    if not isinstance(value, str):
        raise WriteError('write_path_invalid')
    return _write_rpc('overleaf_mcp.writes_validate_path', {'value': value})


@dataclass
class _Write:
    project_id: str
    path: str
    action: str
    request_id: str
    owner_user_id: int | None
    deadline: float
    cancel: threading.Event = field(default_factory=threading.Event)
    proof: dict | None = None
    process_group_owned: bool = False

    def check(self):
        if self.cancel.is_set() or time.monotonic() >= self.deadline:
            raise WriteError('write_cancelled')


class WriteReceipts:
    def __init__(self, upstream, *, process_group_owned=False):
        if getattr(upstream, '_tofu_write_receipts', None) is not None:
            raise WriteError('write_adapter_already_installed')
        self.upstream = upstream
        self.process_group_owned = process_group_owned
        self.client = upstream.git_client
        self._retry = self.client._retry_push
        self._current = ContextVar('overleaf_write', default=None)
        self._active = None
        self.client._retry_push = self._push
        upstream._tofu_write_receipts = self

    def tools(self, tools):
        result = []
        for tool in tools:
            aug = _write_rpc('overleaf_mcp.writes_augment_tool', {
                'name': tool.name, 'input_schema': dict(tool.input_schema), 'meta': dict(tool.meta or {}),
            })
            if aug['augmented']:
                tool = tool.model_copy(update={
                    'input_schema': aug['input_schema'], 'output_schema': aug['output_schema'], 'meta': aug['meta'],
                })
            result.append(tool)
        return result

    def _prepare(self, state):
        state.check()
        project = self.upstream.get_project(state.project_id)
        with self.client._with_project_lock(state.project_id):
            with self.client.ensure_repo(project) as repo:
                branch = repo.head.reference
                tracking = branch.tracking_branch()
                if tracking is None or tracking.commit != branch.commit or repo.is_dirty(untracked_files=True):
                    raise WriteError('write_cache_unpublished')
                candidate = Path(repo.working_tree_dir)
                for part in PurePosixPath(state.path).parts:
                    candidate = candidate / part
                    if candidate.is_symlink():
                        raise WriteError('write_path_invalid')
                target = self.client.validate_path(Path(repo.working_tree_dir), state.path)
                if target.exists() and (not target.is_file() or target.stat().st_size >
                        contract()['x-resource-limits']['overleaf_file_bytes']):
                    raise WriteError('write_file_limit')

    def _push(self, _operation, _description):
        state = self._current.get()
        if state is None:
            raise WriteError('write_context_missing')
        state.check()
        with Repo(self.client._repo_path(state.project_id)) as repo:
            branch = repo.head.reference
            commit = branch.commit
            tracking = branch.tracking_branch()
            if tracking is None or len(commit.parents) != 1 or commit.parents[0] != tracking.commit:
                raise WriteError('write_cache_unpublished')
            source_hash = None
            if state.action != 'deleted':
                blob = commit.tree / state.path
                if blob.type != 'blob' or blob.mode == 0o120000 or blob.size > contract()['x-resource-limits']['overleaf_file_bytes']:
                    raise WriteError('write_file_limit')
                digest = hashlib.sha256()
                stream = blob.data_stream
                for _ in range((blob.size + 65535) // 65536):
                    state.check()
                    digest.update(stream.read(65536))
                source_hash = digest.hexdigest()
            entry = _write_rpc('overleaf_mcp.writes_build_change_entry', {
                'request_id': state.request_id, 'path': state.path,
                'commit_hexsha': commit.hexsha, 'action': state.action, 'source_hash': source_hash,
            })
            target = branch.path
            def push_exact_commit():
                state.check()
                push_commit(repo, commit.hexsha, target, state, limits=contract()['x-resource-limits'])
            result = self._retry(push_exact_commit, 'push')
            state.proof = {'file_receipts_version': 1, 'source': 'overleaf',
                'project_id': state.project_id, 'request_id': state.request_id,
                'owner_user_id': state.owner_user_id, 'source_revision': commit.hexsha,
                'file_changes': [entry]}
            return result

    async def invoke(self, name, arguments):
        if self._active is not None:
            raise WriteError('write_busy')
        try:
            validated = _write_rpc('overleaf_mcp.writes_validate_invoke', {
                'name': name, 'arguments': dict(arguments),
                'home_dir': str(Path.home()), 'cwd': os.getcwd(),
            })
        except WriteError:
            raise
        except (ValueError, TypeError, RecursionError) as exc:
            raise WriteError('git_arguments_invalid') from exc
        args, seconds = validated['args'], validated['seconds']
        state = _Write(validated['project_id'], validated['path'], validated['action'],
                       validated['request_id'] or uuid.uuid4().hex, validated['owner_user_id'],
                       time.monotonic() + seconds, process_group_owned=self.process_group_owned)

        async def run():
            token = self._current.set(state)
            try:
                await asyncio.to_thread(self._prepare, state)
                state.check()
                try:
                    output = await self.upstream._dispatch(name, args)
                except Exception:
                    if state.proof is None:
                        raise
                    output = 'File committed; supplementary result formatting failed.'
                if state.proof is None:
                    raise WriteError('write_push_unconfirmed')
                return _write_rpc('overleaf_mcp.writes_finalize_receipt',
                                  {'proof': state.proof, 'output': str(output)})
            finally:
                self._current.reset(token)

        pending = asyncio.create_task(run())
        self._active = pending
        def retired(done):
            self._active = None
            if not done.cancelled():
                done.exception()
        pending.add_done_callback(retired)
        try:
            return await asyncio.wait_for(asyncio.shield(pending), seconds)
        except (asyncio.CancelledError, TimeoutError):
            state.cancel.set()
            raise


def upstream_writes(upstream):
    """All transports sharing an upstream module share its one write admission."""
    return getattr(upstream, '_tofu_write_receipts', None) or WriteReceipts(upstream)

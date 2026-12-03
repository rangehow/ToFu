"""Outbound channel attachments (C10) — single-path Rust classification, validation & link parsing."""
from __future__ import annotations

import errno
import hashlib
import mimetypes
import os
import stat
from collections.abc import Callable
from pathlib import Path
from typing import Any
from urllib.parse import unquote

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import DX_ATTACHMENTS, ChannelError
from lib.log import get_logger

logger = get_logger(__name__)
TYPES: dict[str, list[str]] = DX_ATTACHMENTS['types']
SIZE_BELOW_BYTES: int = DX_ATTACHMENTS['sizeBelowBytes']
_WORKSPACE = "this conversation's workspace"


def limits_text() -> str:
    return _rust('channels.attachments.limits_text', {})['text']


def classify(name: str) -> tuple[str, str]:
    r = _rust('channels.attachments.classify', {'name': name})
    return r['kind'], r['mime']


def _record(name: str, data_size: int, sha256: str, source: dict[str, Any], *, carried: bool = True) -> dict[str, Any]:
    return _rust('channels.attachments.build_record', {
        'name': name, 'data_size': int(data_size), 'sha256': sha256, 'source': source,
        'carried': bool(carried), 'guessed_mime': mimetypes.guess_type(name)[0],
    })['record']


def degraded_note(record: dict[str, Any], platform: str) -> str:
    return _rust('channels.attachments.degraded_note', {'record': record, 'platform': platform})['note']


def _snapshot(path: str, roots: list[str], *, include_bytes: bool, where: str = _WORKSPACE):
    from lib.artifacts.file_snapshot import read_project_snapshot
    try:
        return read_project_snapshot(path, roots, include_bytes=include_bytes, fingerprint=True)
    except PermissionError as err:
        _rust('channels.attachments.snapshot_error', {'kind': 'permission', 'path': path, 'where': where, 'roots': roots})
        raise err
    except OSError as err:
        kind = 'os_symlink' if err.errno in (errno.ELOOP, errno.ENOTDIR) else 'os_not_found' if err.errno == errno.ENOENT else 'os_other'
        _rust('channels.attachments.snapshot_error', {'kind': kind, 'path': path, 'where': where, 'message': str(err.strerror or '')})
        raise err
    except ValueError as err:
        _rust('channels.attachments.snapshot_error', {'kind': 'value', 'path': path, 'where': where, 'message': str(err)})
        raise err


def _admit_path(path: str, roots: list[str], *, carried: bool = True, where: str = _WORKSPACE) -> dict[str, Any]:
    if carried:
        classify(os.path.basename(path))
        if '..' not in Path(path).parts and '\x00' not in path:
            cand = os.path.abspath(path if os.path.isabs(path) else os.path.join(roots[0], path))
            if os.path.realpath(cand) == cand and any(
                    os.path.commonpath([cand, os.path.abspath(r)]) == os.path.abspath(r) for r in roots):
                try:
                    size = os.lstat(cand).st_size
                except OSError:
                    size = 0
                _rust('channels.attachments.check_size', {'size': size, 'name': os.path.basename(path)})
    snap = _snapshot(path, roots, include_bytes=False, where=where)
    return _record(os.path.basename(snap.path), snap.size, snap.sha256,
                   {'path': snap.path, 'roots': list(roots)}, carried=carried)


def _admit_project_file(owner: int, project: str, path: str, *, carried: bool) -> dict[str, Any]:
    from lib.router.registered_projects import registered_project
    registered = registered_project(owner, project)
    if registered is None:
        raise ChannelError('attachment_project_unknown',
                           f'{project} is not one of the owner\'s registered projects; give the project root '
                           'exactly as get_router_projects lists it (project_path)')
    root = os.path.realpath(registered)
    if os.path.isabs(path):
        absolute = os.path.abspath(path)
        for spelling in (registered, os.path.normpath(os.path.expanduser(project))):
            if os.path.commonpath([absolute, spelling]) == spelling:
                path = os.path.join(root, os.path.relpath(absolute, spelling))
                break
    rec = _admit_path(path, [root], carried=carried, where=f'project {registered}')
    rec['source']['project'] = registered
    return rec


def _admit_worker_file(task: dict[str, Any], worker: str, path: str, *, carried: bool) -> dict[str, Any]:
    from lib.conversations.lead_attachments import AttachmentRefused, lead_worker_checkout
    try:
        root = lead_worker_checkout(task, worker)
    except AttachmentRefused as error:
        raise ChannelError('attachment_worker_unknown', str(error)) from error
    rec = _admit_path(path, [root], carried=carried, where=f'the checkout of Worker assignment {worker}')
    rec['source']['worker'] = worker
    return rec


def _refuse_secrets(record: dict[str, Any], owner: int) -> None:
    from lib.conversations.attachment_secrets import AttachmentSecretRefused, refuse_secrets
    try:
        refuse_secrets(record['name'], read_original(record, owner=owner))
    except AttachmentSecretRefused as refusal:
        raise ChannelError('attachment_secret', str(refusal)) from refusal


def _load_artifact(source: dict[str, Any], owner: int) -> tuple[bytes, str]:
    from lib.artifacts.core import ArtifactNotFoundError
    try:
        if source['store'] == 'file':
            from lib.artifacts.response_files import load_file
            data, info = load_file(source['artifact'], user_id=owner, conv_id=source['conversationId'])
            return data, str(info['filename'])
        from lib.response_assets import load_asset
        data, info = load_asset(source['artifact'], user_id=owner, conv_id=source['conversationId'])
        name = _rust('channels.attachments.image_filename', {
            'artifact': source['artifact'], 'mime': str(info.get('mime', '')),
        })['name']
        return data, name
    except ArtifactNotFoundError as error:
        raise ChannelError('attachment_not_found',
                           f'Artifact {source["artifact"]} is not a published artifact of this conversation') from error


def _slides_deck(task_id: str, owner: int, conversation_id: str) -> tuple[str, str]:
    from lib.production.jobs import read_manifest
    from lib.slides.engine import slides_root
    workdir = os.path.join(slides_root(), 'jobs', task_id)
    manifest = read_manifest(workdir) or {}
    if str(manifest.get('user_id') or '') != str(owner) or str(manifest.get('conv_id') or '') != conversation_id:
        raise ChannelError('attachment_not_found', f'Slide deck {task_id} is not a deck of this conversation')
    deck_dir = os.path.join(workdir, 'deck')
    try:
        with os.scandir(deck_dir) as entries:
            exports = [(e.stat(follow_symlinks=False).st_mtime_ns, e.path) for e in entries
                       if e.name.lower().endswith('.pptx') and e.is_file(follow_symlinks=False)]
    except OSError:
        exports = []
    if not exports:
        raise ChannelError('attachment_not_found', f'Slide deck {task_id} has no exported pptx yet')
    return max(exports)[1], deck_dir


def admit(reference: str, *, roots: list[str], owner: int, conversation_id: str, carried: bool = True) -> dict[str, Any]:
    if not isinstance(reference, str) or not reference.strip():
        raise ChannelError('invalid_attachments', 'Each attachment needs a non-empty path')
    parsed = _rust('channels.attachments.artifact_source', {'reference': reference.strip(), 'conversation_id': conversation_id})
    if parsed['source'] is not None:
        data, name = _load_artifact(parsed['source'], owner)
        return _record(name, len(data), hashlib.sha256(data).hexdigest(), parsed['source'], carried=carried)
    if parsed['slides_task_id'] is not None:
        path, deck_dir = _slides_deck(parsed['slides_task_id'], owner, conversation_id)
        return _admit_path(path, [deck_dir], carried=carried)
    if not roots:
        raise ChannelError('attachment_outside_workspace', 'This conversation has no workspace, so it has no files to attach')
    return _admit_path(reference, roots, carried=carried)


def _scope(task: dict[str, Any]) -> tuple[list[str], Callable[[str], str], set[str]]:
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots, route_project_tool_args
    from lib.tools.rich_response import task_roots
    try:
        roots = task_roots(task, (task.get('config') or {}).get('projectPath'))
        labels = {n: s['path'] for n, s in ((ensure_execution_roots(task) or {}).get('roots') or {}).items()}
    except Exception as error:
        logger.debug('[Channels] attachment roots unavailable: %s', type(error).__name__)
        return [], lambda value: value, set()

    def route(value: str) -> str:
        value = value.removeprefix('file://')
        routed = route_project_tool_args(task, 'read_files', {'path': value})['path']
        if routed != value:
            return routed
        label, colon, rest = value.partition(':')
        if colon and label and '/' not in label:
            for name, path in labels.items():
                if name.lower() == label.lower():
                    return os.path.join(path, rest.lstrip('/'))
        return value
    return roots, route, {name.lower() for name in labels}


def _dedup_add(records: list[dict[str, Any]], seen: set[tuple[str, str]], record: dict[str, Any]) -> None:
    src = record.get('source') or {}
    ident = (str(src.get('path') or src.get('artifact') or ''), record['sha256'])
    if ident not in seen:
        seen.add(ident)
        records.append(record)


def from_tool(task: dict[str, Any], owner: int, conversation_id: str, entries: Any, *,
              carried: bool = True, generic_file: bool = False) -> list[dict[str, Any]]:
    if entries is None:
        return []
    try:
        parsed = _rust('channels.attachments.validate_entries', {'entries': entries})['entries']
        roots, route, _ = _scope(task)
        records, seen = [], set()
        for entry in parsed:
            if entry['mode'] == 'project':
                rec = _admit_project_file(owner, entry['project'], entry['path'], carried=carried)
            elif entry['mode'] == 'worker':
                rec = _admit_worker_file(task, entry['worker'], entry['path'], carried=carried)
            else:
                ref = entry['path']
                rec = admit(route(ref) if isinstance(ref, str) else ref, roots=roots, owner=owner,
                            conversation_id=conversation_id, carried=carried)
            if generic_file:
                rec['kind'] = 'file'
            if carried or generic_file:
                _refuse_secrets(rec, owner)
            _dedup_add(records, seen, rec)
        return records
    except ChannelError as error:
        suffix = _rust('channels.attachments.error_suffix', {})['suffix']
        raise ChannelError(error.code, f'{error} {suffix}') from error


def linked_references(markdown: str) -> list[str]:
    return _rust('channels.attachments.linked_references', {'markdown': markdown or ''})['references']


def _workspace_file(path: str, roots: list[str]) -> bool:
    if not roots or '..' in Path(path).parts or '\x00' in path:
        return False
    cand = os.path.abspath(path if os.path.isabs(path) else os.path.join(roots[0], path))
    if not any(os.path.commonpath([cand, os.path.abspath(r)]) == os.path.abspath(r) for r in roots):
        return False
    try:
        return stat.S_ISREG(os.lstat(cand).st_mode)
    except OSError:
        return False


def for_final_answer(task: dict[str, Any], owner: int, conversation_id: str,
                     text: str, *, generic_file: bool = False) -> tuple[list[dict[str, Any]], list[str]]:
    references = linked_references(text)
    if not references:
        return [], []
    roots, route, labels = _scope(task)
    records, notes, seen = [], [], set()
    for reference in references:
        scheme = _rust('channels.attachments.scheme', {'reference': reference})['scheme']
        if scheme and scheme not in labels and scheme != 'file':
            continue
        for cand in ([reference] if unquote(reference) == reference else [reference, unquote(reference)]):
            parsed = _rust('channels.attachments.artifact_source', {'reference': cand, 'conversation_id': conversation_id})
            target = (cand if parsed['slides_task_id'] is not None
                      else route(cand) if parsed['source'] is None and _workspace_file(route(cand), roots) else None)
            if target is None:
                continue
            try:
                rec = admit(target, roots=roots, owner=owner, conversation_id=conversation_id, carried=not generic_file)
                if generic_file:
                    rec['kind'] = 'file'
                _refuse_secrets(rec, owner)
            except ChannelError as error:
                if error.code in ('attachment_type_unsupported', 'attachment_too_large', 'attachment_secret'):
                    notes.append(str(error))
                    break
                continue
            _dedup_add(records, seen, rec)
            break
    return records, notes


def identities(records: list[dict[str, Any]]) -> list[tuple[str, str]]:
    return [(p[0], p[1]) for p in _rust('channels.attachments.identities', {'records': records})['identities']]


def read_original(record: dict[str, Any], *, owner: int) -> bytes:
    source = record.get('source') or {}
    if 'artifact' in source:
        data, _ = _load_artifact(source, owner)
    elif 'path' in source:
        data = _snapshot(source['path'], list(source.get('roots') or []), include_bytes=True).content or b''
    else:
        raise ChannelError('attachment_unavailable', f'{record.get("name")} has no readable source')
    if hashlib.sha256(data).hexdigest() != record['sha256']:
        raise ChannelError('attachment_changed', f'{record["name"]} changed after it was queued; send it again')
    return data


__all__ = ['SIZE_BELOW_BYTES', 'TYPES', 'admit', 'classify', 'degraded_note', 'for_final_answer', 'from_tool',
           'identities', 'limits_text', 'linked_references', 'read_original']

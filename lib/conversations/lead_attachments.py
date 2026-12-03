"""Agent-authored message attachments: the one admission boundary."""
from __future__ import annotations

import errno
import mimetypes
import os
import tempfile
from typing import Any

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
_MEDIA_PREFIX = 'att_media_'
WORKER_PREFIX = 'worker:'


class AttachmentRefused(PermissionError):
    code = 'attachment_refused'
    execution_started = False
    recovery = ('Nothing was sent. Attach only files you can read: a path inside your workspace roots '
                '(a lead: also any registered project root, or worker:<assignment_id>/<path> in its own '
                'Worker\u2019s checkout), an att_media_<id> attachment of the owner, or an /api/images/ image '
                'shown as an image in this conversation (not merely a path in text), and never a file '
                'carrying a credential; then send again.')


def _record(ref: dict) -> dict:
    return _rb.invoke('domain_batch2_ops', 'format_attachment_record', ref_obj=ref)


def _roots(task: dict) -> tuple[list[str], dict[str, str]]:
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots
    from lib.tools.rich_response import task_roots
    try:
        roots = task_roots(task, (task.get('config') or {}).get('projectPath'))
        labels = {k.lower(): s['path'] for k, s in ((ensure_execution_roots(task) or {}).get('roots') or {}).items()}
    except PermissionError:
        return [], {}
    return [r for r in roots if isinstance(r, str) and os.path.isabs(r)], labels


def lead_scope(task: dict) -> dict | None:
    from lib.router.watchdog.binding import is_watchdog_scope
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    scope = coordinator_scope(task)
    return None if scope is None or is_watchdog_scope(scope) else scope


def lead_worker_checkout(task: dict, assignment_id: str) -> str:
    from pathlib import Path
    from lib.project_dispatch.repository import ProjectDispatchError, ProjectDispatchRepository
    scope = lead_scope(task)
    if scope is None:
        raise AttachmentRefused('Only a project lead attaches files of its Workers\u2019 checkouts')
    repo = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    try:
        row = repo.read(assignment_id)
    except ProjectDispatchError as error:
        raise AttachmentRefused(f'{assignment_id} is not an assignment of this lead\u2019s project') from error
    if row['request']['coordinatorId'] != scope['conversation_id']:
        raise AttachmentRefused(f'Assignment {assignment_id} belongs to another lead')
    ws = repo.get_workspace(str(Path(repo.project).expanduser().resolve()), repo.workspace_task_id(row), user_id=repo.owner)
    path = (ws or {}).get('workspace_path')
    if not path or ws.get('state') == 'discarded' or not os.path.isdir(path):
        raise AttachmentRefused(f'Assignment {assignment_id} has no registered checkout to read')
    return os.path.realpath(path)


def _registered_roots(task: dict) -> list[str]:
    scope = lead_scope(task)
    if scope is None:
        return []
    from lib.router.registered_projects import registered_project_roots
    return registered_project_roots(scope['user_id'])


def _route(task: dict, reference: str, labels: dict[str, str]) -> str:
    from lib.tasks_pkg.workspace_delivery import route_project_tool_args
    parsed = _rb.invoke('domain_batch2_ops', 'parse_attachment_reference', reference=reference, labels=labels)
    if parsed['kind'] == 'labeled_workspace':
        return os.path.join(parsed['root'], parsed['relative'])
    return route_project_tool_args(task, 'read_files', {'path': parsed['value']})['path']


def _read_workspace_file(task: dict, reference: str) -> tuple[bytes, str]:
    from lib.artifacts.file_snapshot import read_project_snapshot
    if reference.startswith(WORKER_PREFIX):
        parsed = _rb.invoke('domain_batch2_ops', 'parse_attachment_reference', reference=reference)
        roots, labels = [lead_worker_checkout(task, parsed['assignment_id'])], {}
        path = os.path.join(roots[0], parsed['relative'])
    else:
        roots, labels = _roots(task)
        roots = list(dict.fromkeys(roots + _registered_roots(task)))
        if not roots:
            raise AttachmentRefused(f'{reference}: this conversation has no readable workspace')
        path = _route(task, reference, labels)
    if not os.path.isabs(path):
        path = os.path.join(roots[0], path)
    real_roots, absolute = [os.path.realpath(r) for r in roots], os.path.abspath(path)
    for root, real in zip(roots, real_roots):
        spelled = os.path.abspath(root)
        if os.path.commonpath([absolute, spelled]) == spelled:
            path = os.path.join(real, os.path.relpath(absolute, spelled))
            break
    try:
        snap = read_project_snapshot(path, real_roots, include_bytes=True, fingerprint=False)
    except PermissionError as error:
        raise AttachmentRefused(f'{reference} is outside the files you can read ({", ".join(roots)})') from error
    except ValueError as error:
        raise AttachmentRefused(f'{reference}: {error}; attach a non-empty regular file by its path inside your workspace') from error
    except OSError as error:
        if error.errno in (errno.ELOOP, errno.ENOTDIR):
            raise AttachmentRefused(f'{reference} is, or passes through, a symbolic link; attach the real file') from error
        if error.errno == errno.ENOENT:
            raise AttachmentRefused(f'{reference} does not exist') from error
        raise AttachmentRefused(f'{reference} cannot be read ({error.strerror})') from error
    from lib.conversations.attachment_secrets import AttachmentSecretRefused, refuse_secrets
    try:
        refuse_secrets(snap.path, snap.content or b'')
    except AttachmentSecretRefused as refusal:
        raise AttachmentRefused(str(refusal)) from refusal
    return snap.content or b'', os.path.basename(snap.path)


def _owner_steered_images(task: dict) -> list:
    from lib.tasks_pkg.committed_steers import live_turn_steer_records
    from lib.turn_initiation import require_human_turn, steer_author_turn
    images: list = []
    for rec in [*(task.get('_userSteerInjects') or ()), *live_turn_steer_records(task)]:
        author = rec.get('author') if isinstance(rec, dict) else None
        if not isinstance(author, dict):
            continue
        try:
            require_human_turn(steer_author_turn(author))
        except ValueError:
            continue
        for preview in rec.get('previews') or ():
            if isinstance(preview, dict):
                images.extend(preview.get('images') or ())
    return images


def _conversation_images(task: dict) -> set[str]:
    from lib.attachments import canonical_image_ref
    raw_urls = _rb.invoke('domain_batch2_ops', 'collect_message_image_urls',
        messages=[m for m in (task.get('messages') or ()) if isinstance(m, dict)],
        steered_images=_owner_steered_images(task))
    return {c for u in raw_urls if (c := canonical_image_ref(u))}


def _read_conversation_image(task: dict, reference: str) -> tuple[bytes, str]:
    from lib.attachments import canonical_image_ref, resolve_attachment
    canonical = canonical_image_ref(reference)
    filename = canonical[len('/api/images/'):]
    if not filename or os.path.basename(filename) != filename or filename in ('.', '..'):
        raise AttachmentRefused(f'{reference} is not an uploaded image reference')
    if canonical not in _conversation_images(task):
        raise AttachmentRefused(f'{reference} is not an image shown in this conversation')
    resolved = resolve_attachment(canonical)
    if not resolved or not resolved.get('raw'):
        raise AttachmentRefused(f'{reference} is no longer stored')
    return resolved['raw'], filename


def _media_ref(reference: str, *, owner: int, retain: bool) -> dict:
    from lib.media_attachments import resolve_client_refs
    found = resolve_client_refs([{'attachmentId': reference[len(_MEDIA_PREFIX):]}], user_id=owner, retain=retain)
    if not found:
        raise AttachmentRefused(f'{reference} is not one of the owner\u2019s attachments')
    return found[0]


def _stage(task: dict, owner: int, references: list[str], scratch: str) -> list[tuple[str, str | None]]:
    from lib.attachments import canonical_image_ref
    staged = []
    for idx, item in enumerate(references):
        ref = item.strip()
        if ref.startswith(_MEDIA_PREFIX):
            _media_ref(ref, owner=owner, retain=False)
            staged.append((ref, None))
            continue
        data, name = _read_conversation_image(task, ref) if canonical_image_ref(ref) else _read_workspace_file(task, ref)
        if not data:
            raise AttachmentRefused(f'{name} is empty')
        path = os.path.join(scratch, str(idx))
        with open(path, 'wb') as stream:
            stream.write(data)
        staged.append((name, path))
    return staged


def admit(task: dict, owner: int, references: Any) -> list[dict]:
    if not references:
        return []
    if not isinstance(references, list) or not all(isinstance(i, str) and i.strip() for i in references):
        raise AttachmentRefused('attachments must be a list of non-empty file references')
    from lib.media_attachments import ingest_received_file
    sender, records = str(task.get('convId') or ''), {}
    with tempfile.TemporaryDirectory(prefix='tofu-lead-attachment-') as scratch:
        for name, path in _stage(task, owner, references, scratch):
            ref = (_media_ref(name, owner=owner, retain=True) if path is None
                   else ingest_received_file(path, name, mimetypes.guess_type(name)[0] or '', user_id=owner,
                                             origin={'origin': 'agent_message', 'senderConversation': sender}))
            rec = _record(ref)
            records.setdefault(rec['attachmentId'], rec)
    logger.info('[LeadAttachments] admitted %d attachment(s) conv=%s', len(records), sender)
    return list(records.values())


def turn_attachments(records: Any, *, owner: int) -> list[dict]:
    from lib.media_attachments import resolve_client_refs
    return resolve_client_refs(list(records or ()), user_id=owner, retain=True)


def model_blocks(records: Any, *, owner: int, query: str, model: str) -> list[dict]:
    if not records:
        return []
    from lib.media_attachments import project_for_model
    return project_for_model(list(records), user_id=owner, query=query, model=model)['blocks']


__all__ = ['AttachmentRefused', 'admit', 'model_blocks', 'turn_attachments']

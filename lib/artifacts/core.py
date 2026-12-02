"""Storage and lifecycle facade for renderable chat artifacts."""

from __future__ import annotations

import uuid

from lib.error_envelope._rust_bridge import call as _call, register_error_type
from lib.log import audit_log, get_logger
from lib.timeutil import now_ms

logger = get_logger(__name__)
_now_ms = now_ms

ALLOWED_FORMATS = ('markdown', 'html', 'svg', 'rich', 'file')
_PUBLIC_META_FIELDS = frozenset({
    'id', 'conv_id', 'task_id', 'msg_id', 'source', 'source_ref', 'format',
    'title', 'content_sha256', 'size_bytes', 'version', 'parent_id', 'pinned',
    'created_at', 'content',
})


class ArtifactNotFoundError(LookupError):
    """Raised by accessors when the requested id has no live row."""


class ArtifactSizeError(ValueError):
    """Raised when content exceeds the artifact hard limit."""


for _cls in (ArtifactNotFoundError, ArtifactSizeError):
    register_error_type(_cls.__name__, lambda _r, msg, c=_cls: c(msg))


def _storage(write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _audit(event: str, **kwargs) -> None:
    try:
        audit_log(event, **kwargs)
    except Exception as exc:
        logger.debug('[Artifacts] %s audit skipped: %s', event, exc)


def is_renderable_path(path: str) -> bool:
    return bool(_call('art_is_renderable_path', {'path': path or ''}))


def detect_format(path: str) -> str | None:
    return _call('art_detect_format', {'path': path or ''})


def _row_to_meta(row, with_content: bool = False) -> dict:
    res = _call('art_row_to_meta', {
        'row': dict(row) if row is not None else None, 'with_content': bool(with_content),
    }, sanitize=True)
    for err in res.get('decode_errors') or ():
        logger.debug('artifact metadata JSON decode failed: %s', err)
    return res['meta']


def _presentation_artifact(row):
    fmt = _call('art_presentation_format', {
        'source': row.get('source'), 'format': row.get('format'), 'meta': row.get('meta'),
    }, sanitize=True)
    return {**row, 'format': fmt} if fmt != row.get('format') else row


def public_meta(meta: dict) -> dict:
    if not meta:
        return {}
    has_content = 'content' in meta
    slim = {k: v for k, v in meta.items() if k != 'content'} if has_content else meta
    res = _call('art_public_meta', {'meta': slim, 'has_content': has_content}, sanitize=True)
    out = res['result']
    if res['keep_content']:
        out['content'] = meta['content']
    return out


def create_artifact(
    *, conv_id: str, content: str, format: str, source: str, source_ref: dict | None = None,
    task_id: str = '', msg_id: str = '', title: str = '', parent_id: str = '', meta: dict | None = None,
) -> dict:
    prep = _call('art_prepare_create', {
        'conv_id': conv_id, 'format': format, 'source': source,
        'content_is_str': isinstance(content, str), 'content_type_name': type(content).__name__,
        'source_ref_valid': source_ref is None or isinstance(source_ref, dict),
        'meta_valid': meta is None or isinstance(meta, dict), 'source_ref': source_ref or {},
        'meta': meta or {}, 'task_id': task_id or '', 'msg_id': msg_id or '',
        'title': title or '', 'parent_id': parent_id or '', 'created_at': _now_ms(),
    }, sanitize=True)
    size = len(content.encode('utf-8', errors='replace'))
    try:
        result = _storage(write=True).command(
            'artifact.create', {**prep['storage_params'], 'content': content}, prep['idempotency_key'])
    except Exception as exc:
        logger.error('[Artifacts] insert failed conv=%s producer=%s size=%d: %s', conv_id, source, size, exc, exc_info=True)
        raise
    artifact = _call('art_finalize_create', {
        'artifact': result['artifact'], 'created': bool(result['created']),
        'source': source, 'format': format, 'meta': meta or {},
    }, sanitize=True)
    if not result['created']:
        logger.info('[Artifacts] dedupe hit conv=%s existing=%s producer=%s size=%d', conv_id, artifact['id'][:8], source, size)
        return artifact
    logger.info('[Artifacts] created id=%s conv=%s producer=%s format=%s size=%d task=%s version=%d parent=%s',
                artifact['id'][:8], conv_id, source, format, size, task_id or '', artifact['version'],
                (artifact['parent_id'] or '')[:8] or 'none')
    _audit('artifact_create', artifact_id=artifact['id'], conv_id=conv_id,
           source=source, format=format, size_bytes=size, task_id=task_id, msg_id=msg_id)
    return artifact


def _check_response_owner(artifact, user_id=None):
    from quart import g, has_request_context
    if user_id is None and has_request_context():
        from lib.auth_mode import is_multi_user
        from lib.identity import principal_from_auth_context
        try:
            principal = getattr(g, 'principal_context', None) or principal_from_auth_context(
                getattr(g, 'auth_ctx', None), allow_personal_owner=not is_multi_user())
            user_id = principal.require_owner(context='artifact HTTP access')
        except (PermissionError, ValueError) as exc:
            raise ArtifactNotFoundError('Unavailable') from exc
    if user_id is not None:
        from lib.response_assets import owned_conversation
        try:
            owned_conversation(artifact['conv_id'], user_id)
        except PermissionError as exc:
            raise ArtifactNotFoundError('Unavailable') from exc


def _get_row(artifact_id: str, include_content: bool, user_id: int | None, response_asset_access: bool = True) -> dict:
    if not artifact_id:
        raise ArtifactNotFoundError('empty id')
    artifact = _storage().query('artifact.get', {'artifact_id': artifact_id, 'include_content': include_content})
    if artifact is None or (artifact.get('source') == 'response_asset' and not response_asset_access):
        raise ArtifactNotFoundError(artifact_id)
    _check_response_owner(artifact, user_id)
    return _presentation_artifact(artifact)


def get_artifact(artifact_id: str, *, response_asset_access: bool = False, file_access: bool = False, user_id: int | None = None) -> dict:
    artifact = _get_row(artifact_id, True, user_id, response_asset_access)
    return {**artifact, 'content': ''} if artifact.get('format') == 'file' and not file_access else artifact


def get_artifact_meta(artifact_id: str, *, user_id: int | None = None) -> dict:
    return _get_row(artifact_id, False, user_id)


def _visible_response_rows(rows):
    visible = []
    for row in rows:
        if row.get('source') == 'response_asset':
            continue
        try:
            _check_response_owner(row)
            visible.append(_presentation_artifact(row))
        except ArtifactNotFoundError:
            continue
    return visible


def _has_live_meta(artifact_id: str) -> bool:
    try:
        return bool(artifact_id and get_artifact_meta(artifact_id))
    except ArtifactNotFoundError:
        return False


def list_artifacts(conv_id: str, *, include_deleted: bool = False) -> list[dict]:
    if not conv_id:
        return []
    return _visible_response_rows(_storage().query('artifact.list', {'conv_id': conv_id, 'include_deleted': bool(include_deleted)}))


def delete_artifact(artifact_id: str) -> bool:
    if not _has_live_meta(artifact_id):
        return False
    result = _storage(write=True).command('artifact.delete', {'artifact_id': artifact_id, 'deleted_at': _now_ms()}, f'artifact.delete:{uuid.uuid4().hex}')
    if not result['deleted']:
        return False
    _audit('artifact_delete', artifact_id=artifact_id)
    return True


def list_versions(artifact_id: str) -> list[dict]:
    return [] if not artifact_id else _visible_response_rows(_storage().query('artifact.versions', {'artifact_id': artifact_id}))


def list_pinned_or_recent(*, limit: int = 50) -> list[dict]:
    clamped = int(_call('art_clamp_library_limit', {'limit': int(limit)}))
    return [] if clamped <= 0 else _visible_response_rows(_storage().query('artifact.library', {'limit': clamped}))


def set_pinned(artifact_id: str, pinned: bool) -> bool:
    if not _has_live_meta(artifact_id):
        return False
    result = _storage(write=True).command('artifact.pin', {'artifact_id': artifact_id, 'pinned': bool(pinned)}, f'artifact.pin:{uuid.uuid4().hex}')
    return bool(result['changed'])

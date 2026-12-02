"""Domain facade for the durable local knowledge corpus."""

from __future__ import annotations

import hashlib
import json
import os
import time
import uuid
from pathlib import Path

from lib.identity import require_user_id
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

from . import _rust_bridge
from .asset_spool import close_extracted_assets
from .assets import IMAGE_EXTENSIONS, proxy_text
from .chunking import chunk_document
from .file_durability import prepare_directory, sync_publication_directories
from .ingest import HtmlProjector, KnowledgeIngestError, detect_kind, extract
from .publication import KnowledgePublicationAttempt

logger = get_logger(__name__)

_SOURCE_ROOT_OVERRIDE: str | None = None  # tests only
_ASSET_ROOT_OVERRIDE: str | None = None  # tests only
_MAX_TERM_CHARS = 128


def _source_base() -> Path:
    return (Path(_SOURCE_ROOT_OVERRIDE) if _SOURCE_ROOT_OVERRIDE
            else Path(data_root()) / 'knowledge-files')


def _asset_base() -> Path:
    return (Path(_ASSET_ROOT_OVERRIDE) if _ASSET_ROOT_OVERRIDE
            else Path(data_root()) / 'knowledge-files')


def _source_root(user_id: int) -> Path:
    return _source_base() / str(require_user_id(user_id, context='knowledge source owner')) / 'sources'


def _asset_root(user_id: int) -> Path:
    return _asset_base() / str(require_user_id(user_id, context='knowledge asset owner')) / 'assets'


def _sync_publication_directories(*, user_id: int, source: bool, assets: bool) -> None:
    roots = []
    if source:
        roots.append((_source_root(user_id), _source_base().parent))
    if assets:
        roots.append((_asset_root(user_id), _asset_base().parent))
    sync_publication_directories(roots)


def _repository(user_id: int):
    from .repository import KnowledgeRepository
    return KnowledgeRepository(user_id)


def _mutation_command_id(
    operation: str, *, user_id: int, command_id: str | None,
) -> str:
    """Bind one storage receipt to one application-level mutation intent."""
    owner_user_id = require_user_id(user_id, context=f'{operation} owner')
    supplied = str(command_id or '').strip()
    return supplied or f'{operation}:{owner_user_id}:{uuid.uuid4().hex}'


def search_tokens(text: str, *, cap: int | None = None) -> list[str]:
    """Language-agnostic FTS tokens, including CJK bi/tri-grams."""
    return _rust_bridge.call('knowledge_search_tokens', {'text': text or '', 'cap': cap})


def _index_text(
    name: str, section: str, content: str, *, cap: int | None = None,
) -> str:
    return _rust_bridge.call('knowledge_index_text', {
        'name': name, 'section': section, 'content': content, 'cap': cap,
    })


def _row_to_document(row: dict) -> dict:
    return _rust_bridge.call('knowledge_row_to_document', {'row': row})


def _public_document(document: dict) -> dict:
    return _rust_bridge.call('knowledge_public_document', {'document': document})


def list_documents(*, user_id: int) -> list[dict]:
    return _rust_bridge.call(
        'knowledge_public_documents', {'documents': _repository(user_id).documents()})


def get_document_content(
    document_id: str, *, user_id: int, offset: int = 0, limit: int = 80,
) -> dict | None:
    """Expose the durable parsed evidence for an explicit user inspection."""
    page = _repository(user_id).document_content(
        str(document_id or ''), offset=max(0, int(offset)),
        limit=max(1, min(200, int(limit))))
    if page is None:
        return None
    page['document'] = _public_document(dict(page['document']))
    return page


def is_enabled(*, user_id: int) -> bool:
    return bool(_repository(user_id).settings().get('enabled'))


def set_enabled(
    enabled: bool, *, user_id: int, command_id: str | None = None,
) -> dict:
    _repository(user_id).patch_settings(
        enabled=bool(enabled),
        command_id=_mutation_command_id(
            'knowledge.settings.enabled', user_id=user_id, command_id=command_id))
    return get_status(user_id=user_id)


def visual_enrichment_enabled(*, user_id: int) -> bool:
    return bool(_repository(user_id).settings().get('visual_enrichment'))


def get_activity(*, user_id: int) -> dict:
    return _repository(user_id).enrichment_activity()


def set_visual_enrichment(
    enabled: bool, *, user_id: int, command_id: str | None = None,
) -> dict:
    _repository(user_id).patch_settings(
        visual_enrichment=bool(enabled),
        command_id=_mutation_command_id(
            'knowledge.settings.visual', user_id=user_id, command_id=command_id))
    if enabled:
        from .enrichment import start_visual_enrichment
        start_visual_enrichment(user_id=user_id)
    else:
        from .enrichment import stop_visual_enrichment
        stop_visual_enrichment(user_id=user_id)
    return get_status(user_id=user_id)


def tool_available(*, user_id: int) -> bool:
    """Cheap gate used while building every model tool schema."""
    try:
        return _repository(user_id).available()
    except Exception as exc:
        logger.debug('[Knowledge] availability gate failed closed: %s', exc)
        return False


def get_status(
    *, user_id: int, page: int = 1, page_size: int = 30, query: str = '',
    category: str = 'all', sort: str = 'updated_desc',
) -> dict:
    snapshot = _repository(user_id).catalog(
        page=page, page_size=page_size, query=query, category=category, sort=sort)
    snapshot['documents'] = _rust_bridge.call(
        'knowledge_rows_to_documents', {'rows': snapshot.get('documents') or []})
    return snapshot


def _safe_source_name(digest: str, kind: str, document_id: str) -> str:
    return _rust_bridge.call('knowledge_safe_source_name', {
        'digest': digest, 'kind': kind, 'document_id': document_id,
    })


def _merged_document_scope(existing_scope: str, requested_scope: str) -> str:
    return _rust_bridge.call('knowledge_merged_document_scope', {
        'existing_scope': existing_scope, 'requested_scope': requested_scope,
    })


def _reconcile_duplicate_scope(
    repository, row: dict, *, scope: str, operation: str,
    user_id: int, command_id: str | None,
) -> dict:
    existing_scope = str(row.get('scope') or 'library')
    desired_scope = _merged_document_scope(existing_scope, scope)
    if desired_scope != existing_scope:
        promoted = repository.patch_document(
            str(row['id']), updates={'scope': desired_scope},
            command_id=_mutation_command_id(
                operation, user_id=user_id, command_id=command_id))
        if promoted is not None:
            return promoted
    return row


def _duplicate_result(
    repository, row: dict, *, scope: str, operation: str,
    user_id: int, command_id: str | None,
) -> dict:
    row = _reconcile_duplicate_scope(
        repository, row, scope=scope, operation=operation,
        user_id=user_id, command_id=command_id)
    result = _row_to_document(row)
    result['duplicate'] = True
    return result


def _safe_stored_name(row: dict, *keys: str) -> str:
    for key in keys:
        name = str(row.get(key) or '')
        if name:
            return name if Path(name).name == name else ''
    return ''


def _unlink_safe_assets(user_id: int, items: list, *, reason: str) -> None:
    safe_names = _rust_bridge.call('knowledge_filter_safe_basenames', {'items': items})
    _unlink_files([_asset_root(user_id) / name for name in safe_names], reason=reason)


def _write_source(raw: bytes, stored_name: str, *, user_id: int) -> Path:
    source_root = _source_root(user_id)
    prepare_directory(source_root, anchor=_source_base().parent)
    return _write_candidate_file(raw, source_root / stored_name)


def _write_asset(raw: bytes, stored_name: str, *, user_id: int) -> Path:
    asset_root = _asset_root(user_id)
    prepare_directory(asset_root, anchor=_asset_base().parent)
    return _write_candidate_file(raw, asset_root / stored_name)


def _write_candidate_file(raw: bytes, final_path: Path) -> Path:
    """Own a temporary file until rename transfers its bytes to the final path."""
    temp_path = final_path.with_name(f'.{final_path.name}.{uuid.uuid4().hex}.tmp')
    try:
        with open(temp_path, 'wb') as handle:
            handle.write(raw)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temp_path, final_path)
    except BaseException as failure:
        _cleanup_candidate_files([temp_path], reason='temporary write rollback', failure=failure)
        raise
    return final_path


def _unlink_files(paths: list[Path], *, reason: str) -> None:
    for path in paths:
        try:
            path.unlink(missing_ok=True)
        except OSError as exc:
            logger.warning('[Knowledge] %s cleanup failed for %s: %s',
                           reason, path.name, exc)


def _rollback_publication_files(paths: list[Path], publication: KnowledgePublicationAttempt,
                                *, reason: str, failure: BaseException) -> None:
    if not publication.rollback_safe:
        failure.add_note(
            'Knowledge candidate files retained: storage publication outcome is unconfirmed')
        logger.warning('[Knowledge] %s outcome unconfirmed; retaining %d candidate files',
                       reason, len(paths))
        return
    _cleanup_candidate_files(paths, reason=reason, failure=failure)


def _cleanup_candidate_files(paths: list[Path], *, reason: str, failure: BaseException) -> None:
    """Attempt every unpublished file without replacing its owner's failure."""
    for path in paths:
        try:
            _unlink_files([path], reason=reason)
        except BaseException as cleanup:
            failure.add_note('Knowledge candidate cleanup also failed: ' + type(cleanup).__name__)


def _close_extracted_assets_after_failure(parsed: dict, failure: BaseException) -> None:
    try:
        close_extracted_assets(parsed)
    except BaseException as cleanup:
        failure.add_note(
            'Knowledge extracted asset cleanup also failed: ' + type(cleanup).__name__)


def _indexed_chunks(display_name: str, chunks: list[dict]) -> list[dict]:
    return _rust_bridge.call('knowledge_indexed_chunks', {
        'display_name': display_name, 'chunks': chunks,
    })


def _prepare_visual_index(
    display_name: str, parsed: dict, document_id: str, now: float, chunks: list[dict],
    *, user_id: int, scope: str = 'library',
) -> tuple[list[dict], list[dict], list[Path]]:
    """Write immutable assets and add one primary searchable proxy per asset."""
    rows: list[dict] = []
    paths: list[Path] = []
    try:
        enrich_visuals = (
            scope in {'library', 'shared'}
            and visual_enrichment_enabled(user_id=user_id))
        for ordinal, extracted in enumerate(parsed.get('assets') or []):
            raw = extracted.get('raw')
            if not isinstance(raw, (bytes, bytearray)) or not raw:
                continue
            asset_id = uuid.uuid4().hex
            meta = {k: v for k, v in extracted.items() if k != 'raw'}
            built = _rust_bridge.call('knowledge_build_visual_asset_row', {
                'document_id': document_id, 'asset_id': asset_id, 'ordinal': ordinal,
                'now': now, 'enrich_visuals': enrich_visuals, 'extracted': meta,
                'size_bytes': len(raw),
                'computed_sha256': '' if extracted.get('sha256') else hashlib.sha256(raw).hexdigest(),
            }, sanitize=True, nonjson_as_null=True)
            paths.append(_write_asset(bytes(raw), built['stored_name'], user_id=user_id))
            rows.append(built['row'])
            chunks.append({
                'ordinal': len(chunks),
                'section': built['section'],
                'location': built['location'],
                'content': proxy_text(display_name, extracted),
                'assets': [{'id': asset_id, 'relation': 'primary'}],
            })
        result = chunks, rows, paths
    except BaseException as failure:
        _cleanup_candidate_files(paths, reason='visual index rollback', failure=failure)
        _close_extracted_assets_after_failure(parsed, failure)
        raise
    try:
        close_extracted_assets(parsed)
    except BaseException as failure:
        _cleanup_candidate_files(paths, reason='visual close rollback', failure=failure)
        raise
    return result


def _reserve_pdf_pipeline(raw: bytes, display_name: str):
    """Reserve classic capacity only for a parser-authoritative PDF source."""
    if not (raw.startswith(b'%PDF-') or str(display_name or '').lower().endswith('.pdf')):
        return None
    if detect_kind(raw, display_name) != '.pdf':
        return None
    from lib.pdf_parser.admission import CLASSIC_PDF_ADMISSION
    return CLASSIC_PDF_ADMISSION.reserve()


def _prepare_document_publication(
    raw: bytes, display_name: str, document_id: str,
    *, user_id: int, scope: str, pdf_already_admitted: bool,
    html_projector: HtmlProjector | None, defer_image_ocr: bool,
    previous: dict | None, digest: str = '',
):
    """Prepare a complete create/replace candidate and its rollback owner."""
    publication = KnowledgePublicationAttempt()
    options = {'html_projector': html_projector} if html_projector is not None else {}
    if pdf_already_admitted:
        options['_pdf_already_admitted'] = True
    if defer_image_ocr and previous is None:
        options['_defer_image_ocr'] = True
    parsed = extract(raw, display_name, **options)
    try:
        chunks = chunk_document(parsed['text']) if parsed['text'].strip() else []
        now = time.time()
    except BaseException as failure:
        _close_extracted_assets_after_failure(parsed, failure)
        raise
    chunks, assets, asset_paths = _prepare_visual_index(
        display_name, parsed, document_id, now, chunks, user_id=user_id, scope=scope)
    final_path = None
    try:
        if not chunks:
            raise KnowledgeIngestError('The document produced no searchable evidence')
        warnings = list(parsed.get('warnings') or [])
        indexed_chunks = _indexed_chunks(display_name, chunks)
        if previous is None:
            stored_name = _safe_source_name(digest, parsed['kind'], document_id)
            final_path = _write_source(raw, stored_name, user_id=user_id)
        shared_fields = {
            'kind': parsed['kind'], 'method': parsed['method'],
            'warnings_json': json.dumps(warnings, ensure_ascii=False),
            'text_chars': len(parsed['text']), 'chunk_count': len(chunks),
            'pages': int(parsed.get('pages') or 0), 'updated_at': now,
            'chunks': indexed_chunks, 'assets': assets,
        }
        if previous is not None:
            document = {**previous, **shared_fields}
        else:
            document = {
                'id': document_id, 'sha256': digest, 'name': display_name,
                'stored_name': stored_name, 'size_bytes': len(raw), 'scope': scope,
                **shared_fields,
                'media_metadata_json': json.dumps(
                    {'media_kind': 'document', 'status': 'ready'}, separators=(',', ':')),
                'created_at': now,
            }
        _sync_publication_directories(
            user_id=user_id, source=previous is None, assets=bool(asset_paths))
        return parsed, document, assets, asset_paths, final_path, publication
    except BaseException as failure:
        candidates = [final_path, *asset_paths] if final_path is not None else asset_paths
        _rollback_publication_files(
            candidates, publication,
            reason='reindex rollback' if previous is not None else 'failed index',
            failure=failure)
        raise


def _enrich_published_visuals(*, user_id: int, scope: str, assets: list[dict]) -> None:
    if (scope in {'library', 'shared'} and assets
            and visual_enrichment_enabled(user_id=user_id)):
        from .enrichment import start_visual_enrichment
        start_visual_enrichment(user_id=user_id)


def _index_new_document(
    raw: bytes, display_name: str, digest: str,
    *, user_id: int, command_id: str | None, scope: str, repository,
    pdf_already_admitted: bool, html_projector: HtmlProjector | None = None,
    defer_image_ocr: bool = False,
) -> dict:
    """Parse and atomically persist one digest-miss under caller admission."""
    document_id = uuid.uuid4().hex
    parsed, document, assets, asset_paths, final_path, publication = (
        _prepare_document_publication(
            raw, display_name, document_id, user_id=user_id, scope=scope,
            pdf_already_admitted=pdf_already_admitted, html_projector=html_projector,
            defer_image_ocr=defer_image_ocr, previous=None, digest=digest))
    try:
        row, inserted = repository.create_document(
            document,
            command_id=_mutation_command_id(
                'knowledge.document.create', user_id=user_id, command_id=command_id),
            publication=publication)
    except BaseException as failure:
        candidates = [final_path, *asset_paths] if final_path is not None else asset_paths
        _rollback_publication_files(
            candidates, publication, reason='failed index', failure=failure)
        raise

    if not inserted:
        try:
            final_path.unlink(missing_ok=True)
        except OSError as cleanup_exc:
            logger.warning(
                '[Knowledge] failed to clean duplicate source candidate: %s', cleanup_exc)
        _unlink_files(asset_paths, reason='duplicate candidate')
        return _duplicate_result(
            repository, row, scope=scope, operation='knowledge.document.share.race',
            user_id=user_id, command_id=command_id)

    result = _row_to_document(row)
    result['asset_count'] = len(assets)
    result['duplicate'] = False
    logger.info(
        '[Knowledge] indexed %s: %d chars, %d chunks via %s',
        display_name, result['text_chars'], result['chunk_count'], result['method'])
    if defer_image_ocr and parsed['kind'] in IMAGE_EXTENSIONS:
        from .image_ocr_jobs import schedule_attachment_image_ocr
        for asset in assets:
            try:
                if not schedule_attachment_image_ocr(
                        user_id=user_id, asset_id=str(asset['id'])):
                    logger.info('[Knowledge] OCR for %s not scheduled: owner stopping '
                                'or job already running', display_name)
            except Exception as exc:
                logger.warning('[Knowledge] OCR for %s did not start: %s',
                               display_name, exc)
    _enrich_published_visuals(user_id=user_id, scope=scope, assets=assets)
    return result


def add_document(
    raw: bytes, filename: str, *, user_id: int, command_id: str | None = None,
    scope: str = 'library', html_projector: HtmlProjector | None = None,
    defer_image_ocr: bool = False,
) -> dict:
    """Parse, chunk, persist and atomically index one uploaded document."""
    if not raw:
        raise KnowledgeIngestError('Empty file')
    sanitized = _rust_bridge.call('knowledge_sanitize_display_name', {
        'filename': filename or 'document', 'default_name': 'document',
        'scope': scope, 'allowed_scopes': ['draft', 'library', 'attachment'],
        'scope_error': 'scope must be draft, library, or attachment',
    })
    display_name = sanitized['display_name']
    digest = hashlib.sha256(raw).hexdigest()

    repository = _repository(user_id)
    existing = repository.document_by_digest(digest)
    if existing:
        return _duplicate_result(
            repository, existing, scope=scope, operation='knowledge.document.share',
            user_id=user_id, command_id=command_id)

    pdf_lease = _reserve_pdf_pipeline(raw, display_name)
    try:
        return _index_new_document(
            raw, display_name, digest, user_id=user_id, command_id=command_id,
            scope=scope, repository=repository, pdf_already_admitted=pdf_lease is not None,
            html_projector=html_projector, defer_image_ocr=defer_image_ocr)
    finally:
        if pdf_lease is not None:
            pdf_lease.release()


def _replace_document_index(
    raw: bytes, display_name: str, document_id: str, row: dict,
    *, user_id: int, command_id: str | None, repository,
    pdf_already_admitted: bool, html_projector: HtmlProjector | None = None,
) -> dict | None:
    """Build and atomically publish one replacement parser projection."""
    scope = str(row.get('scope') or 'library')
    _, replacement, assets, asset_paths, _, publication = _prepare_document_publication(
        raw, display_name, document_id, user_id=user_id, scope=scope,
        pdf_already_admitted=pdf_already_admitted, html_projector=html_projector,
        defer_image_ocr=False, previous=row, digest=str(row.get('sha256') or ''))
    try:
        updated = repository.replace_document(
            replacement,
            command_id=_mutation_command_id(
                'knowledge.document.replace', user_id=user_id, command_id=command_id),
            publication=publication)
    except BaseException as failure:
        _rollback_publication_files(
            asset_paths, publication, reason='reindex rollback', failure=failure)
        raise
    if updated is None:
        _unlink_files(asset_paths, reason='vanished reindex candidate')
        return None
    _unlink_safe_assets(user_id, updated.get('_replaced_asset_names') or [], reason='replaced asset')
    result = _row_to_document(updated)
    result['asset_count'] = len(assets)
    logger.info(
        '[Knowledge] reindexed %s: %d chars, %d chunks via %s',
        result['name'], result['text_chars'], result['chunk_count'], result['method'])
    _enrich_published_visuals(user_id=user_id, scope=row.get('scope'), assets=assets)
    return result


def reindex_document(
    document_id: str, *, user_id: int, command_id: str | None = None,
    html_projector: HtmlProjector | None = None,
) -> dict | None:
    """Re-run the current parser over an immutable stored source."""
    repository = _repository(user_id)
    row = repository.document(document_id)
    if row is None:
        return None
    stored_name = _safe_stored_name(row, 'stored_name')
    if not stored_name:
        raise KnowledgeIngestError('Stored source path is invalid')
    try:
        raw = (_source_root(user_id) / stored_name).read_bytes()
    except FileNotFoundError as exc:
        raise KnowledgeIngestError('Original source file is missing') from exc
    except OSError as exc:
        raise KnowledgeIngestError(f'Original source could not be read: {exc}') from exc

    display_name = str(row.get('name') or 'document')
    pdf_lease = _reserve_pdf_pipeline(raw, display_name)
    try:
        return _replace_document_index(
            raw, display_name, document_id, row, user_id=user_id,
            command_id=command_id, repository=repository,
            pdf_already_admitted=pdf_lease is not None, html_projector=html_projector)
    finally:
        if pdf_lease is not None:
            pdf_lease.release()


def get_document_metadata(document_id: str, *, user_id: int) -> dict | None:
    """Read bounded metadata for any explicit library or attachment source."""
    row = _repository(user_id).document_metadata(str(document_id or ''))
    return _row_to_document(row) if row is not None else None


def list_document_assets(
    document_id: str, *, user_id: int, offset: int = 0, limit: int = 80,
) -> list[dict] | None:
    rows = _repository(user_id).document_assets(
        str(document_id or ''), offset=max(0, int(offset)),
        limit=max(1, min(200, int(limit))))
    if rows is None:
        return None
    return _rust_bridge.call('knowledge_decode_document_assets', {'rows': rows})


def search_document_candidates(
    document_id: str, query: str, *, user_id: int, limit: int = 12,
) -> list[dict]:
    """Retrieve bounded evidence inside one explicitly referenced source."""
    tokens = search_tokens(str(query or ''), cap=32)
    if not tokens:
        return []
    return _repository(user_id).search_candidates(
        tokens, limit=max(1, min(40, int(limit))), document_id=str(document_id or ''))


def read_source_path(document_id: str, *, user_id: int) -> Path | None:
    """Resolve one owner's immutable original without exposing its filename."""
    row = _repository(user_id).document_metadata(str(document_id or ''))
    stored_name = _safe_stored_name(row, 'stored_name') if row is not None else ''
    path = _source_root(user_id) / stored_name if stored_name else None
    return path if path is not None and path.is_file() else None


def patch_media_metadata(
    document_id: str, updates: dict, *, user_id: int, command_id: str | None = None,
) -> dict | None:
    """Merge bounded processing metadata while preserving indexed evidence."""
    repository = _repository(user_id)
    row = repository.document_metadata(str(document_id or ''))
    if row is None:
        return None
    encoded = _rust_bridge.call('knowledge_patch_media_metadata', {
        'current_json': row.get('media_metadata_json') or '{}',
        'updates': dict(updates or {}),
    })
    updated = repository.patch_document(
        str(document_id or ''), updates={'media_metadata_json': encoded},
        command_id=_mutation_command_id(
            'knowledge.document.media.patch', user_id=user_id, command_id=command_id))
    return _row_to_document(updated) if updated is not None else None


def set_document_scope(
    document_id: str, scope: str, *, user_id: int, command_id: str | None = None,
) -> dict | None:
    if scope not in {'draft', 'library', 'attachment', 'shared'}:
        raise ValueError('invalid document scope')
    updated = _repository(user_id).patch_document(
        str(document_id or ''), updates={'scope': scope},
        command_id=_mutation_command_id(
            'knowledge.document.scope', user_id=user_id, command_id=command_id))
    return _row_to_document(updated) if updated is not None else None


def create_media_source(
    source_path: str | os.PathLike[str], filename: str, *, user_id: int,
    media_metadata: dict, command_id: str | None = None, scope: str = 'attachment',
) -> dict:
    """Copy a large local source once and create an attachment-scoped record."""
    source = Path(source_path)
    sanitized = _rust_bridge.call('knowledge_sanitize_display_name', {
        'filename': filename or 'media', 'default_name': 'media',
        'scope': scope, 'allowed_scopes': ['draft', 'attachment'],
        'scope_error': 'media source scope must be draft or attachment',
        'extract_media_kind': True,
    })
    if not source.is_file():
        raise KnowledgeIngestError('Uploaded source file is missing')
    display_name, kind = sanitized['display_name'], sanitized['kind']

    owner_user_id = require_user_id(user_id, context='media source owner')
    target_root = _source_root(owner_user_id)
    prepare_directory(target_root, anchor=_source_base().parent)
    document_id = uuid.uuid4().hex
    temporary = target_root / f'.{document_id}.{uuid.uuid4().hex}.tmp'
    digest_builder = hashlib.sha256()
    size_bytes = 0
    operation_failure: BaseException | None = None
    try:
        with open(source, 'rb') as input_handle, open(temporary, 'wb') as output_handle:
            while block := input_handle.read(1024 * 1024):
                digest_builder.update(block)
                size_bytes += len(block)
                output_handle.write(block)
            output_handle.flush()
            os.fsync(output_handle.fileno())
        if size_bytes <= 0:
            raise KnowledgeIngestError('Empty file')
        digest = digest_builder.hexdigest()
        repository = _repository(owner_user_id)
        existing = repository.document_by_digest(digest)
        if existing is not None:
            return _duplicate_result(
                repository, existing, scope=scope,
                operation='knowledge.document.media.share',
                user_id=owner_user_id, command_id=command_id)

        stored_name = _safe_source_name(digest, kind, document_id)
        final_path = target_root / stored_name
        publication = KnowledgePublicationAttempt()
        try:
            os.replace(temporary, final_path)
            temporary = None
            now = time.time()
            metadata = dict(media_metadata or {})
            metadata.setdefault('status', 'processing')
            document = {
                'id': document_id, 'sha256': digest, 'name': display_name,
                'stored_name': stored_name, 'kind': kind, 'size_bytes': size_bytes,
                'method': 'media_pipeline', 'warnings_json': '[]',
                'text_chars': 0, 'chunk_count': 0, 'pages': 0, 'scope': scope,
                'media_metadata_json': json.dumps(
                    metadata, ensure_ascii=False, separators=(',', ':')),
                'created_at': now, 'updated_at': now, 'chunks': [], 'assets': [],
            }
            _sync_publication_directories(user_id=owner_user_id, source=True, assets=False)
            row, inserted = repository.create_document(
                document,
                command_id=_mutation_command_id(
                    'knowledge.document.media.create', user_id=owner_user_id,
                    command_id=command_id),
                publication=publication)
        except BaseException as failure:
            _rollback_publication_files(
                [final_path], publication, reason='media source rollback', failure=failure)
            raise
        if not inserted:
            final_path.unlink(missing_ok=True)
            row = _reconcile_duplicate_scope(
                repository, row, scope=scope,
                operation='knowledge.document.media.share.race',
                user_id=owner_user_id, command_id=command_id)
        result = _row_to_document(row)
        result['duplicate'] = not inserted
        return result
    except BaseException as failure:
        operation_failure = failure
        raise
    finally:
        if temporary is not None:
            if operation_failure is None:
                temporary.unlink(missing_ok=True)
            else:
                _cleanup_candidate_files(
                    [temporary], reason='media temporary rollback', failure=operation_failure)


def replace_media_evidence(
    document_id: str, *, chunks: list[dict], assets: list[dict],
    media_metadata: dict, user_id: int, command_id: str | None = None,
) -> dict | None:
    """Atomically replace derived evidence while preserving the original."""
    repository = _repository(user_id)
    current = repository.document(str(document_id or ''))
    if current is None:
        return None
    now = time.time()
    rows = _rust_bridge.call('knowledge_plan_media_assets', {
        'scope': str(current.get('scope') or 'library'),
        'document_id': document_id, 'now': now,
        'assets': [
            {'asset_id': uuid.uuid4().hex, **{k: v for k, v in c.items() if k != 'raw'}}
            for c in assets
        ],
    }, sanitize=True, nonjson_as_null=True)
    written_paths: list[Path] = []
    publication = KnowledgePublicationAttempt()
    try:
        for ordinal, (candidate, row) in enumerate(zip(assets, rows)):
            raw = candidate.get('raw')
            if raw is None and candidate.get('path'):
                raw = Path(str(candidate['path'])).read_bytes()
            if not isinstance(raw, (bytes, bytearray)) or not raw:
                raise ValueError(f'media asset {ordinal} has no bytes')
            raw_bytes = bytes(raw)
            written_paths.append(_write_asset(raw_bytes, row['stored_name'], user_id=user_id))
            row['sha256'] = hashlib.sha256(raw_bytes).hexdigest()
            row['size_bytes'] = len(raw_bytes)

        finalized = _rust_bridge.call('knowledge_finalize_media_evidence', {
            'display_name': str(current.get('name') or 'media'),
            'asset_ids': [row['id'] for row in rows],
            'chunks': chunks,
            'media_metadata': dict(media_metadata or {}),
        })
        indexed_chunks = finalized['indexed_chunks']
        replacement = {
            **current,
            'method': 'media_pipeline',
            'warnings_json': json.dumps(finalized['warnings'], ensure_ascii=False),
            'text_chars': finalized['text_chars'],
            'chunk_count': len(indexed_chunks),
            'media_metadata_json': json.dumps(
                finalized['final_media_metadata'], ensure_ascii=False, separators=(',', ':')),
            'updated_at': now, 'chunks': indexed_chunks, 'assets': rows,
        }
        _sync_publication_directories(user_id=user_id, source=False, assets=bool(written_paths))
        updated = repository.replace_document(
            replacement,
            command_id=_mutation_command_id(
                'knowledge.document.media.replace', user_id=user_id, command_id=command_id),
            publication=publication)
    except BaseException as failure:
        _rollback_publication_files(
            written_paths, publication, reason='media evidence rollback', failure=failure)
        raise
    if updated is None:
        _unlink_files(written_paths, reason='vanished media evidence')
        return None
    _unlink_safe_assets(
        user_id, updated.get('_replaced_asset_names') or [], reason='replaced media evidence')
    return _row_to_document(updated)


def delete_document(
    document_id: str, *, user_id: int, command_id: str | None = None,
) -> bool:
    deleted = _repository(user_id).delete_document(
        document_id,
        command_id=_mutation_command_id(
            'knowledge.document.delete', user_id=user_id, command_id=command_id))
    if deleted is None:
        return False
    stored_name = _safe_stored_name(deleted, 'source', 'stored_name')
    try:
        if stored_name:
            (_source_root(user_id) / stored_name).unlink(missing_ok=True)
    except OSError as exc:
        logger.warning('[Knowledge] source cleanup failed for %s: %s', stored_name, exc)
    _unlink_safe_assets(user_id, deleted.get('assets') or [], reason='deleted asset')
    return True


def remove_library_document(
    document_id: str, *, user_id: int, command_id: str | None = None,
) -> bool:
    """Remove library membership without breaking a shared chat attachment."""
    document = get_document_metadata(document_id, user_id=user_id)
    if document is None or document.get('scope') in {'draft', 'attachment'}:
        return False
    if document.get('scope') == 'shared':
        return set_document_scope(
            document_id, 'attachment', user_id=user_id, command_id=command_id) is not None
    return delete_document(document_id, user_id=user_id, command_id=command_id)


def get_asset(asset_id: str, *, user_id: int) -> dict | None:
    return _repository(user_id).asset(str(asset_id or ''))


def read_asset(asset_id: str, *, user_id: int) -> tuple[dict, bytes] | None:
    row = get_asset(asset_id, user_id=user_id)
    stored_name = _safe_stored_name(row, 'stored_name') if row is not None else ''
    if not stored_name:
        return None
    try:
        return row, (_asset_root(user_id) / stored_name).read_bytes()
    except (FileNotFoundError, OSError) as exc:
        logger.warning('[Knowledge] asset %s could not be read: %s', asset_id, exc)
        return None


def verify_portable_original(document, *, user_id: int, digest: str, size: int) -> dict:
    """Verify one digest hit's immutable bytes and return its transaction witness."""
    from lib.artifacts.file_snapshot import read_project_snapshot

    meta = _rust_bridge.call('knowledge_verify_portable_original', {
        'mode': 'metadata', 'document': document if isinstance(document, dict) else None,
    })
    root = _source_root(user_id)
    try:
        snapshot = read_project_snapshot(
            str(root / meta['stored_name']), [str(root)], allow_empty=True)
    except (OSError, ValueError) as exc:
        raise KnowledgeIngestError('Imported original bytes are unavailable') from exc
    return _rust_bridge.call('knowledge_verify_portable_original', {
        'mode': 'snapshot',
        'document_id': meta['document_id'], 'stored_name': meta['stored_name'],
        'snapshot_size': snapshot.size, 'snapshot_sha256': snapshot.sha256,
        'size': size, 'digest': digest,
    })


def publish_portable_originals(originals, *, user_id: int, now: float, publish):
    """Durably stage canonical original files for one caller-owned metadata commit."""
    # Keep lib.storage function-local for the storage-free agent wheel.
    from lib.storage.errors import StorageError

    publication = KnowledgePublicationAttempt()
    paths = {}
    documents = []
    try:
        for digest, raw in originals:
            if hashlib.sha256(raw).hexdigest() != digest:
                raise KnowledgeIngestError('Imported original hash mismatch')
            doc_id = uuid.uuid4().hex
            built = _rust_bridge.call('knowledge_build_portable_document', {
                'user_id': user_id, 'document_id': doc_id, 'digest': digest,
                'size_bytes': len(raw), 'now': now,
            })
            paths[doc_id] = _write_source(raw, built['stored_name'], user_id=user_id)
            documents.append(built['entry'])
        if paths:
            _sync_publication_directories(user_id=user_id, source=True, assets=False)
        publication.begin_dispatch()
        result = publish(documents)
        validated = _rust_bridge.call('knowledge_validate_portable_receipt', {
            'staged_ids': list(paths.keys()),
            'retained': result['retained_document_ids'],
        }, sanitize=True)
    except BaseException as failure:
        if isinstance(failure, StorageError) and (
                failure.request_not_dispatched or failure.code == 'database_conflict'):
            _cleanup_candidate_files(
                list(paths.values()), reason='portable import rollback', failure=failure)
        else:
            _rollback_publication_files(
                list(paths.values()), publication,
                reason='portable import rollback', failure=failure)
        raise
    _unlink_files([paths[doc_id] for doc_id in validated['unused_ids']],
                  reason='unused portable originals')
    return result


__all__ = [
    'KnowledgeIngestError', 'add_document', 'delete_document', 'get_asset',
    'create_media_source', 'get_activity', 'get_document_content',
    'get_document_metadata', 'get_status', 'is_enabled',
    'list_document_assets', 'list_documents', 'patch_media_metadata',
    'read_asset', 'read_source_path', 'remove_library_document',
    'replace_media_evidence',
    'reindex_document', 'search_document_candidates', 'search_tokens', 'set_enabled',
    'set_document_scope', 'set_visual_enrichment', 'tool_available',
    'visual_enrichment_enabled',
]

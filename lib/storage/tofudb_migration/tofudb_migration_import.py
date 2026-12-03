"""Explicit SQLite → Tofu-DB domain import; never a startup or wire path.

Planning, canonical serialization, digest chains, row-to-document validation,
catalog page verification, and rollback verdict construction execute through
the standalone pure-Rust ``tofu-storage-ops`` engine.
"""

from __future__ import annotations

from collections.abc import Callable, Iterable, Iterator, Sequence
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import sys
import time
from typing import Any
import uuid

from lib.log import get_logger
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import (
    MAX_ATTEMPT_EVENT_DOCUMENT_BYTES,
    MAX_ENTITY_KEY_BYTES,
    MAX_MIGRATION_COMPACTION_DECODED_BYTES,
    MAX_MIGRATION_TASK_RESULT_DOCUMENT_BYTES,
    MAX_SOURCE_BATCH_ROWS,
    MAX_SOURCE_CHUNK_BYTES,
    MAX_SOURCE_ROW_BYTES,
    MAX_SOURCE_WIDE_ROW_BYTES,
    MAX_TURN_PRESENTATION_ID_CHARACTERS,
    OPERATOR_SESSION,
)
from lib.storage.generated_worker_job_contract import WORKER_JOB_STATES
from lib.storage.tofudb_migration.sql_schema import SCHEMA_VERSION
from lib.storage.tofudb_migration.tofudb_migration_checkpoint import (
    MigrationBinding,
    MigrationCheckpoint,
    MigrationCheckpointError,
)
from lib.storage.tofudb_migration.tofudb_migration_metadata import POLICY as SOURCE_METADATA_POLICY
from lib.storage.tofudb_migration.tofudb_migration_source import MigrationSourceError, SQLiteMigrationSource
from lib.storage.tofudb_migration.tofudb_migration_target import OfflineMigrationSession
from lib.storage.tofudb_migration import tofudb_migration_project_brain as project_brain_fold
from lib.storage.tofudb_migration import tofudb_migration_retired as retired
from lib.storage.tofudb_migration import tofudb_migration_retired_large as retired_large
from lib.storage.tofudb_migration import tofudb_migration_turn_payload as turn_payload
from tofu_db.wire import StorageV2Error

logger = get_logger(__name__)

_PROGRESS_FILE: Path | None = None
_PROGRESS_LAST_WRITE = 0.0
_PROGRESS_DOMAIN_INDEX: dict[str, int] = {}
_PROGRESS_DOMAIN_COUNT = 0
_CHECKPOINT_ROWS = 0
_REQUEST_DEADLINE_MS = 120_000
_FOLD_OCCUPANCY: set[str] = set()
_DIGEST_KEY_TABLES = {'storage_command_receipts_v2': 'command_key'}
_RECEIPT_BATCH_MAX_ROWS = OPERATOR_SESSION['maximumCatalogPageRows']
_RECEIPT_BATCH_BYTES = OPERATOR_SESSION['maximumCatalogPageBytes']
_STORAGE_EVENT_BATCH_MAX_ROWS = OPERATOR_SESSION['maximumCatalogPageRows']
_SYNC_EVENT_GET_FIELDS = ('tenant_id', 'owner_user_id', 'conversation_id', 'sync_sequence', 'event_json_hex')
_SYNC_EVENT_BATCH_MAX_ROWS = 128
_SYNC_EVENT_BATCH_HEX_BYTES = OPERATOR_SESSION['maximumFrameBytes'] // (2 * _SYNC_EVENT_BATCH_MAX_ROWS)
_WORKER_JOB_STATUSES = WORKER_JOB_STATES
_PAPER_BUDGET_DOMAINS: dict[str, tuple[str, str, str]] = {
    'paper_build_budget': ('paper.build.budget.v1', 'migration.paper.build.budget.restore', 'migration.paper.build.budget.get'),
    'paper_document_budget': ('paper.document.budget.v1', 'migration.paper.document.budget.restore', 'migration.paper.document.budget.get'),
}
_PAPER_BUDGET_NAMESPACES: tuple[str, ...] = tuple(m[0] for m in _PAPER_BUDGET_DOMAINS.values())
_PAPER_TABLES: dict[str, tuple[str, str, str, str]] = {
    'paper_library': ('paper.library', 'migration.paper.library.restore', 'migration.paper.library.get', 'migration.paper.library.scan'),
    'paper_reports': ('paper.report', 'migration.paper.report.restore', 'migration.paper.report.get', 'migration.paper.report.scan'),
    'paper_translations': ('paper.translation', 'migration.paper.translation.restore', 'migration.paper.translation.get', 'migration.paper.translation.scan'),
    'paper_notes': ('paper.note', 'migration.paper.note.restore', 'migration.paper.note.get', 'migration.paper.note.scan'),
    'paper_podcasts': ('paper.podcast', 'migration.paper.podcast.restore', 'migration.paper.podcast.get', 'migration.paper.podcast.scan'),
}
_MANAGED_EXCLUDED_NS = tuple(OPERATOR_SESSION['excludedRecordNamespaces']) + (retired.NAMESPACE, retired_large.NAMESPACE)
_MANAGED_EXCLUDED_PFX = tuple(OPERATOR_SESSION['excludedRecordPrefixes'])
_ = SOURCE_METADATA_POLICY

AfterVerified = Callable[[str, dict[str, Any]], None]
__all__ = ['MigrationImportError', 'PLAN', 'PLAN_SHA256', 'compute_binding', 'certify_rollback', 'import_sqlite_authority', 'main']


class MigrationImportError(ValueError):
    """Source, target, plan, or independent verification failed closed."""


def _map_import_error(error_type: str, message: str, _c: str | None = None, _d: Any = None) -> Exception | None:
    return MigrationImportError(message) if error_type in ('MigrationImportError', 'ValueError') else None


def _wire_val(value: Any) -> Any:
    return {'__b64__': base64.b64encode(bytes(value)).decode('ascii')} if isinstance(value, (bytes, bytearray, memoryview)) else value


def _wire_row(row: dict[str, Any]) -> dict[str, Any]:
    return {k: _wire_val(v) for k, v in row.items()}


def _imp_call(op: str, payload: dict[str, Any]) -> Any:
    try:
        return _ops_call(op, payload, error_mapper=_map_import_error)
    except (TypeError, ValueError, RecursionError) as exc:
        if isinstance(exc, MigrationImportError):
            raise
        raise MigrationImportError(str(exc)) from exc


_PLAN_BUNDLE = _imp_call('migration.plan.build', {
    'operator_session': OPERATOR_SESSION, 'retired_namespace': retired.NAMESPACE,
    'retired_max_rows': retired.MAX_ARCHIVE_ROWS, 'retired_max_bytes': retired.MAX_ARCHIVE_BYTES,
    'retired_large_namespace': retired_large.NAMESPACE, 'retired_large_limits': retired_large.LIMITS,
})
PLAN: dict[str, Any] = _PLAN_BUNDLE['plan']
PLAN_SHA256: str = _PLAN_BUNDLE['plan_sha256']
LEGACY_PROJECT_BRAIN_CUTOVER_POLICY: dict[str, Any] = _PLAN_BUNDLE['legacy_project_brain_cutover_policy']
_PLAN_BY_NAME: dict[str, dict[str, Any]] = {d['name']: d for d in PLAN['domains']}


def _progress(domain: str, rows: int, total: int, *, complete: bool = False) -> None:
    global _PROGRESS_LAST_WRITE
    path = _PROGRESS_FILE
    if path is None:
        return
    now = time.monotonic()
    if not complete and now - _PROGRESS_LAST_WRITE < 0.5:
        return
    _PROGRESS_LAST_WRITE = now
    payload = {'domain': domain, 'index': _PROGRESS_DOMAIN_INDEX.get(domain, 0), 'domains': _PROGRESS_DOMAIN_COUNT,
               'rows': int(rows), 'total': int(total), 'complete': bool(complete), 'updatedAt': time.time()}
    temporary = path.with_name(path.name + '.tmp')
    try:
        temporary.write_text(json.dumps(payload, separators=(',', ':')), encoding='utf-8')
        os.replace(temporary, path)
    except OSError:
        try:
            temporary.unlink(missing_ok=True)
        except OSError:
            pass
        logger.debug('migration progress write failed', exc_info=True)


def _plan_table(domain_name: str, table_name: str | None = None) -> dict[str, Any]:
    dom = _PLAN_BY_NAME.get(domain_name)
    if dom is None:
        raise MigrationImportError(f'migration plan is missing {domain_name}')
    tables = dom['tables']
    if table_name is None:
        return tables[0]
    for table in tables:
        if table['name'] == table_name:
            return table
    raise MigrationImportError(f'migration plan is missing {table_name}')


def _canonical(value: Any) -> bytes:
    try:
        return _imp_call('migration.import.canonical', {'value': value}).encode('ascii')
    except MigrationImportError:
        raise MigrationImportError('migration document is not canonical JSON') from None


def _json_load(value: Any) -> Any:
    if value is None or value == b'' or value == '':
        return None
    if isinstance(value, (dict, list)):
        return value
    if isinstance(value, (bytes, bytearray, memoryview)):
        value = bytes(value).decode('utf-8')
    if isinstance(value, str):
        try:
            return json.loads(value)
        except json.JSONDecodeError as exc:
            raise MigrationImportError('stored JSON is invalid') from exc
    raise MigrationImportError('stored JSON is not a document')


def _int(value: Any) -> int:
    if type(value) is int:
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    raise MigrationImportError('migration integer field is invalid')


def _nonneg_int(value: Any) -> int:
    parsed = _int(value)
    if parsed < 0:
        raise MigrationImportError('migration integer field is invalid')
    return parsed


def _text(value: Any) -> str:
    if isinstance(value, str):
        return value
    if isinstance(value, (bytes, bytearray, memoryview)):
        try:
            return bytes(value).decode('utf-8')
        except UnicodeDecodeError:
            pass
    raise MigrationImportError('migration text field is invalid')


def _session_owner(session: OfflineMigrationSession) -> int:
    owner = getattr(session, 'owner_id', None)
    if type(owner) is not int or owner <= 0:
        raise MigrationImportError('migration session owner is invalid')
    return owner


def _owner_precheck(owner: int, col: str, msg: str) -> Callable[[dict[str, Any]], None]:
    def check(row: dict[str, Any]) -> None:
        if _int(row[col]) != owner:
            raise MigrationImportError(msg)
    return check


def _digest_pairs(pairs: Sequence[tuple[tuple[Any, ...], dict[str, Any]]]) -> str:
    return _imp_call('migration.import.digest_pairs', {'pairs': [[list(k), d] for k, d in pairs]})


def _row_digest(table: str, row: dict[str, Any]) -> bytes:
    return _imp_call('migration.import.row_digest', {'table': table, 'row': _wire_row(row)}).encode('ascii')


def _record_chain(previous: str, document: dict[str, Any]) -> str:
    return _imp_call('migration.import.record_chain', {'previous': previous, 'document': document})


def _deadline() -> int:
    return int(time.time() * 1000) + _REQUEST_DEADLINE_MS


def _query(session: OfflineMigrationSession, operation: str, payload: dict[str, Any]) -> Any:
    for attempt in range(3):
        response = session.request(operation, payload, command_id=None, deadline_unix_ms=_deadline())
        try:
            response.raise_for_error()
        except StorageV2Error as exc:
            if exc.status == 9 and exc.code == 'database_unavailable' and attempt < 2:
                time.sleep(1.0 + attempt)
                continue
            exc.add_note(f'migration op={operation}')
            raise
        return response.json()
    raise MigrationImportError(f'{operation} failed: retry budget exhausted')


def _command(session: OfflineMigrationSession, operation: str, payload: dict[str, Any]) -> Any:
    response = session.request(operation, payload, command_id=uuid.uuid4().hex, deadline_unix_ms=_deadline())
    try:
        response.raise_for_error()
    except StorageV2Error as exc:
        exc.add_note(f'migration op={operation}')
        raise
    return response.json()


def _storage_meta_value(source: SQLiteMigrationSource, key: str) -> Any:
    for row in source.rows('storage_meta', ('meta_key', 'meta_value'), ('meta_key',), batch_rows=64):
        if row['meta_key'] == key:
            return row['meta_value']
    return None


def _schema_version(source: SQLiteMigrationSource) -> int:
    if 'storage_meta' not in source.tables:
        raise MigrationImportError('source is not a Tofu SQLite authority')
    raw = _storage_meta_value(source, 'schema_version')
    if raw is None:
        raise MigrationImportError('source schema version is missing')
    try:
        version = int(raw)
    except (TypeError, ValueError) as exc:
        raise MigrationImportError('source schema version is invalid') from exc
    if version != SCHEMA_VERSION:
        raise MigrationImportError(f'source schema version {version} is not {SCHEMA_VERSION}')
    return version


def _source_authority_uuid(source: SQLiteMigrationSource) -> str:
    raw = _storage_meta_value(source, 'authority_uuid')
    if raw is None:
        raise MigrationImportError('source authority identity is missing')
    try:
        return str(uuid.UUID(str(raw)))
    except (TypeError, ValueError) as exc:
        raise MigrationImportError('source authority identity is invalid') from exc


def _pk(table: dict[str, Any], row: dict[str, Any]) -> tuple[Any, ...]:
    return tuple(row[c] for c in table['keys'])


def _digest_stream(source, table, *, after=None, batch_rows):
    if after is not None and not isinstance(after, str):
        raise MigrationImportError(f"invalid digest resume cursor for {table['name']}")
    return source.digest_key_rows(table['name'], table['columns'], _DIGEST_KEY_TABLES[table['name']], after=after, batch_rows=batch_rows)


def _source_table_columns(source, table):
    cols = list(table['columns'])
    opt = table.get('optionalColumns', ())
    if opt:
        avail = source.table_columns(table['name'])
        cols.extend(c for c in opt if c in avail and c not in cols)
    return cols


def _scan(source: SQLiteMigrationSource, table: dict[str, Any], *, until: Sequence[Any] | None = None, complete: bool = True) -> Iterator[dict[str, Any]]:
    if table['name'] not in source.tables:
        return
    if table['name'] in _DIGEST_KEY_TABLES:
        iterator = _digest_stream(source, table, batch_rows=MAX_SOURCE_BATCH_ROWS)
    elif table['name'] in turn_payload.TABLES:
        iterator = turn_payload.rows(source, table, batch_rows=MAX_SOURCE_BATCH_ROWS)
    else:
        iterator = source.rows(table['name'], _source_table_columns(source, table), table['keys'], batch_rows=MAX_SOURCE_BATCH_ROWS)
    until_t = None if until is None else tuple(until)
    for row in iterator:
        key = _pk(table, row)
        if not complete and until_t is not None and key > until_t:
            return
        yield row
        if not complete and until_t is not None and key == until_t:
            return


def _point(source: SQLiteMigrationSource, table: dict[str, Any], key: tuple[Any, ...]) -> dict[str, Any] | None:
    return None if table['name'] not in source.tables else source.point(table['name'], table['columns'], table['keys'], key)


def _publish(checkpoint: MigrationCheckpoint, domain: str, *, cursor: list[Any], rows: int, digest: str, complete: bool, after_verified_prefix: AfterVerified | None) -> None:
    checkpoint.record_verified_prefix(domain, cursor=cursor, source_rows=rows, source_sha256=digest, target_rows=rows, target_sha256=digest, complete=complete)
    if after_verified_prefix is not None:
        entry = checkpoint.domain(domain)
        if entry is None:
            raise MigrationImportError('verified prefix was not published')
        after_verified_prefix(domain, entry)


def _resume_or_empty(checkpoint: MigrationCheckpoint, domain: str) -> dict[str, Any] | None:
    try:
        return checkpoint.domain(domain)
    except MigrationCheckpointError as exc:
        raise MigrationImportError(str(exc)) from exc


# ── Pure-Rust document builder bindings ──────────────────────────────────────

def _doc_fn(suffix: str, **extra: Any) -> Callable[[dict[str, Any]], dict[str, Any]]:
    op = 'migration.import.doc.' + suffix
    return lambda row: _imp_call(op, {'row': _wire_row(row), **extra})


def _owner_doc_fn(suffix: str, **extra: Any) -> Callable[[dict[str, Any], int], dict[str, Any]]:
    op = 'migration.import.doc.' + suffix
    return lambda row, owner: _imp_call(op, {'row': _wire_row(row), 'owner': owner, **extra})


_tenant_user_document = _doc_fn('tenant_user')
_conversation_document = _doc_fn('conversation')
_conversation_from_target = lambda row: _imp_call('migration.import.doc.conversation_from_target', {'row': row})
_turn_document = _doc_fn('turn', max_presentation_id_chars=MAX_TURN_PRESENTATION_ID_CHARACTERS)
_turn_restore_payload = lambda document: {k: v for k, v in document.items() if k != 'user_id'}
_credential_document = _doc_fn('credential')
_credential_from_target = lambda row: _imp_call('migration.import.doc.credential_from_target', {'row': row})
_provider_document = _doc_fn('provider')
_record_document = _doc_fn('record', max_entity_key_bytes=MAX_ENTITY_KEY_BYTES)
_billing_document = lambda name, row: _imp_call('migration.import.doc.' + ('wallet' if name == 'wallets' else 'ledger'), {'row': _wire_row(row)})
_task_result_document = lambda row, *, default_owner=None: _imp_call('migration.import.doc.task_result', {
    'row': _wire_row(row), 'default_owner': default_owner, 'max_entity_key_bytes': MAX_ENTITY_KEY_BYTES, 'max_doc_bytes': MAX_MIGRATION_TASK_RESULT_DOCUMENT_BYTES,
})
_task_result_canonical = lambda document: _imp_call('migration.import.doc.task_result_canonical', {'document': document})
_continuation_restore_payload = lambda document: _imp_call('migration.import.doc.continuation_restore_payload', {'document': _wire_row(document)})
_desktop_egress_document = _doc_fn('desktop_egress')
_daily_cost_document = _doc_fn('daily_cost')
_rate_limit_document = _doc_fn('rate_limit')
_queue_item_document = _owner_doc_fn('queue_item')
_autopilot_marker_document = _owner_doc_fn('autopilot_marker')
_timer_document = _owner_doc_fn('timer')
_scheduler_task_document = _owner_doc_fn('scheduler_task')
_worker_job_document = _owner_doc_fn('worker_job', valid_statuses=list(_WORKER_JOB_STATUSES))
_orchestration_definition_document = _owner_doc_fn('orchestration_definition')
_orchestration_event_document = _owner_doc_fn('orchestration_event')
_swarm_session_document = lambda row, _owner: _imp_call('migration.import.doc.swarm_session', {'row': _wire_row(row)})
_swarm_agent_document = lambda row, marker=None: _imp_call('migration.import.doc.swarm_agent', {'row': _wire_row(row), 'marker': None if marker is None else _wire_row(marker)})
_integration_workspace_document = lambda row, meta, owner: _imp_call('migration.import.doc.integration_workspace', {'row': _wire_row(row), 'meta': None if meta is None else _wire_row(meta), 'owner': owner})
_integration_event_document = _owner_doc_fn('integration_event')
_paper_document = lambda name, row: _imp_call('migration.import.doc.paper', {'name': name, 'row': _wire_row(row)})
_knowledge_settings_document = _doc_fn('knowledge_settings')
_attempt_document = _doc_fn('attempt')
_attempt_event_document = _doc_fn('attempt_event', max_row_bytes=MAX_SOURCE_ROW_BYTES)
_compaction_archive_document = _doc_fn('compaction_archive', max_decoded_bytes=MAX_MIGRATION_COMPACTION_DECODED_BYTES)
_raw_archive_document = _doc_fn('raw_archive')
_chat_artifact_document = _doc_fn('chat_artifact')
_browser_observation_document = _doc_fn('browser_observation')
_model_routing_authority_document = _doc_fn('model_routing_authority')
_model_routing_secret_document = _doc_fn('model_routing_secret')
_plugin_manifest_document = _doc_fn('plugin_manifest')
_plugin_row_document = _doc_fn('plugin_row')
_plugin_unique_document = _doc_fn('plugin_unique')
_project_brain_document = _doc_fn('project_brain')
_optimizer_proposal_document = _doc_fn('optimizer_proposal')
_optimizer_action_document = _doc_fn('optimizer_action')
_log_aggregate_document = _doc_fn('log_aggregate')
_billing_payment_document = _doc_fn('billing_payment')


def _timer_poll_document(row: dict[str, Any]) -> tuple[int, str, dict[str, Any]]:
    res = _imp_call('migration.import.doc.timer_poll', {'row': _wire_row(row)})
    return res['poll_id'], res['timer_id'], res['document']


def _scheduler_poll_document(row: dict[str, Any]) -> tuple[int, str, dict[str, Any]]:
    res = _imp_call('migration.import.doc.scheduler_poll', {'row': _wire_row(row)})
    return res['poll_id'], res['task_id'], res['document']


def _orchestration_run_document(source: SQLiteMigrationSource, row: dict[str, Any], owner: int) -> dict[str, Any]:
    etable, run_id, tlabel = _plan_table('orchestration', 'orchestration_run_events'), _text(row['id']), _text(row['tenant_id']).strip()
    events = [
        _wire_row(ev) for ev in (_scan(source, etable) if etable['name'] in source.tables else ())
        if ev['run_id'] == run_id and _int(ev['user_id']) == owner and _text(ev['tenant_id']) == tlabel
    ]
    return _imp_call('migration.import.doc.orchestration_run', {'row': _wire_row(row), 'owner': owner, 'events': events})


def _knowledge_document_snapshot(source: SQLiteMigrationSource, owner: int, document_row: dict[str, Any]) -> dict[str, Any]:
    doc_id = _text(document_row['id'])

    def collect(tname: str) -> list[dict[str, Any]]:
        t = _plan_table('knowledge', tname)
        return [] if t['name'] not in source.tables else [
            _wire_row(r) for r in source.rows(t['name'], t['columns'], t['keys'], batch_rows=MAX_SOURCE_BATCH_ROWS)
            if _int(r['user_id']) == owner and _text(r['document_id']) == doc_id
        ]

    return _imp_call('migration.import.doc.knowledge_snapshot', {
        'row': _wire_row(document_row), 'owner': owner,
        'chunks': collect('storage_knowledge_chunks'), 'assets': collect('storage_knowledge_assets'), 'links': collect('storage_knowledge_chunk_assets'),
    })


def _command_receipt_v2_document(session, row: dict[str, Any]) -> dict[str, Any]:
    return _imp_call('migration.import.doc.command_receipt_v2', {'row': _wire_row(row), 'tenant_id': session.tenant_id, 'owner_id': session.owner_id, 'max_row_bytes': MAX_SOURCE_ROW_BYTES})


def _legacy_command_receipt_document(session, source_uuid: str, row: dict[str, Any]) -> dict[str, Any]:
    return _imp_call('migration.import.doc.legacy_command_receipt', {'row': _wire_row(row), 'tenant_id': session.tenant_id, 'source_uuid': source_uuid, 'max_row_bytes': MAX_SOURCE_ROW_BYTES})


def _storage_event_document(session, row: dict[str, Any]) -> dict[str, Any]:
    return _imp_call('migration.import.doc.storage_event', {'row': _wire_row(row), 'tenant_id': session.tenant_id, 'owner_id': session.owner_id, 'max_row_bytes': MAX_SOURCE_ROW_BYTES})


def _conversation_sync_event_document(source, session, row: dict[str, Any]) -> dict[str, Any]:
    attempt_payload = None
    if row['attempt_sequence'] is not None:
        seq = _nonneg_int(row['attempt_sequence'])
        tid, aid = (_text(row['turn_id']) if row['turn_id'] is not None else ''), (_text(row['attempt_id']) if row['attempt_id'] is not None else '')
        if _text(row['change_type']) != 'attempt.event' or not tid or not aid:
            raise MigrationImportError('attempt-event change reference is invalid')
        stored = source.point('storage_attempt_events', ['payload_json'], ['attempt_id', 'sequence'], [aid, seq])
        attempt_payload = _wire_val(stored['payload_json']) if stored else None
    return _imp_call('migration.import.doc.conversation_sync_event', {
        'row': _wire_row(row), 'tenant_id': session.tenant_id, 'owner_id': session.owner_id, 'attempt_event_payload_json': attempt_payload,
    })


def _tool_result_document(row: dict[str, Any]) -> dict[str, Any]:
    from lib.tool_results.tool_result_query_contract import MEDIA_TYPE
    return _imp_call('migration.import.doc.tool_result', {'row': _wire_row(row), 'query_media_type': MEDIA_TYPE})


# ── Source binding ───────────────────────────────────────────────────────────

_BINDING_DOC_VALIDATORS: dict[str, Callable[[dict[str, Any]], Any]] = {
    'byo_providers': _provider_document, 'tenant_users': _tenant_user_document,
    'storage_conversations': _conversation_document, 'storage_generation_attempts': _attempt_document,
    'storage_raw_archives': _raw_archive_document, 'storage_conversation_turns': _turn_document,
    'storage_knowledge_settings': _knowledge_settings_document,
}


def compute_binding(source: SQLiteMigrationSource, target_authority_uuid: str) -> MigrationBinding:
    schema_version = _schema_version(source)
    from lib.storage.tofudb_migration.tofudb_migration_projection import require_materialized_turns
    from lib.storage.tofudb_migration.tofudb_migration_transcript import frozen_source_metadata
    require_materialized_turns(source)
    retired.preflight(source)
    retired_large.preflight(source)
    digest = hashlib.sha256()
    for domain in PLAN['domains']:
        dname = domain['name']
        for table in domain['tables']:
            tname = table['name']
            if tname not in source.tables:
                continue
            cols = _source_table_columns(source, table)
            if table.get('retiredLarge'):
                cols = table['keys']
            elif tname in turn_payload.TABLES:
                cols = turn_payload.metadata_columns(table)
            elif tname == 'storage_attempt_events':
                cols = [c for c in cols if c != 'payload_json']
            elif dname == 'frozen_transcripts' or tname == 'storage_conversation_trash':
                cols = [c for c in cols if c != 'messages_json']
            rows_it = (
                _digest_stream(source, {**table, 'columns': cols}, batch_rows=MAX_SOURCE_BATCH_ROWS)
                if tname in _DIGEST_KEY_TABLES
                else source.rows(tname, cols, table['keys'], batch_rows=MAX_SOURCE_BATCH_ROWS)
            )
            for row in rows_it:
                if table.get('retiredLarge'):
                    key = _pk(table, row)
                    row = {**row, '_archive_snapshot': retired_large._root(table, key, retired_large._describe(source, table, key)[0])}
                elif tname in turn_payload.TABLES:
                    row = {**row, **turn_payload.body_fingerprints(source, table, row)}
                elif dname == 'frozen_transcripts':
                    row = {**row, 'archive': frozen_source_metadata(source, row['id'], row['user_id'], row['created_at_ms'])}
                elif tname == 'storage_conversation_trash':
                    row = {**row, 'archive': frozen_source_metadata(source, row['conversation_id'], row['user_id'], row['created_at_ms'], trashed=True)}
                elif tname == 'storage_records':
                    ns = row['namespace']
                    if dname == 'task_results':
                        if ns != 'task_results':
                            continue
                        _task_result_document(row, default_owner=1)
                    elif dname == 'continuation':
                        if ns != 'model.continuation.v1':
                            continue
                        _record_document(row)
                    elif dname in _PAPER_BUDGET_DOMAINS:
                        if ns != _PAPER_BUDGET_DOMAINS[dname][0]:
                            continue
                        _record_document(row)
                    else:
                        _record_document(row)
                elif tname == 'storage_attempt_events':
                    row = {**row, 'event_manifest': _attempt_event_manifest(source, row)}
                elif dname == 'paper':
                    _paper_document(tname, row)
                elif tname in _BINDING_DOC_VALIDATORS:
                    _BINDING_DOC_VALIDATORS[tname](row)
                digest.update(_row_digest(tname, row))
    return MigrationBinding(source_sha256=digest.hexdigest(), source_schema_version=schema_version, target_authority_uuid=target_authority_uuid, plan_sha256=PLAN_SHA256)


# ── Unified Rust-validated catalog pagination & shared domain runners ────────

def _scan_catalog(
    session: OfflineMigrationSession, operation: str, *, label: str, prefix: str | None = None,
    cursor_mode: str = 'str_eq', key_field: str | None = None, allowed_fields: set[str] | None = None,
    payload_extra: dict[str, Any] | None = None, allow_list_rows: bool = False,
    unique_check: bool = False, inclusive_repeat: bool = False,
) -> Iterator[Any]:
    cursor: Any = None
    prev_int, prev_str, prev_bytes_hex = -1, '', ''
    seen: set[Any] = set()
    max_rows = OPERATOR_SESSION['maximumCatalogPageRows']
    allowed_list = None if allowed_fields is None else sorted(allowed_fields)
    while True:
        page = _query(session, operation, {'cursor': cursor, **(payload_extra or {})})
        res = _imp_call('migration.import.validate_catalog_page', {
            'page': page, 'max_rows': max_rows, 'label': label, 'prefix': prefix,
            'cursor_mode': cursor_mode, 'key_field': key_field, 'allowed_fields': allowed_list,
            'allow_list_rows': allow_list_rows, 'unique_check': unique_check,
            'inclusive_repeat': inclusive_repeat, 'max_entity_key_bytes': MAX_ENTITY_KEY_BYTES,
            'prev_int': prev_int, 'prev_str': prev_str, 'prev_bytes_hex': prev_bytes_hex,
        })
        prev_int, prev_str, prev_bytes_hex = res['prev_int'], res['prev_str'], res['prev_bytes_hex']
        for item in res['items']:
            if unique_check and key_field is not None:
                k = item if allowed_fields is None or len(allowed_fields) == 1 else item[key_field]
                if k in seen:
                    raise MigrationImportError(f'{label} catalog repeated an identity')
                seen.add(k)
            yield item
        cursor = res['next_cursor']
        if cursor is None:
            return


def _iter_record_catalog(session: OfflineMigrationSession, label: str = 'migration record') -> Iterator[dict[str, str]]:
    cursor: str | None = None
    prev_hex = ''
    max_rows = OPERATOR_SESSION['maximumCatalogPageRows']
    while True:
        page = _query(session, 'migration.record.scan', {'cursor': cursor})
        res = _imp_call('migration.import.validate_record_catalog_page', {
            'page': page, 'max_rows': max_rows, 'label': label, 'cursor': cursor, 'previous_hex': prev_hex,
        })
        prev_hex = res['previous_hex']
        yield from res['records']
        cursor = res['next_cursor']
        if cursor is None:
            return


def _run_prefix_domain(
    source: SQLiteMigrationSource, checkpoint: MigrationCheckpoint, domain: str, table: dict[str, Any], *,
    batch_rows: int, after_verified_prefix: AfterVerified | None,
    verify_fn: Callable[[Sequence[Any] | None, bool], tuple[int, str]],
    replay_fn: Callable[[dict[str, Any]], None], resume_err: str,
    preflight_fn: Callable[[], None] | None = None, before_loop_fn: Callable[[], None] | None = None,
    skip_row_fn: Callable[[dict[str, Any]], bool] | None = None, allow_missing_table_short_circuit: bool = True,
) -> tuple[int, str]:
    progress = _resume_or_empty(checkpoint, domain)
    if progress is None and preflight_fn is not None:
        preflight_fn()
    observed = None
    if progress is not None:
        observed = verify_fn(
            None if progress['complete'] else progress['cursor'],
            progress['complete'])
    plan = _imp_call('migration.runner.plan', {
        'kind': 'prefix', 'progress': progress, 'observed': {
            'rows': observed[0], 'sha256': observed[1]} if observed else None,
        'table_present': table['name'] in source.tables,
        'allow_missing_table_short_circuit': allow_missing_table_short_circuit,
        'resume_err': resume_err,
    })
    if plan['mode'] == 'complete':
        return int(plan['rows']), str(plan['digest'])
    if plan['mode'] == 'missing_table':
        rows, digest = verify_fn(None, True)
        _publish(checkpoint, domain, cursor=[], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
        return rows, digest
    after: Sequence[Any] | None = (
        None if plan['after'] is None else list(plan['after']))
    if before_loop_fn is not None:
        before_loop_fn()
    last: list[Any] | None = None if after is None else list(after)
    pending = 0
    iterator = source.rows(table['name'], table['columns'], table['keys'], after=after, batch_rows=batch_rows) if table['name'] in source.tables else ()
    for row in iterator:
        if skip_row_fn is not None and skip_row_fn(row):
            continue
        replay_fn(row)
        last, pending = list(_pk(table, row)), pending + 1
        if pending >= batch_rows:
            rows, digest = verify_fn(last, False)
            _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
    rows, digest = verify_fn(None, True)
    _publish(checkpoint, domain, cursor=last or [], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
    return rows, digest


def _run_chained_domain(
    source: SQLiteMigrationSource, checkpoint: MigrationCheckpoint, domain: str, table: dict[str, Any], *,
    chain_seed: str, batch_rows: int, after_verified_prefix: AfterVerified | None,
    verify_prefix_fn: Callable[[Sequence[Any] | None, bool], tuple[int, str]],
    replay_fn: Callable[[dict[str, Any]], dict[str, Any]], resume_err: str, diff_err: str,
    preflight_fn: Callable[[], None] | None = None, before_loop_fn: Callable[[], None] | None = None,
    skip_row_fn: Callable[[dict[str, Any]], bool] | None = None,
    final_catalog_fn: Callable[[int], None] | None = None,
    replay_chain_fn: Callable[[dict[str, Any], str], str] | None = None,
) -> tuple[int, str]:
    progress = _resume_or_empty(checkpoint, domain)
    observed = None
    if progress is not None:
        observed = verify_prefix_fn(
            None if progress['complete'] else progress['cursor'],
            progress['complete'])
    plan = _imp_call('migration.runner.plan', {
        'kind': 'chained', 'progress': progress, 'observed': {
            'rows': observed[0], 'sha256': observed[1]} if observed else None,
        'chain_seed': chain_seed,
        'resume_err': resume_err,
    })
    if plan['mode'] == 'complete':
        return int(plan['rows']), str(plan['digest'])
    if progress is None and preflight_fn is not None:
        preflight_fn()
    if before_loop_fn is not None:
        before_loop_fn()
    rows, digest = int(plan['rows']), str(plan['digest'])
    after = None if plan['after'] is None else list(plan['after'])
    last, pending = ([] if after is None else list(after)), 0
    iterator = source.rows(table['name'], table['columns'], table['keys'], after=after, batch_rows=batch_rows) if table['name'] in source.tables else ()
    for row in iterator:
        if skip_row_fn is not None and skip_row_fn(row):
            continue
        if replay_chain_fn is not None:
            digest = replay_chain_fn(row, digest)
        else:
            digest = _record_chain(digest, replay_fn(row))
        rows, last, pending = rows + 1, list(_pk(table, row)), pending + 1
        if pending == batch_rows:
            _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
    if final_catalog_fn is not None:
        final_catalog_fn(rows)
    else:
        final_rows, final_digest = verify_prefix_fn(None, True)
        if final_rows != rows or final_digest != digest:
            raise MigrationImportError(diff_err)
    _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
    return rows, digest


def _run_verified_chained(
    source: SQLiteMigrationSource, session: OfflineMigrationSession, checkpoint: MigrationCheckpoint,
    domain: str, table: dict[str, Any], *, seed: str, label: str, batch_rows: int,
    after_verified_prefix: AfterVerified | None, build_fn: Callable[[dict[str, Any]], dict[str, Any]],
    restore_op: str, verify_one: Callable[[dict[str, Any]], None],
    check_catalog: Callable[[int], None] | None = None,
    precheck: Callable[[dict[str, Any]], None] | None = None,
    restore_payload: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
    skip_row_fn: Callable[[dict[str, Any]], bool] | None = None,
    before_loop_fn: Callable[[], None] | None = None,
    final_catalog_fn: Callable[[int], None] | None = None,
    preflight_fn: Callable[[], None] | None = None,
    resume_err: str | None = None, diff_err: str | None = None,
) -> tuple[int, str]:
    def verify_prefix(until, complete):
        rows, digest = 0, hashlib.sha256(seed.encode()).hexdigest()
        for row in _scan(source, table, until=until, complete=complete):
            if skip_row_fn is not None and skip_row_fn(row):
                continue
            if precheck is not None:
                precheck(row)
            doc = build_fn(row)
            verify_one(doc)
            digest, rows = _record_chain(digest, doc), rows + 1
        if complete and check_catalog is not None:
            check_catalog(rows)
        return rows, digest

    def replay(row):
        if precheck is not None:
            precheck(row)
        doc = build_fn(row)
        _command(session, restore_op, doc if restore_payload is None else restore_payload(doc))
        verify_one(doc)
        return doc

    return _run_chained_domain(
        source, checkpoint, domain, table, chain_seed=seed, batch_rows=batch_rows,
        after_verified_prefix=after_verified_prefix, verify_prefix_fn=verify_prefix, replay_fn=replay,
        resume_err=resume_err or f'resumed {label} target no longer matches progress',
        diff_err=diff_err or f'{label} source and target snapshots differ',
        preflight_fn=preflight_fn, before_loop_fn=before_loop_fn, skip_row_fn=skip_row_fn, final_catalog_fn=final_catalog_fn,
    )


def _publish_composite(checkpoint: MigrationCheckpoint, domain: str, *, rows: int, digest: str, resume_err: str, after_verified_prefix: AfterVerified | None) -> None:
    progress = _resume_or_empty(checkpoint, domain)
    if progress and (not progress['complete'] or progress['rows'] != rows or progress['sha256'] != digest):
        raise MigrationImportError(resume_err)
    _publish(checkpoint, domain, cursor=[], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)


def _publish_subdomains(checkpoint: MigrationCheckpoint, domain: str, subs: Sequence[str], *, seed: bytes, after_verified_prefix: AfterVerified | None) -> None:
    label = domain.replace('_', ' ')
    rows, digest = 0, hashlib.sha256(seed).hexdigest()
    for sub in subs:
        p = _resume_or_empty(checkpoint, f'{domain}.{sub}')
        if p is None or not p['complete']:
            raise MigrationImportError(f'{label} sub-domain is not complete')
        rows, digest = rows + p['rows'], _record_chain(digest, {'sub': sub, 'sha256': p['sha256']})
    _publish_composite(checkpoint, domain, rows=rows, digest=digest, resume_err=f'resumed {label} verification differs', after_verified_prefix=after_verified_prefix)


def _validate_verify_batch_result(result: Any, expected: list[dict[str, Any]], int_fields: list[str], error_message: str) -> None:
    _imp_call('migration.import.validate_verify_batch', {'result': result, 'expected': expected, 'int_fields': int_fields, 'error_message': error_message})


def _verify_in_batches(
    session: OfflineMigrationSession, op: str, documents: Iterable[dict[str, Any]], *,
    max_rows: int, int_fields: list[str], error_message: str,
    make_row: Callable[[dict[str, Any]], dict[str, Any]],
    make_expected: Callable[[dict[str, Any]], dict[str, Any]],
    single_row_predicate: Callable[[dict[str, Any]], bool] | None = None,
) -> None:
    batch: list[dict[str, Any]] = []

    def flush() -> None:
        if not batch:
            return
        res = _query(session, op, {'rows': batch})
        _validate_verify_batch_result(res, [make_expected(r) for r in batch], int_fields, error_message)
        batch.clear()

    for doc in documents:
        row = make_row(doc)
        if single_row_predicate is not None and single_row_predicate(row):
            flush()
            batch.append(row)
            flush()
            continue
        batch.append(row)
        if len(batch) == max_rows:
            flush()
    flush()


# ── Tenant users, conversations, turns, credentials, providers, records ──────

def _import_tenant_users(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('tenant_users')

    def verify_one(doc):
        if _query(session, 'migration.tenant.user.get', {'id': doc['id']}) != doc:
            raise MigrationImportError('tenant user source and target snapshots differ')

    def verify_cat() -> int:
        rows = 0
        for ident in _scan_catalog(session, 'migration.tenant.user.scan', label='tenant user', prefix='users:', cursor_mode='hex'):
            if set(ident) != {'id'} or not isinstance(ident['id'], str):
                raise MigrationImportError('invalid tenant user catalog identity')
            row = _point(source, table, (ident['id'],))
            if row is None:
                raise MigrationImportError('tenant user target contains an extra account')
            verify_one(_tenant_user_document(row))
            rows += 1
        return rows

    def verify(until, complete):
        pairs = [(_pk(table, r), _tenant_user_document(r)) for r in _scan(source, table, until=until, complete=complete)]
        for _k, doc in pairs:
            verify_one(doc)
        if complete and verify_cat() != len(pairs):
            raise MigrationImportError('tenant user source and target catalogs differ')
        return len(pairs), _digest_pairs(pairs)

    def replay(row):
        doc = _tenant_user_document(row)
        _command(session, 'migration.tenant.user.restore', doc)
        verify_one(doc)

    _run_prefix_domain(source, checkpoint, 'tenant_users', table, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
                       verify_fn=verify, replay_fn=replay, resume_err='resumed tenant user target no longer matches progress', before_loop_fn=verify_cat)


def _conversation_catalog(session: OfflineMigrationSession, owner_user_id: int) -> list[dict[str, Any]]:
    page_rows = OPERATOR_SESSION['maximumCatalogPageRows']
    items, seen = [], set()
    before_u: int | None = None
    before_id = ''
    while True:
        payload: dict[str, Any] = {'user_id': owner_user_id, 'catalog_page': True, 'include_messages': False, 'order_by': 'updated_at_desc', 'limit': page_rows}
        if before_u is not None:
            payload.update(before_updated_at=before_u, before_id=before_id)
        page = _query(session, 'conversation.list', payload)
        res = _imp_call('migration.import.validate_conversation_page', {
            'page': page, 'max_rows': page_rows, 'before_updated_at': before_u, 'before_id': before_id,
        })
        for ident, item in zip(res['ids'], page['items']):
            if ident in seen:
                raise MigrationImportError('conversation.list catalog is invalid')
            seen.add(ident)
            items.append(item)
        if not res['has_more']:
            obs = _query(session, 'conversation.count', {'user_id': owner_user_id})
            if not isinstance(obs, dict) or type(obs.get('count')) is not int or obs['count'] < 0:
                raise MigrationImportError('conversation.count did not return a catalog')
            tc = res['total_count']
            if obs['count'] != len(items) or (type(tc) is int and tc != obs['count']):
                raise MigrationImportError('conversation count and catalog disagree')
            return items
        before_u, before_id = res['next_updated_at'], res['next_id']


def _import_conversations(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table, owner = _plan_table('conversations'), _session_owner(session)

    def verify_one(doc):
        obs = _query(session, 'conversation.get', {'user_id': doc['user_id'], 'conv_id': doc['id'], 'derive_messages': False})
        if not isinstance(obs, dict) or _conversation_from_target(obs) != doc:
            raise MigrationImportError('conversation source and target catalogs differ')

    def verify_cat() -> int:
        rows = 0
        for item in _conversation_catalog(session, owner):
            if not isinstance(item.get('metadata'), dict):
                raise MigrationImportError('invalid conversation catalog identity')
            listed = _conversation_from_target(item)
            row = _point(source, table, (listed['id'], owner))
            if row is None:
                raise MigrationImportError('conversation target contains an extra conversation')
            doc = _conversation_document(row)
            if listed != doc:
                raise MigrationImportError('conversation source and target catalogs differ')
            verify_one(doc)
            rows += 1
        return rows

    def verify(until, complete):
        pairs = [(_pk(table, r), _conversation_document(r)) for r in _scan(source, table, until=until, complete=complete)]
        for _k, doc in pairs:
            if doc['user_id'] != owner:
                raise MigrationImportError('conversation owner does not match the operator session')
            verify_one(doc)
        if complete and verify_cat() != len(pairs):
            raise MigrationImportError('conversation source and target catalogs differ')
        return len(pairs), _digest_pairs(pairs)

    def replay(row):
        doc = _conversation_document(row)
        if doc['user_id'] != owner:
            raise MigrationImportError('conversation owner does not match the operator session')
        _command(session, 'migration.conversation.restore', doc)
        verify_one(doc)

    _run_prefix_domain(source, checkpoint, 'conversations', table, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
                       verify_fn=verify, replay_fn=replay, resume_err='resumed conversation target no longer matches progress', before_loop_fn=verify_cat)


def _verify_turn(session: OfflineMigrationSession, document: dict[str, Any]) -> None:
    identity, payload = {'id': document['turn_id'], 'conversation_id': document['conversation_id']}, _turn_restore_payload(document)
    large = turn_payload.is_large(turn_payload.encoded_snapshot(payload))
    if (turn_payload.read(session, identity) if large else _query(session, 'migration.turn.get', identity)) != payload:
        raise MigrationImportError('turn source and target snapshots differ')


def _replay_turn(session: OfflineMigrationSession, document: dict[str, Any]) -> None:
    if document['user_id'] != _session_owner(session):
        raise MigrationImportError('turn snapshots belong to owners outside the operator scope')
    payload = _turn_restore_payload(document)
    raw = turn_payload.encoded_snapshot(payload)
    if turn_payload.is_large(raw):
        turn_payload.upload(session, raw)
    else:
        _command(session, 'migration.turn.restore', payload)
    del raw
    _verify_turn(session, document)


def _import_turns(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table, owner = _plan_table('turns'), _session_owner(session)

    def verify_cat(*, complete: bool, expected: int, exact: bool = True):
        rows = 0
        for tid in _scan_catalog(session, 'migration.turn.scan', label='turn', prefix='turns:', cursor_mode='hex', key_field='id', allowed_fields={'id'}, unique_check=True):
            row = turn_payload.point(source, table, (tid,)) if table['name'] in source.tables else None
            if row is None:
                raise MigrationImportError('turn target contains an extra turn')
            doc = _turn_document(row)
            if doc['user_id'] != owner:
                raise MigrationImportError('turn catalog owner differs')
            if exact:
                _verify_turn(session, doc)
            rows += 1
        if complete and rows != expected:
            raise MigrationImportError('turn source and target catalogs differ')

    progress = _resume_or_empty(checkpoint, 'turns')
    if progress is None:
        for row in _scan(source, table):
            if _turn_document(row)['user_id'] != owner:
                raise MigrationImportError('turn snapshots belong to owners outside the operator scope')
    rows, digest, after = 0, hashlib.sha256(b'tofu-db.turns.snapshot-chain.v1').hexdigest(), None
    if progress is not None:
        for row in _scan(source, table, until=None if progress['complete'] else progress['cursor'], complete=progress['complete']):
            doc = _turn_document(row)
            if doc['user_id'] != owner:
                raise MigrationImportError('turn snapshots belong to owners outside the operator scope')
            _verify_turn(session, doc)
            digest, rows = _record_chain(digest, _turn_restore_payload(doc)), rows + 1
        if progress['complete']:
            verify_cat(complete=True, expected=rows)
        if rows != progress['rows'] or digest != progress['sha256']:
            raise MigrationImportError('resumed turn target no longer matches progress')
        if progress['complete']:
            return
        after = progress['cursor']
    verify_cat(complete=False, expected=0)
    last, pending, ck_every = (None if after is None else list(after)), 0, (_CHECKPOINT_ROWS or batch_rows)
    for row in (turn_payload.rows(source, table, after=after, batch_rows=batch_rows) if table['name'] in source.tables else ()):
        doc = _turn_document(row)
        _replay_turn(session, doc)
        digest, rows, last, pending = _record_chain(digest, _turn_restore_payload(doc)), rows + 1, list(_pk(table, row)), pending + 1
        if pending >= ck_every:
            _publish(checkpoint, 'turns', cursor=last, rows=rows, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
    verify_cat(complete=True, expected=rows, exact=False)
    _publish(checkpoint, 'turns', cursor=last or [], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)


def _import_credentials(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('credentials')

    def verify(until, complete):
        pairs, revoked_hashes = [], []
        for row in _scan(source, table, until=until, complete=complete):
            doc = _credential_document(row)
            pairs.append((_pk(table, row), doc))
            if doc['revoked_at'] is not None:
                revoked_hashes.append(_text(row['secret_hash']))
        live, revoked = [i for i in pairs if i[1]['revoked_at'] is None], [i for i in pairs if i[1]['revoked_at'] is not None]
        target_live, seen = [], set()
        for owner_id, tenant_id in sorted({(d['owner_user_id'], d['tenant_id']) for _k, d in pairs}):
            page = _query(session, 'credential.list', {'owner_user_id': owner_id, 'tenant_id': tenant_id})
            if not isinstance(page, list):
                raise MigrationImportError('credential.list did not return a catalog')
            for r in page:
                if not isinstance(r, dict) or r.get('id') in seen:
                    raise MigrationImportError('credential.list catalog is invalid')
                seen.add(r['id'])
                target_live.append(((r['id'],), _credential_from_target(r)))
        target_revoked = []
        for sh in revoked_hashes:
            r = _query(session, 'credential.identify', {'secret_hash': sh})
            if not isinstance(r, dict) or 'id' not in r:
                raise MigrationImportError('revoked credential is missing on the target')
            target_revoked.append(((r['id'],), _credential_from_target(r)))
        if {i[0] for i in target_live} != {i[0] for i in live}:
            raise MigrationImportError('live credential catalogs differ')
        if {i[0] for i in target_revoked} != {i[0] for i in revoked}:
            raise MigrationImportError('revoked credential catalogs differ')
        sd, td = _digest_pairs(pairs), _digest_pairs(target_live + target_revoked)
        if sd != td or len(pairs) != len(target_live) + len(target_revoked):
            raise MigrationImportError('credential source and target digests differ')
        return len(pairs), sd

    def replay(row):
        doc = _credential_document(row)
        scope = {'owner_user_id': doc['owner_user_id'], 'tenant_id': doc['tenant_id'], 'credential_id': doc['id']}
        payload = {**scope, 'account_user_id': doc['account_user_id'], 'name': doc['name'], 'prefix': doc['prefix'],
                   'secret_hash': _text(row['secret_hash']), 'scopes': doc['scopes'], 'rate_limit_rpm': doc['rate_limit_rpm'],
                   'rate_limit_tpd': doc['rate_limit_tpd'], 'created_at': doc['created_at'], 'metadata': doc['metadata']}
        if doc['expires_at'] is not None:
            payload['expires_at'] = doc['expires_at']
        try:
            _command(session, 'credential.create', payload)
        except StorageV2Error as exc:
            if exc.code != 'database_conflict':
                raise
            identified = _query(session, 'credential.identify', {'secret_hash': payload['secret_hash']})
            if not isinstance(identified, dict) or identified.get('id') != doc['id']:
                raise MigrationImportError('credential identity already occupies the target') from exc
        if doc['last_used_at'] is not None:
            _command(session, 'credential.touch', {**scope, 'used_at': doc['last_used_at'], 'touch_if_before': doc['last_used_at']})
        if doc['disabled'] and doc['revoked_at'] is None:
            _command(session, 'credential.update', {**scope, 'updates': {'disabled': True}})
        if doc['revoked_at'] is not None:
            _command(session, 'credential.revoke', {**scope, 'revoked_at': doc['revoked_at']})

    _run_prefix_domain(source, checkpoint, 'credentials', table, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
                       verify_fn=verify, replay_fn=replay, resume_err='resumed credential target no longer matches progress')


def _import_providers(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('providers')

    def verify_one(doc):
        obs = _query(session, 'provider.get', {'owner_user_id': doc['owner_user_id'], 'tenant_id': doc['tenant_id'], 'provider_id': doc['id']})
        if not isinstance(obs, dict) or 'api_key_ciphertext' not in obs or _provider_document(obs) != doc:
            raise MigrationImportError('provider source and target catalogs differ')

    def verify(until, complete):
        pairs = [(_pk(table, r), _provider_document(r)) for r in _scan(source, table, until=until, complete=complete)]
        for _k, doc in pairs:
            verify_one(doc)
        if complete:
            listed, seen = [], set()
            for owner_id, tenant_id in sorted({(d['owner_user_id'], d['tenant_id']) for _k, d in pairs}):
                page = _query(session, 'provider.list', {'owner_user_id': owner_id, 'tenant_id': tenant_id})
                if not isinstance(page, list) or len(page) > 32:
                    raise MigrationImportError('provider.list did not return a catalog')
                for r in page:
                    if not isinstance(r, dict) or not isinstance(r.get('id'), str) or r['id'] in seen or 'api_key_ciphertext' in r:
                        raise MigrationImportError('provider.list catalog is invalid')
                    seen.add(r['id'])
                    listed.append(r)
            if {r['id'] for r in listed} != {d['id'] for _k, d in pairs}:
                raise MigrationImportError('provider source and target catalogs differ')
        return len(pairs), _digest_pairs(pairs)

    def replay(row):
        doc = _provider_document(row)
        scope = {'owner_user_id': doc['owner_user_id'], 'tenant_id': doc['tenant_id'], 'provider_id': doc['id']}
        try:
            _command(session, 'provider.create', {**scope, **{k: doc[k] for k in ('name', 'base_url', 'api_key_ciphertext', 'key_hint', 'models', 'extra_headers', 'thinking_format', 'created_at')}})
        except StorageV2Error as exc:
            if exc.code != 'database_conflict':
                raise
            obs = _query(session, 'provider.get', scope)
            if not isinstance(obs, dict) or obs.get('id') != doc['id']:
                raise MigrationImportError('provider identity already occupies the target') from exc
        _command(session, 'provider.update', {**scope, 'updated_at': doc['updated_at'], 'updates': {k: doc[k] for k in ('name', 'base_url', 'api_key_ciphertext', 'key_hint', 'models', 'extra_headers', 'thinking_format', 'disabled')}})
        if doc['last_used_at'] is not None:
            _command(session, 'provider.touch', {**scope, 'used_at': doc['last_used_at']})
        verify_one(doc)

    _run_prefix_domain(source, checkpoint, 'providers', table, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
                       verify_fn=verify, replay_fn=replay, resume_err='resumed provider target no longer matches progress')


def _reject_managed_record_namespace(namespace: str) -> None:
    if namespace in _MANAGED_EXCLUDED_NS or namespace.startswith(_MANAGED_EXCLUDED_PFX):
        raise MigrationImportError('record namespace requires a dedicated domain importer')


def _preflight_managed_record_namespaces(source: SQLiteMigrationSource) -> None:
    for row in _scan(source, _plan_table('records')):
        if row['namespace'] not in ('task_results', 'model.continuation.v1') + _PAPER_BUDGET_NAMESPACES:
            _reject_managed_record_namespace(_text(row['namespace']))


def _verify_record(source_document: dict[str, Any], session: OfflineMigrationSession) -> None:
    if _query(session, 'migration.record.get', {'namespace': source_document['namespace'], 'key': source_document['key']}) != source_document:
        raise MigrationImportError('record source and target catalogs differ')


def _verify_record_catalog(source: SQLiteMigrationSource, session: OfflineMigrationSession) -> int:
    table, count = _plan_table('records'), 0
    for ident in _iter_record_catalog(session, 'migration record'):
        ns, key = ident['namespace'], ident['key']
        if ns in (retired.NAMESPACE, retired_large.NAMESPACE):
            continue
        row = _point(source, table, (ns, key))
        if row is None:
            raise MigrationImportError('record source and target catalogs differ: extra target key')
        doc = _record_document(row)
        if doc['namespace'] == 'task_results':
            raise MigrationImportError('task result target key is outside the generic record catalog')
        if doc['namespace'] == 'model.continuation.v1':
            raise MigrationImportError('continuation target key is outside the generic record catalog')
        _reject_managed_record_namespace(doc['namespace'])
        _verify_record(doc, session)
        count += 1
    return count


def _import_records(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('records')
    excluded = ('task_results', 'model.continuation.v1') + _PAPER_BUDGET_NAMESPACES
    prep_base = {
        'max_entity_key_bytes': MAX_ENTITY_KEY_BYTES, 'reject_dedicated': True,
        'excluded_namespaces': list(_MANAGED_EXCLUDED_NS), 'excluded_prefixes': list(_MANAGED_EXCLUDED_PFX),
    }

    def verify_prefix(until, complete):
        rows, digest = 0, hashlib.sha256(b'tofu-db.record-snapshot-chain.v1').hexdigest()
        for row in _scan(source, table, until=until, complete=complete):
            if row['namespace'] in excluded:
                continue
            res = _imp_call('migration.import.prepare_record', {**prep_base, 'row': _wire_row(row), 'previous_digest': digest})
            _verify_record(res['document'], session)
            digest, rows = res['next_digest'], rows + 1
        if complete and _verify_record_catalog(source, session) != rows:
            raise MigrationImportError('record source and target catalogs differ')
        return rows, digest

    def replay_chain(row, digest):
        res = _imp_call('migration.import.prepare_record', {**prep_base, 'row': _wire_row(row), 'previous_digest': digest})
        doc = res['document']
        _command(session, 'migration.record.restore', doc)
        _verify_record(doc, session)
        return res['next_digest']

    def check_final(rows):
        if _verify_record_catalog(source, session) != rows:
            raise MigrationImportError('record source and target catalogs differ')

    _run_chained_domain(
        source, checkpoint, 'records', table, chain_seed='tofu-db.record-snapshot-chain.v1',
        batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        verify_prefix_fn=verify_prefix, replay_fn=lambda r: r, replay_chain_fn=replay_chain,
        resume_err='resumed record target no longer matches progress',
        diff_err='record source and target catalogs differ',
        before_loop_fn=lambda: _verify_record_catalog(source, session),
        skip_row_fn=lambda r: r['namespace'] in excluded, final_catalog_fn=check_final,
    )


# ── Task results, continuations, paper budgets, egress, daily cost, rate limit

def _task_result_catalog(session: OfflineMigrationSession, name: str) -> Iterator[str]:
    return _scan_catalog(session, 'migration.task.result.scan', label='task result', prefix=name + ':',
                         cursor_mode='hex', key_field='task_id', allowed_fields={'task_id'}, payload_extra={'table': name}, inclusive_repeat=True)


def _task_result_status(doc: dict[str, Any]) -> str:
    s = _json_load(doc['value_json']).get('status')
    return s if isinstance(s, str) else ''


def _task_result_experiment(doc: dict[str, Any]) -> str:
    md = _json_load(doc['value_json']).get('metadata')
    out = md.get('costExperiment') if isinstance(md, dict) else None
    eid = (out.get('experimentId') or out.get('experiment_id')) if isinstance(out, dict) and out else None
    return eid if isinstance(eid, str) and eid else ''


def _import_task_results(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table, owner = _plan_table('task_results'), _session_owner(session)

    def verify_one(doc):
        if _query(session, 'migration.task.result.get', {'task_id': doc['task_id']}) != _task_result_canonical(doc):
            raise MigrationImportError('task result source and target snapshots differ')

    def verify_catalogs(*, complete: bool):
        docs = {d['task_id']: d for r in (_scan(source, table) if complete else ()) if r['namespace'] == 'task_results' for d in (_task_result_document(r, default_owner=owner),)}
        owned = [d for d in docs.values() if d['owner_user_id'] == owner]
        if complete and len(owned) != len(docs):
            raise MigrationImportError('task result snapshots belong to owners outside the operator scope')
        for name in ('headers', 'summaries', 'live', 'cost_index'):
            ids = list(_task_result_catalog(session, name))
            if len(ids) != len(set(ids)):
                raise MigrationImportError('task result catalog repeated an identity')
            if complete:
                exp = len(owned) if name in ('headers', 'summaries') else (sum(_task_result_status(d) in ('pending', 'running') for d in owned) if name == 'live' else sum(bool(_task_result_experiment(d)) for d in owned))
                if len(ids) != exp:
                    raise MigrationImportError('task result catalog count differs')
                continue
            for tid in ids:
                row = _point(source, table, ('task_results', tid))
                if row is None:
                    raise MigrationImportError('task result catalog contains an extra task')
                doc = _task_result_document(row, default_owner=owner)
                if doc['owner_user_id'] != owner:
                    raise MigrationImportError('task result catalog owner differs')
                if name == 'live' and _task_result_status(doc) not in ('pending', 'running'):
                    raise MigrationImportError('task result live catalog is stale')
                if name == 'cost_index' and not _task_result_experiment(doc):
                    raise MigrationImportError('task result cost catalog is stale')
                verify_one(doc)

    def build_owned(row):
        doc = _task_result_document(row, default_owner=owner)
        if doc['owner_user_id'] != owner:
            raise MigrationImportError('task result snapshots belong to owners outside the operator scope')
        return doc

    def verify(until, complete):
        rows, digest = 0, hashlib.sha256(b'tofu-db.task-results.snapshot-chain.v1').hexdigest()
        for row in _scan(source, table, until=until, complete=complete):
            if row['namespace'] != 'task_results':
                continue
            doc = build_owned(row)
            verify_one(doc)
            digest, rows = _record_chain(digest, doc), rows + 1
        if complete:
            verify_catalogs(complete=True)
        return rows, digest

    def replay(row):
        doc = build_owned(row)
        _command(session, 'migration.task.result.restore', doc)
        verify_one(doc)

    _run_prefix_domain(
        source, checkpoint, 'task_results', table, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        verify_fn=verify, replay_fn=replay, resume_err='resumed task result target no longer matches progress',
        preflight_fn=lambda: [build_owned(r) for r in _scan(source, table) if r['namespace'] == 'task_results'],
        before_loop_fn=lambda: verify_catalogs(complete=False), skip_row_fn=lambda r: r['namespace'] != 'task_results',
        allow_missing_table_short_circuit=False,
    )


def _verify_continuation(source_document: dict[str, Any], session: OfflineMigrationSession) -> None:
    obs = _query(session, 'migration.continuation.get', {'record_key': source_document['key']})
    if not isinstance(obs, dict) or set(obs) != {'record_key', 'value_json', 'version', 'updated_at_ms'}:
        raise MigrationImportError('continuation snapshot shape differs')
    exp_val = _continuation_restore_payload(source_document)['value_json'] if isinstance(obs['value_json'], str) else _json_load(source_document['value_json'])
    if obs != {'record_key': source_document['key'], 'value_json': exp_val, 'version': source_document['version'], 'updated_at_ms': source_document['updated_at_ms']}:
        raise MigrationImportError('continuation source and target snapshots differ')


def _import_continuations(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('continuation')

    def verify_cat() -> int:
        cursor, count = None, 0
        while True:
            page = _query(session, 'migration.continuation.scan', {} if cursor is None else {'cursor': cursor})
            if not isinstance(page, dict) or not isinstance(page.get('rows'), list) or len(page['rows']) > OPERATOR_SESSION['maximumCatalogPageRows']:
                raise MigrationImportError('invalid migration continuation catalog page')
            for ident in page['rows']:
                if not isinstance(ident, dict) or set(ident) != {'record_key'} or not isinstance(ident['record_key'], str):
                    raise MigrationImportError('invalid migration continuation catalog identity')
                row = _point(source, table, ('model.continuation.v1', ident['record_key']))
                if row is None:
                    raise MigrationImportError('continuation source and target catalogs differ: extra target key')
                _verify_continuation(_record_document(row), session)
                count += 1
            following = page.get('cursor')
            if following is None:
                return count
            if not page['rows'] or not isinstance(following, str) or following == cursor:
                raise MigrationImportError('migration continuation cursor did not advance')
            cursor = following

    def check_cat(rows: int) -> None:
        if verify_cat() != rows:
            raise MigrationImportError('continuation source and target catalogs differ')

    _run_verified_chained(
        source, session, checkpoint, 'continuation', table, seed='tofu-db.continuation-snapshot-chain.v1',
        label='continuation', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_record_document, restore_op='migration.continuation.restore',
        restore_payload=_continuation_restore_payload, verify_one=lambda d: _verify_continuation(d, session),
        check_catalog=check_cat, before_loop_fn=verify_cat, final_catalog_fn=check_cat,
        skip_row_fn=lambda r: r['namespace'] != 'model.continuation.v1',
        diff_err='continuation source and target catalogs differ',
    )


def _import_paper_budget(source, session, checkpoint, domain_name, *, batch_rows, after_verified_prefix) -> None:
    namespace, restore_op, get_op = _PAPER_BUDGET_DOMAINS[domain_name]

    def verify_one(doc):
        obs = _query(session, get_op, {'record_key': doc['key']})
        if not isinstance(obs, dict):
            raise MigrationImportError('paper budget source and target snapshots differ')
        exp_val, obs_val = _json_load(doc['value_json']), _json_load(obs.get('value_json'))
        if domain_name == 'paper_document_budget' and isinstance(exp_val, dict):
            exp_val = {'count': exp_val.get('count', 0), 'associations': exp_val.get('associations', 0)}
        if obs.get('record_key') != doc['key'] or obs_val != exp_val or obs.get('version') != doc['version'] or obs.get('updated_at_ms') != doc['updated_at_ms']:
            raise MigrationImportError('paper budget source and target snapshots differ')

    def check_cat(rows: int) -> None:
        if rows > 1:
            raise MigrationImportError('paper budget source holds divergent ledger rows')
        if rows == 0 and _query(session, get_op, {'record_key': 'capacity'}) is not None:
            raise MigrationImportError('paper budget target holds a ledger the source does not')

    _run_verified_chained(
        source, session, checkpoint, domain_name, _plan_table(domain_name), seed='tofu-db.paper-budget-snapshot-chain.v1',
        label='paper budget', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_record_document, restore_op=restore_op,
        restore_payload=lambda d: {'record_key': d['key'], 'value_json': d['value_json'], 'version': d['version'], 'updated_at_ms': d['updated_at_ms']},
        verify_one=verify_one, check_catalog=check_cat, skip_row_fn=lambda r: r['namespace'] != namespace,
    )


def _import_desktop_egress(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table, owner = _plan_table('desktop_egress'), _session_owner(session)

    def verify_one(doc):
        if _query(session, 'migration.desktop.egress.get', {}) != doc:
            raise MigrationImportError('desktop egress source and target snapshots differ')

    def check_cat(rows: int) -> None:
        page = _query(session, 'migration.desktop.egress.scan', {})
        if not isinstance(page, dict) or not isinstance(page.get('rows'), list) or len(page['rows']) > OPERATOR_SESSION['maximumCatalogPageRows'] or page.get('cursor') is not None:
            raise MigrationImportError('invalid desktop egress catalog page')
        if len(page['rows']) != rows:
            raise MigrationImportError('desktop egress source and target catalogs differ')
        for ident in page['rows']:
            if set(ident) != {'owner_user_id'}:
                raise MigrationImportError('invalid desktop egress catalog identity')
            if ident['owner_user_id'] != owner:
                raise MigrationImportError('desktop egress catalog owner differs')
            row = _point(source, table, (owner,))
            if row is None:
                raise MigrationImportError('desktop egress target holds a row the source does not')
            verify_one(_desktop_egress_document(row))

    _run_verified_chained(
        source, session, checkpoint, 'desktop_egress', table, seed='tofu-db.desktop-egress-snapshot-chain.v1',
        label='desktop egress', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_desktop_egress_document, restore_op='migration.desktop.egress.restore',
        verify_one=verify_one, check_catalog=check_cat,
        precheck=_owner_precheck(owner, 'owner_user_id', 'desktop egress snapshots belong to owners outside the operator scope'),
    )


def _import_daily_cost(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table, owner = _plan_table('daily_cost'), _session_owner(session)

    def verify_one(doc):
        obs = _query(session, 'migration.daily.cost.get', {'date': doc['date']})
        if not isinstance(obs, dict) or obs.get('date') != doc['date'] or float(obs.get('cost')) != doc['cost'] or obs.get('conversations') != doc['conversations'] or obs.get('computed_at') != doc['computed_at']:
            raise MigrationImportError('daily cost source and target snapshots differ')

    def check_cat(rows: int) -> None:
        seen = 0
        for date in _scan_catalog(session, 'migration.daily.cost.scan', label='daily cost', prefix='daily_cost:', key_field='date', allowed_fields={'date'}):
            row = _point(source, table, (owner, date))
            if row is None:
                raise MigrationImportError('daily cost target holds a date the source does not')
            verify_one(_daily_cost_document(row))
            seen += 1
        if seen != rows:
            raise MigrationImportError('daily cost source and target catalogs differ')

    _run_verified_chained(
        source, session, checkpoint, 'daily_cost', table, seed='tofu-db.daily-cost-snapshot-chain.v1',
        label='daily cost', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_daily_cost_document, restore_op='migration.daily.cost.restore',
        verify_one=verify_one, check_catalog=check_cat,
        precheck=_owner_precheck(owner, 'user_id', 'daily cost snapshots belong to owners outside the operator scope'),
    )


def _import_rate_limit_events(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('rate_limit_events')

    def verify_one(doc):
        obs = _query(session, 'migration.rate.limit.event.get', {'event_id': doc['event_id']})
        if not isinstance(obs, dict) or any(obs.get(f) != doc[f] for f in ('event_id', 'endpoint', 'client_key', 'occurred_at_ms', 'expires_at_ms')):
            raise MigrationImportError('rate limit source and target snapshots differ')

    def check_cat(rows: int) -> None:
        seen = 0
        for eid in _scan_catalog(session, 'migration.rate.limit.event.scan', label='rate limit', prefix='rate_limit:', key_field='event_id', allowed_fields={'event_id'}):
            row = _point(source, table, (eid,))
            if row is None:
                raise MigrationImportError('rate limit target holds an event the source does not')
            verify_one(_rate_limit_document(row))
            seen += 1
        if seen != rows:
            raise MigrationImportError('rate limit source and target catalogs differ')

    _run_verified_chained(
        source, session, checkpoint, 'rate_limit_events', table, seed='tofu-db.rate-limit-event-snapshot-chain.v1',
        label='rate limit', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_rate_limit_document, restore_op='migration.rate.limit.event.restore',
        verify_one=verify_one, check_catalog=check_cat,
    )


# ── Queue, autopilot, timers, scheduler, worker jobs ─────────────────────────

def _import_simple_owner_domain(
    source, session, checkpoint, domain: str, *, table: dict[str, Any], seed: bytes, label: str,
    build_fn, restore_op: str, get_op: str, get_key_fn, scan_op: str, scan_prefix: str,
    scan_key_field: str, scan_fields: set[str], extract_id_fn, extra_err: str,
    verify_fn=None, after_verified_prefix: AfterVerified | None,
) -> None:
    owner, rows, digest = _session_owner(session), 0, hashlib.sha256(seed).hexdigest()

    def check(doc):
        if verify_fn is not None:
            verify_fn(doc, owner)
        elif _query(session, get_op, get_key_fn(doc)) != doc:
            raise MigrationImportError(f'{label} source and target snapshots differ')

    for row in _scan(source, table):
        doc = build_fn(row, owner)
        _command(session, restore_op, doc)
        check(doc)
        digest, rows = _record_chain(digest, doc), rows + 1
    cat_rows = 0
    for item in _scan_catalog(session, scan_op, label=label, prefix=scan_prefix, key_field=scan_key_field, allowed_fields=scan_fields):
        row = _point(source, table, (extract_id_fn(item),))
        if row is None:
            raise MigrationImportError(extra_err)
        check(build_fn(row, owner))
        cat_rows += 1
    if cat_rows != rows:
        raise MigrationImportError(f'{label} source and target catalogs differ')
    _publish_composite(checkpoint, domain, rows=rows, digest=digest, resume_err=f'resumed {label} verification differs', after_verified_prefix=after_verified_prefix)


def _import_parent_with_polls(
    source, session, checkpoint, domain: str, *, parent_tname: str, poll_tname: str, seed: bytes,
    parent_label: str, poll_label: str, fk_name: str, build_parent, build_poll,
    parent_ops: tuple[str, str, str, str], poll_ops: tuple[str, str, str], after_verified_prefix: AfterVerified | None,
) -> None:
    owner = _session_owner(session)
    ptable, ltable = _plan_table(domain, parent_tname), _plan_table(domain, poll_tname)
    p_restore, p_get, p_scan, p_prefix = parent_ops
    l_restore, l_get, l_scan = poll_ops
    rows, digest, restored, polls_by_parent = 0, hashlib.sha256(seed).hexdigest(), set(), {}
    for row in _scan(source, ptable):
        doc = build_parent(row, owner)
        _command(session, p_restore, {'document': doc, 'updated_at_ms': 1})
        obs = _query(session, p_get, {'id': doc['id']})
        if not isinstance(obs, dict) or obs.get('document') != doc:
            raise MigrationImportError(f'{parent_label} source and target snapshots differ')
        restored.add(doc['id'])
        digest, rows = _record_chain(digest, doc), rows + 1
    for row in _scan(source, ltable):
        poll_id, parent_id, doc = build_poll(row)
        if parent_id not in restored:
            raise MigrationImportError(f'{poll_label} references a parent outside the operator scope')
        expected = {**doc, 'id': poll_id, fk_name: parent_id}
        _command(session, l_restore, {fk_name: parent_id, 'id': poll_id, 'poll': doc})
        obs = _query(session, l_get, {fk_name: parent_id, 'id': poll_id})
        if not isinstance(obs, dict) or obs.get('poll') != expected:
            raise MigrationImportError(f'{poll_label} source and target snapshots differ')
        digest, rows = _record_chain(digest, expected), rows + 1
        polls_by_parent.setdefault(parent_id, []).append(poll_id)
    cat_rows = 0
    for pid in _scan_catalog(session, p_scan, label=parent_label, prefix=p_prefix, key_field='id', allowed_fields={'id'}):
        row = _point(source, ptable, (pid,))
        if row is None:
            raise MigrationImportError(f'{parent_label} target holds a row the source does not')
        obs = _query(session, p_get, {'id': pid})
        if not isinstance(obs, dict) or obs.get('document') != build_parent(row, owner):
            raise MigrationImportError(f'{parent_label} source and target snapshots differ')
        cat_rows += 1
        if list(_scan_catalog(session, l_scan, label=poll_label, cursor_mode='int', key_field='id', allowed_fields={'id'}, payload_extra={fk_name: pid})) != sorted(polls_by_parent.get(pid, [])):
            raise MigrationImportError(f'{poll_label} source and target catalogs differ')
    if cat_rows != len(restored):
        raise MigrationImportError(f'{parent_label} source and target catalogs differ')
    _publish_composite(checkpoint, domain, rows=rows, digest=digest, resume_err=f'resumed {parent_label} verification differs', after_verified_prefix=after_verified_prefix)


def _import_worker_jobs(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    table = dict(_plan_table('worker_jobs'))
    cols = source.table_columns(table['name']) if table['name'] in source.tables else ()
    table['columns'] = [*table['columns'], *(f for f in table['optionalColumns'] if f in cols)]

    def verify_job(doc, owner):
        if _query(session, 'migration.worker.job.get', {'task_id': doc['task_id']}) != {**doc, 'user_id': owner}:
            raise MigrationImportError('worker job source and target snapshots differ')

    _import_simple_owner_domain(
        source, session, checkpoint, 'worker_jobs', table=table, seed=b'tofu-db.worker-job-snapshot-chain.v1',
        label='worker job', build_fn=_worker_job_document, restore_op='migration.worker.job.restore',
        get_op='migration.worker.job.get', get_key_fn=lambda d: {'task_id': d['task_id']},
        scan_op='migration.worker.job.scan', scan_prefix='worker_job:', scan_key_field='idempotency_key',
        scan_fields={'task_id', 'idempotency_key'}, extract_id_fn=lambda r: r['task_id'],
        extra_err='worker job target holds a job the source does not', verify_fn=verify_job, after_verified_prefix=after_verified_prefix,
    )


# ── Billing, orchestration, swarm, integration, paper, knowledge ─────────────

def _billing_catalog(session: OfflineMigrationSession, name: str) -> Iterator[Any]:
    return _scan_catalog(session, 'migration.billing.scan', label='billing', prefix=name + ':', cursor_mode='hex', payload_extra={'table': name}, allow_list_rows=True)


def _import_billing(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    def import_one(name: str) -> tuple[int, str]:
        table, domain = _plan_table('billing', 'billing_' + name), 'billing.' + name

        def verify_row(doc):
            if _query(session, 'migration.billing.get', {'table': name, 'id': doc['user_id'] if name == 'wallets' else doc['id']}) != doc:
                raise MigrationImportError('billing source and target snapshots differ')

        def verify_cat() -> int:
            rows = 0
            for ident in _billing_catalog(session, name):
                if set(ident) != {'id'} or not isinstance(ident['id'], str):
                    raise MigrationImportError('invalid billing catalog identity')
                row = _point(source, table, (ident['id'],))
                if row is None:
                    raise MigrationImportError('billing target contains an extra primary record')
                verify_row(_billing_document(name, row))
                rows += 1
            return rows

        def check_cat(rows: int) -> None:
            if verify_cat() != rows:
                raise MigrationImportError('billing primary catalog count differs')

        return _run_verified_chained(
            source, session, checkpoint, domain, table, seed='tofu-db.' + domain + '.snapshot.v1',
            label='billing', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
            build_fn=lambda r: _billing_document(name, r), restore_op='migration.billing.restore',
            restore_payload=lambda d: {'table': name, 'document': d}, verify_one=verify_row,
            check_catalog=check_cat, before_loop_fn=verify_cat, final_catalog_fn=check_cat,
            resume_err='resumed billing prefix differs', diff_err='billing primary catalog count differs',
        )

    summaries = {n: import_one(n) for n in ('wallets', 'ledger')}
    ltable = _plan_table('billing', 'billing_ledger')
    eligible = sum(bool(r['ref_type'] and r['ref_id']) for r in _scan(source, ltable))
    for iname, count in (('id_claims', summaries['ledger'][0]), ('time_index', summaries['ledger'][0]), ('idempotency', eligible)):
        found = 0
        for ident in _billing_catalog(session, iname):
            if set(ident) != {'id'} or not isinstance(ident['id'], str):
                raise MigrationImportError('invalid billing index identity')
            row = source.point(ltable['name'], ltable['columns'], ltable['keys'], (ident['id'],))
            if row is None or (iname == 'idempotency' and not (row['ref_type'] and row['ref_id'])):
                raise MigrationImportError('billing index has an extra target')
            found += 1
        if found != count:
            raise MigrationImportError('billing index count differs')
    for row in _billing_catalog(session, 'aggregates'):
        exp = source.billing_aggregate(_text(row.get('user_id')))
        if exp['count'] == 0 or row != {'user_id': row['user_id'], **exp}:
            raise MigrationImportError('billing aggregate differs from source')
    for iname in ('reserves', 'reserve_age'):
        for row in _billing_catalog(session, iname):
            user, ref = _text(row.get('user_id')), _text(row.get('ref_id'))
            exp = source.billing_aggregate(user, ref)
            if exp.pop('count') == 0 or row != {'user_id': user, 'ref_id': ref, **exp} or (iname == 'reserve_age' and (exp['held_micro'] <= 0 or exp['last_reserve_ts'] <= 0)):
                raise MigrationImportError('billing reserve evidence differs from source')
    _publish_composite(checkpoint, 'billing', rows=sum(v[0] for v in summaries.values()), digest=hashlib.sha256(_canonical(summaries)).hexdigest(),
                       resume_err='resumed billing verification differs', after_verified_prefix=after_verified_prefix)


def _import_orchestration(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    owner, rows, digest, restored_runs = _session_owner(session), 0, hashlib.sha256(b'tofu-db.orchestration-snapshot-chain.v1').hexdigest(), set()
    for tname, bfn, rop, gop, gkey, err in (
        ('orchestration_definitions', lambda r: _orchestration_definition_document(r, owner), 'migration.orchestration.definition.restore', 'migration.orchestration.definition.get', lambda d: {'id': d['id'], 'tenant_label': d['tenant_label']}, 'orchestration definition source and target differ'),
        ('orchestration_runs', lambda r: _orchestration_run_document(source, r, owner), 'migration.orchestration.run.restore', 'migration.orchestration.run.get', lambda d: {'id': d['id'], 'tenant_label': d['tenant_label']}, 'orchestration run source and target differ'),
        ('orchestration_run_events', lambda r: _orchestration_event_document(r, owner), 'migration.orchestration.event.restore', 'migration.orchestration.event.get', lambda d: {'run_id': d['run_id'], 'tenant_label': d['tenant_label'], 'sequence': d['sequence']}, 'orchestration event source and target differ'),
    ):
        for row in _scan(source, _plan_table('orchestration', tname)):
            doc = bfn(row)
            if tname == 'orchestration_run_events' and (doc['run_id'], doc['tenant_label']) not in restored_runs:
                raise MigrationImportError('orchestration event references a run outside the operator scope')
            _command(session, rop, doc)
            if _query(session, gop, gkey(doc)) != doc:
                raise MigrationImportError(err)
            if tname == 'orchestration_runs':
                restored_runs.add((doc['id'], doc['tenant_label']))
            digest, rows = _record_chain(digest, doc), rows + 1
    _publish_composite(checkpoint, 'orchestration', rows=rows, digest=digest, resume_err='resumed orchestration verification differs', after_verified_prefix=after_verified_prefix)


def _import_swarm(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    owner = _session_owner(session)
    markers = {(_text(r['swarm_key']), _text(r['agent_id'])): r for r in _scan(source, _plan_table('swarm', 'swarm_agent_checkpoint_markers'))}
    rows, digest, restored = 0, hashlib.sha256(b'tofu-db.swarm-snapshot-chain.v1').hexdigest(), set()
    for row in _scan(source, _plan_table('swarm', 'swarm_sessions')):
        doc = _swarm_session_document(row, owner)
        _command(session, 'migration.swarm.session.restore', doc)
        if _query(session, 'migration.swarm.session.get', {'swarm_key': doc['swarm_key']}) != doc:
            raise MigrationImportError('swarm session source and target differ')
        restored.add(doc['swarm_key'])
        digest, rows = _record_chain(digest, doc), rows + 1
    for row in _scan(source, _plan_table('swarm', 'swarm_agents')):
        doc = _swarm_agent_document(row, markers.pop((_text(row['swarm_key']), _text(row['agent_id'])), None))
        if doc['swarm_key'] not in restored:
            raise MigrationImportError('swarm agent references a session outside the operator scope')
        _command(session, 'migration.swarm.agent.restore', doc)
        if _query(session, 'migration.swarm.agent.get', {'swarm_key': doc['swarm_key'], 'agent_id': doc['agent_id']}) != doc:
            raise MigrationImportError('swarm agent source and target differ')
        digest, rows = _record_chain(digest, doc), rows + 1
    if markers:
        raise MigrationImportError('swarm checkpoint marker has no agent checkpoint')
    ltable = _plan_table('swarm', 'swarm_run_lifecycle')
    if ltable['name'] in source.tables:
        for row in _scan(source, ltable):
            if _int(row['owner_id']) != owner:
                continue
            doc = {'swarm_key': _text(row['swarm_key']), 'owner_id': owner, 'receipt': json.loads(_text(row['receipt_json']))}
            _command(session, 'migration.swarm.lifecycle.restore', doc)
            if _query(session, 'migration.swarm.lifecycle.get', {'run_id': doc['receipt']['identity']['run_id']}) != doc['receipt']:
                raise MigrationImportError('swarm run lifecycle source and target differ')
            digest, rows = _record_chain(digest, doc), rows + 1
    _publish_composite(checkpoint, 'swarm', rows=rows, digest=digest, resume_err='resumed swarm verification differs', after_verified_prefix=after_verified_prefix)


def _import_integration(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    owner, mtable = _session_owner(session), _plan_table('integration', 'integration_workspace_meta')
    metas = {(_text(r['project_root']), _text(r['task_id'])): r for r in _scan(source, mtable) if _int(r['user_id']) == owner} if mtable['name'] in source.tables else {}
    rows, digest = 0, hashlib.sha256(b'tofu-db.integration-snapshot-chain.v1').hexdigest()
    for row in _scan(source, _plan_table('integration', 'integration_workspaces')):
        doc = _integration_workspace_document(row, metas.get((_text(row['project_root']), _text(row['task_id']))), owner)
        _command(session, 'migration.integration.workspace.restore', doc)
        if _query(session, 'migration.integration.workspace.get', {'project_root': doc['project_root'], 'task_id': doc['task_id']}) != doc:
            raise MigrationImportError('integration workspace source and target differ')
        digest, rows = _record_chain(digest, doc), rows + 1
    for row in _scan(source, _plan_table('integration', 'integration_events')):
        doc = _integration_event_document(row, owner)
        _command(session, 'migration.integration.event.restore', doc)
        obs = _query(session, 'migration.integration.event.get', {'id': doc['id'], 'project_root': doc['project_root']})
        if obs is None or obs.get('id') != doc['id']:
            raise MigrationImportError('integration event source and target differ')
        digest, rows = _record_chain(digest, doc), rows + 1
    _publish_composite(checkpoint, 'integration', rows=rows, digest=digest, resume_err='resumed integration verification differs', after_verified_prefix=after_verified_prefix)


def _import_paper(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    owner = _session_owner(session)
    chk = _owner_precheck(owner, 'user_id', 'paper snapshots belong to owners outside the operator scope')

    def import_one(name: str) -> tuple[int, str]:
        table = _plan_table('paper', name)
        domain, restore_op, get_op, scan_op = _PAPER_TABLES[name]
        get_id = (lambda d: {'id': d['id']}) if name in ('paper_library', 'paper_notes') else (
            (lambda d: {'paper_hash': d['paper_hash'], 'lang': d['lang']}) if name in ('paper_reports', 'paper_translations')
            else (lambda d: {k: d[k] for k in ('paper_hash', 'mode', 'lang', 'voice')})
        )
        src_pk = (lambda i: (i['id'], owner)) if name == 'paper_library' else (
            (lambda i: (owner, i['paper_hash'], i['lang'])) if name in ('paper_reports', 'paper_translations')
            else ((lambda i: (owner, i['id'])) if name == 'paper_notes' else (lambda i: (owner, i['paper_hash'], i['mode'], i['lang'], i['voice'])))
        )

        def verify_row(doc):
            obs = _query(session, get_op, get_id(doc))
            if not isinstance(obs, dict) or obs != doc:
                raise MigrationImportError('paper source and target snapshots differ')

        def check_cat(rows: int) -> None:
            seen = 0
            for ident in _scan_catalog(session, scan_op, label='paper', cursor_mode='any'):
                row = _point(source, table, src_pk(ident))
                if row is None:
                    raise MigrationImportError('paper target holds a row the source does not')
                verify_row(_paper_document(name, row))
                seen += 1
            if seen != rows:
                raise MigrationImportError('paper source and target catalogs differ')

        return _run_verified_chained(
            source, session, checkpoint, domain, table, seed='tofu-db.' + name + '.snapshot-chain.v1',
            label='paper', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
            build_fn=lambda r: _paper_document(name, r), restore_op=restore_op, verify_one=verify_row,
            check_catalog=check_cat, precheck=chk, preflight_fn=lambda: [chk(r) for r in _scan(source, table)],
        )

    summaries = {n: import_one(n) for n in _PAPER_TABLES}
    _publish_composite(checkpoint, 'paper', rows=sum(v[0] for v in summaries.values()), digest=hashlib.sha256(_canonical(summaries)).hexdigest(),
                       resume_err='resumed paper verification differs', after_verified_prefix=after_verified_prefix)


def _import_knowledge(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    dtable, stable, owner = _plan_table('knowledge', 'storage_knowledge_documents'), _plan_table('knowledge', 'storage_knowledge_settings'), _session_owner(session)
    progress = _resume_or_empty(checkpoint, 'knowledge')
    settings_doc = None
    for row in (_scan(source, stable) if stable['name'] in source.tables else ()):
        if _int(row['user_id']) != owner:
            raise MigrationImportError('knowledge settings belong to owners outside the operator scope')
        settings_doc = _knowledge_settings_document(row)
    docs = []
    for row in (_scan(source, dtable) if dtable['name'] in source.tables else ()):
        if _int(row['user_id']) != owner:
            raise MigrationImportError('knowledge documents belong to owners outside the operator scope')
        docs.append(_knowledge_document_snapshot(source, owner, row))
    digest = hashlib.sha256(b'tofu-db.knowledge.snapshot-chain.v1').hexdigest()
    if settings_doc is not None:
        digest = _record_chain(digest, {'settings': settings_doc})
    for doc in docs:
        digest = _record_chain(digest, doc)
    rows = len(docs) + (1 if settings_doc is not None else 0)

    def verify_settings(doc):
        if _query(session, 'migration.knowledge.settings.get', {}) != doc:
            raise MigrationImportError('knowledge settings source and target differ')

    def verify_doc(doc):
        obs = _query(session, 'migration.knowledge.document.get', {'document_id': doc['id']})
        if not isinstance(obs, dict) or obs.get('document') != doc:
            raise MigrationImportError('knowledge document source and target differ')

    def verify_cat():
        seen = 0
        for ident in _scan_catalog(session, 'migration.knowledge.catalog.scan', label='knowledge', cursor_mode='any'):
            row = _point(source, dtable, (owner, ident.get('id')))
            if row is None:
                raise MigrationImportError('knowledge target holds a document the source does not')
            if ident.get('chunk_count') != _nonneg_int(row['chunk_count']):
                raise MigrationImportError('knowledge catalog chunk count differs')
            seen += 1
        if seen != len(docs):
            raise MigrationImportError('knowledge source and target catalogs differ')

    if progress is not None:
        if not progress['complete'] or progress['rows'] != rows or progress['sha256'] != digest:
            raise MigrationImportError('resumed knowledge target no longer matches progress')
        verify_cat()
        if settings_doc is not None:
            verify_settings(settings_doc)
        for doc in docs:
            verify_doc(doc)
        return
    if settings_doc is not None:
        _command(session, 'migration.knowledge.settings.restore', settings_doc)
        verify_settings(settings_doc)
    for doc in docs:
        _command(session, 'migration.knowledge.document.restore', {'document': doc, 'settings': settings_doc})
        verify_doc(doc)
    verify_cat()
    _publish(checkpoint, 'knowledge', cursor=[], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)


# ── Shared exact-snapshot domain driver ──────────────────────────────────────

def _import_document_domain(
    source: SQLiteMigrationSource, session: OfflineMigrationSession, checkpoint: MigrationCheckpoint, domain: str, *,
    batch_rows: int, after_verified_prefix: AfterVerified | None, table: dict[str, Any],
    build_document: Callable[[dict[str, Any]], dict[str, Any]], restore_operation: str, get_operation: str,
    get_identity: Callable[[dict[str, Any]], dict[str, Any]], scan_operation: str, cursor_label: str,
    identity_of_row: Callable[[dict[str, Any]], dict[str, Any]], point_key: Callable[[dict[str, Any]], tuple[Any, ...]],
    chain_seed: str, precheck: Callable[[dict[str, Any]], None] | None = None,
    restore_payload: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
    scan_payload_extra: dict[str, Any] | None = None, catalog_page_check: Callable[[dict[str, Any]], None] | None = None,
    restore_document: Callable[[dict[str, Any]], None] | None = None,
    verify_document: Callable[[dict[str, Any]], None] | None = None,
    verify_documents: Callable[[Iterable[dict[str, Any]]], None] | None = None,
    verify_catalog: Callable[[], None] | None = None, catalog_by_count: bool = False,
    skip_catalog_check: bool = False, catalog_extra_keys: Callable[[], frozenset[tuple[Any, ...]]] | None = None,
    restore_batch: Callable[[list[tuple[dict[str, Any], dict[str, Any]]]], None] | None = None,
    restore_batchable: Callable[[dict[str, Any]], bool] | None = None,
    restore_batch_max_rows: int = 128, restore_batch_max_bytes: int | None = None,
    document_bytes: Callable[[dict[str, Any]], int] | None = None, checkpoint_rows: int | None = None,
) -> None:
    skip_row_verify = os.environ.get('TOFU_MIGRATION_SKIP_ROW_VERIFY', '') == '1'
    progress = _resume_or_empty(checkpoint, domain)
    domain_total = source.count_rows(table['name']) if _PROGRESS_FILE is not None and table['name'] in source.tables else 0
    _progress(domain, 0 if progress is None else progress['rows'], domain_total)

    def verify(doc: dict[str, Any]) -> None:
        if verify_document is not None:
            verify_document(doc)
        elif _query(session, get_operation, get_identity(doc)) != doc:
            raise MigrationImportError(f'{domain} source and target snapshots differ')

    def verify_stream(docs: Iterable[dict[str, Any]]) -> None:
        if verify_documents is not None:
            verify_documents(docs)
        else:
            for d in docs:
                verify(d)

    def scan_source(*, until, complete):
        digest, rows = hashlib.sha256(chain_seed.encode()).hexdigest(), 0

        def docs():
            nonlocal rows, digest
            if table['name'] in source.tables:
                for row in _scan(source, table, until=until, complete=complete):
                    if precheck is not None:
                        precheck(row)
                    doc = build_document(row)
                    digest, rows = _record_chain(digest, doc), rows + 1
                    yield doc

        verify_stream(docs())
        return rows, digest

    after = None
    if progress is not None:
        rows, digest = scan_source(until=None if progress['complete'] else progress['cursor'], complete=progress['complete'])
        if rows != progress['rows'] or digest != progress['sha256']:
            raise MigrationImportError(f'resumed {domain} target no longer matches progress')
        after = progress['cursor']
    completed = bool(progress and progress['complete'])
    last: list[Any] | None = None if after is None else list(after)
    pending, rows = 0, (0 if progress is None else progress['rows'])
    digest = hashlib.sha256(chain_seed.encode()).hexdigest() if progress is None else progress['sha256']
    if table['name'] in source.tables and not completed:
        if table['name'] in _DIGEST_KEY_TABLES:
            if after is not None and len(after) != 1:
                raise MigrationImportError(f'invalid {domain} digest resume cursor')
            iterator = _digest_stream(source, table, after=None if after is None else after[0], batch_rows=batch_rows)
        else:
            iterator = source.rows(table['name'], table['columns'], table['keys'], after=after, batch_rows=batch_rows)
    else:
        iterator = ()
    checkpoint_every = checkpoint_rows or _CHECKPOINT_ROWS or batch_rows

    def account(row: dict[str, Any], doc: dict[str, Any]) -> None:
        nonlocal digest, rows, last, pending
        digest, rows, last, pending = _record_chain(digest, doc), rows + 1, list(_pk(table, row)), pending + 1
        if pending == checkpoint_every:
            _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
        _progress(domain, rows, domain_total)

    batch: list[tuple[dict[str, Any], dict[str, Any]]] = []
    batch_bytes = 0

    def flush_batch() -> None:
        nonlocal batch_bytes
        if not batch:
            return
        restore_batch(batch)
        if verify_documents is not None:
            verify_documents(d for _r, d in batch)
            for brow, bdoc in batch:
                account(brow, bdoc)
        else:
            for brow, bdoc in batch:
                if not skip_row_verify:
                    verify(bdoc)
                account(brow, bdoc)
        batch.clear()
        batch_bytes = 0

    for row in iterator:
        if precheck is not None:
            precheck(row)
        doc = build_document(row)
        if restore_batch is not None and (restore_batchable is None or restore_batchable(doc)):
            dsize = document_bytes(doc) if document_bytes is not None else 0
            if batch and restore_batch_max_bytes is not None and document_bytes is not None and batch_bytes + dsize > restore_batch_max_bytes:
                flush_batch()
            batch.append((row, doc))
            batch_bytes += dsize
            if len(batch) >= restore_batch_max_rows:
                flush_batch()
            continue
        if batch:
            flush_batch()
        if restore_document is not None:
            restore_document(doc)
        else:
            _command(session, restore_operation, doc if restore_payload is None else restore_payload(doc))
        if not skip_row_verify or verify_documents is not None:
            verify_stream((doc,))
        account(row, doc)
    flush_batch()

    seen, extras_seen, cursor = 0, set(), None
    extra_keys = frozenset() if catalog_extra_keys is None else frozenset(catalog_extra_keys())
    while not skip_catalog_check:
        page = _query(session, scan_operation, {'cursor': cursor, **(scan_payload_extra or {})})
        if not isinstance(page, dict) or not isinstance(page.get('rows'), list) or len(page['rows']) > OPERATOR_SESSION['maximumCatalogPageRows']:
            raise MigrationImportError(f'invalid {domain} catalog page')
        if catalog_page_check is not None:
            catalog_page_check(page)

        def cat_docs():
            nonlocal seen
            for ident in page['rows']:
                key = point_key(identity_of_row(ident))
                if catalog_by_count:
                    if key in extra_keys:
                        extras_seen.add(key)
                    else:
                        seen += 1
                    continue
                srow = _point(source, table, key)
                if srow is None:
                    if key in extra_keys:
                        extras_seen.add(key)
                        continue
                    raise MigrationImportError(f'{domain} target holds a row the source does not')
                yield build_document(srow)
                seen += 1

        verify_stream(cat_docs())
        following = page.get('cursor')
        if following is None:
            break
        if not page['rows'] or not isinstance(following, str) or not following.startswith(cursor_label) or following == cursor:
            raise MigrationImportError(f'{domain} catalog cursor did not advance')
        cursor = following
    if not skip_catalog_check and (seen != rows or extras_seen != set(extra_keys)):
        raise MigrationImportError(f'{domain} source and target catalogs differ')
    final_rows, final_digest = scan_source(until=None, complete=True)
    if final_rows != rows or final_digest != digest:
        raise MigrationImportError(f'{domain} source and target snapshots differ')
    if verify_catalog is not None:
        verify_catalog()
    _publish(checkpoint, domain, cursor=last or [], rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)
    _progress(domain, rows, domain_total, complete=True)


# ── Attempts, events, receipts, transcripts, archives, artifacts, misc ───────

def _attempt_event_source_chunks(source, metadata):
    return source.blob_chunks('storage_attempt_events', 'payload_json', ('attempt_id', 'sequence'), (metadata['attempt_id'], metadata['sequence']), maximum_bytes=MAX_ATTEMPT_EVENT_DOCUMENT_BYTES)


def _attempt_event_manifest(source, row):
    md = {**{k: _text(row[k]) for k in ('attempt_id', 'conversation_id', 'turn_id', 'type')},
          **{k: _nonneg_int(row[k]) for k in ('sequence', 'projection_revision', 'created_at')}, 'event_json': ''}
    if not md['sequence'] or not md['created_at']:
        raise MigrationImportError('attempt event sequence and timestamp must be positive')
    digest, size = hashlib.sha256(), 0
    for chunk in _attempt_event_source_chunks(source, md):
        digest.update(chunk)
        size += len(chunk)
    return {'snapshot': md, 'event_bytes': size, 'sha256': digest.hexdigest()}


def _require_attempt_source_owner(source, session, row):
    evidence, conv = [], row['conversation_id']
    for tname, cols, keys, key, check_conv in (
        ('storage_conversations', ['user_id'], ['id', 'user_id'], (conv, session.owner_id), False),
        ('storage_conversation_turns', ['user_id', 'conversation_id'], ['turn_id'], (row['turn_id'],), True),
        ('storage_conversation_trash', ['user_id'], ['conversation_id', 'user_id'], (conv, session.owner_id), False),
        ('storage_turn_tombstones', ['user_id'], ['conversation_id', 'turn_id'], (conv, row['turn_id']), False),
    ):
        if tname in source.tables:
            found = source.point(tname, cols, keys, key)
            if found is not None:
                if check_conv and found['conversation_id'] != conv:
                    raise MigrationImportError('attempt source Turn conversation differs')
                evidence.append(found['user_id'])
    if not evidence or any(_int(o) != session.owner_id for o in evidence):
        raise MigrationImportError('attempt source owner is outside or missing from the operator scope')


def _import_attempt_events(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    def precheck(row):
        attempt = _point(source, _plan_table('attempts'), (row['attempt_id'],))
        if attempt is None or any(attempt[k] != row[k] for k in ('conversation_id', 'turn_id')):
            raise MigrationImportError('attempt event parent is missing or differs')
        _require_attempt_source_owner(source, session, attempt)

    def inline_json(manifest):
        md = manifest['snapshot']
        encoded = b''.join(_attempt_event_source_chunks(source, md))
        if len(encoded) != manifest['event_bytes'] or hashlib.sha256(encoded).hexdigest() != manifest['sha256']:
            raise MigrationImportError('event source bytes changed')
        try:
            return md, encoded.decode('utf-8')
        except UnicodeDecodeError as exc:
            raise MigrationImportError('event source is not UTF-8') from exc

    def restore(manifest):
        md = manifest['snapshot']
        if manifest['event_bytes'] <= MAX_SOURCE_CHUNK_BYTES:
            md, ev_json = inline_json(manifest)
            _command(session, 'migration.attempt.event.restore', {**md, 'event_json': ev_json})
            return
        _command(session, 'migration.attempt.event.upload.begin', manifest)
        try:
            offset = 0
            for chunk in _attempt_event_source_chunks(source, md):
                _command(session, 'migration.attempt.event.upload.append', {'offset': offset, 'hex': chunk.hex()})
                offset += len(chunk)
            _command(session, 'migration.attempt.event.upload.finish', {})
        except BaseException:
            try:
                _command(session, 'migration.attempt.event.upload.abort', {})
            except Exception as abort_exc:
                logger.debug('attempt event upload abort failed: %s', abort_exc)
            raise

    def verify(manifest):
        md = manifest['snapshot']
        obs = _query(session, 'migration.attempt.event.chunk', {'attempt_id': md['attempt_id'], 'sequence': md['sequence'], 'offset': 0})
        if not isinstance(obs, dict) or obs.get('snapshot') != md or obs.get('event_bytes') != manifest['event_bytes'] or obs.get('sha256') != manifest['sha256']:
            raise MigrationImportError('attempt event bytes or metadata differ')

    table = _plan_table('attempt_events')
    _import_document_domain(
        source, session, checkpoint, 'attempt_events', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table={**table, 'columns': [c for c in table['columns'] if c != 'payload_json']},
        build_document=lambda r: _attempt_event_manifest(source, r),
        restore_operation='migration.attempt.event.restore', get_operation='migration.attempt.event.get',
        get_identity=lambda r: {}, scan_operation='migration.attempt.event.scan', cursor_label='attempt_events:',
        identity_of_row=lambda r: r, point_key=lambda r: (_text(r['attempt_id']), _nonneg_int(r['sequence'])),
        chain_seed='tofu-db.attempt-event-manifest-chain.v2', precheck=precheck, restore_document=restore, verify_document=verify,
        verify_documents=lambda ms: _verify_in_batches(
            session, 'migration.attempt.event.verify_batch', ms, max_rows=_STORAGE_EVENT_BATCH_MAX_ROWS,
            int_fields=['sequence'], error_message='attempt event bytes or metadata differ',
            make_row=lambda m: {**{k: v for k, v in m['snapshot'].items() if k != 'event_json'}, 'event_bytes': m['event_bytes'], 'sha256': m['sha256']},
            make_expected=lambda r: {'attempt_id': r['attempt_id'], 'sequence': r['sequence'], 'matches': True},
        ),
        catalog_by_count=True,
        restore_batch=lambda docs: _command(session, 'migration.attempt.event.restore_batch', {'rows': [{**md, 'event_json': ev} for md, ev in (inline_json(d) for _r, d in docs)]}),
        restore_batchable=lambda m: m['event_bytes'] <= MAX_SOURCE_CHUNK_BYTES,
        restore_batch_max_rows=256, restore_batch_max_bytes=8 * 1024 * 1024, document_bytes=lambda m: m['event_bytes'],
    )


def _receipt_restore_batch(session, documents: Sequence[dict[str, Any]]) -> None:
    def send(rows: list[dict[str, Any]]) -> None:
        if len(rows) == 1 and len(rows[0]['response_hex']) // 2 > _RECEIPT_BATCH_BYTES:
            _command(session, 'migration.command.receipt.restore', rows[0])
            return
        res = _command(session, 'migration.command.receipt.restore_batch', {'rows': rows})
        if not isinstance(res, dict) or set(res) != {'inserted'} or not isinstance(res['inserted'], list) or len(res['inserted']) != len(rows) or any(type(v) is not bool for v in res['inserted']):
            raise MigrationImportError('command receipt batch restore result differs')

    rows, total = [], 0
    for doc in documents:
        size = len(doc['response_hex']) // 2
        if rows and (len(rows) == _RECEIPT_BATCH_MAX_ROWS or total + size > _RECEIPT_BATCH_BYTES):
            send(rows)
            rows, total = [], 0
        rows.append(doc)
        total += size
    send(rows)


def _import_command_receipts_v2(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    def make_row(doc):
        enc = bytes.fromhex(doc['response_hex'])
        return {'tenant_id': doc['tenant_id'], 'owner_user_id': doc['owner_user_id'], 'command_key': doc['command_key'],
                'operation': doc['operation'], 'request_digest': doc['request_digest'], 'response_bytes': len(enc),
                'response_sha256': hashlib.sha256(enc).hexdigest(), 'committed_at_ms': doc['committed_at_ms']}

    _import_document_domain(
        source, session, checkpoint, 'command_receipts_v2', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table('command_receipts_v2'), build_document=lambda r: _command_receipt_v2_document(session, r),
        restore_operation='migration.command.receipt.restore', get_operation='migration.command.receipt.get',
        get_identity=lambda d: {k: d[k] for k in ('tenant_id', 'owner_user_id', 'command_key')},
        scan_operation='migration.command.receipt.scan', cursor_label='receipts:', identity_of_row=lambda r: r,
        point_key=lambda r: (bytes.fromhex(_text(r['command_key'])),), chain_seed='tofu-db.command-receipt-v2-chain.v1',
        scan_payload_extra={'tenant_id': session.tenant_id, 'owner_user_id': session.owner_id},
        verify_documents=lambda docs: _verify_in_batches(
            session, 'migration.command.receipt.verify_batch', docs, max_rows=_RECEIPT_BATCH_MAX_ROWS,
            int_fields=['tenant_id', 'owner_user_id'], error_message='command receipt source and target snapshots differ',
            make_row=make_row, make_expected=lambda r: {k: r[k] for k in ('tenant_id', 'owner_user_id', 'command_key')} | {'matches': True},
        ),
        restore_batch=lambda docs: _receipt_restore_batch(session, [d for _r, d in docs]),
        restore_batch_max_rows=_RECEIPT_BATCH_MAX_ROWS, skip_catalog_check=True,
    )


def _import_command_receipts(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    table = _plan_table('command_receipts')
    first = next(iter(source.rows(table['name'], table['columns'], table['keys'], batch_rows=1)), None) if table['name'] in source.tables else None
    source_uuid = _source_authority_uuid(source) if first is not None else str(uuid.UUID('00000000-0000-0000-0000-000000000001'))
    _import_document_domain(
        source, session, checkpoint, 'command_receipts', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=table, build_document=lambda r: _legacy_command_receipt_document(session, source_uuid, r),
        restore_operation='migration.legacy.receipt.restore', get_operation='migration.legacy.receipt.get',
        get_identity=lambda d: {k: d[k] for k in ('tenant_id', 'source_authority_uuid', 'command_key')},
        scan_operation='migration.legacy.receipt.scan', cursor_label=f'legacy-receipts:{source_uuid}:',
        identity_of_row=lambda r: r, point_key=lambda r: (_text(r['command_id']),),
        chain_seed='tofu-db.legacy-command-receipt-chain.v1',
        scan_payload_extra={'tenant_id': session.tenant_id, 'source_authority_uuid': source_uuid}, skip_catalog_check=True,
    )


def _import_storage_events(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    keys = ('tenant_id', 'owner_user_id', 'task_id', 'sequence')

    def verify(doc):
        if _query(session, 'migration.storage.event.get', {k: doc[k] for k in keys}) != {k: doc[k] for k in (*keys, 'payload_json_hex')}:
            raise MigrationImportError('storage_events source and target snapshots differ')

    def make_row(doc):
        p = bytes.fromhex(doc['payload_json_hex'])
        return {**{k: doc[k] for k in keys}, 'payload_bytes': len(p), 'payload_sha256': hashlib.sha256(p).hexdigest()}

    _import_document_domain(
        source, session, checkpoint, 'storage_events', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table('storage_events'), build_document=lambda r: _storage_event_document(session, r),
        restore_operation='migration.storage.event.restore', get_operation='migration.storage.event.get',
        get_identity=lambda d: {k: d[k] for k in keys}, scan_operation='migration.storage.event.scan',
        cursor_label='storage-events:', identity_of_row=lambda r: r, point_key=lambda r: (_text(r['task_id']), _nonneg_int(r['sequence'])),
        chain_seed='tofu-db.storage-event-chain.v1', scan_payload_extra={'tenant_id': session.tenant_id, 'owner_user_id': session.owner_id},
        verify_document=verify,
        verify_documents=lambda docs: _verify_in_batches(
            session, 'migration.storage.event.verify_batch', docs, max_rows=_STORAGE_EVENT_BATCH_MAX_ROWS,
            int_fields=['tenant_id', 'owner_user_id', 'sequence'], error_message='storage_events source and target snapshots differ',
            make_row=make_row, make_expected=lambda r: {k: r[k] for k in keys} | {'matches': True},
        ),
        restore_batch=lambda docs: _command(session, 'migration.storage.event.restore_batch', {'rows': [d for _r, d in docs]}),
        catalog_by_count=True, restore_batchable=lambda d: len(d['payload_json_hex']) <= 131072,
        restore_batch_max_rows=256, restore_batch_max_bytes=8 * 1024 * 1024, document_bytes=lambda d: len(d['payload_json_hex']) // 2,
    )


def _verify_conversation_sync_events(session, documents: Iterable[dict[str, Any]]) -> None:
    _verify_in_batches(
        session, 'migration.conversation.sync.event.verify_batch', documents, max_rows=_SYNC_EVENT_BATCH_MAX_ROWS,
        int_fields=['tenant_id', 'owner_user_id', 'sync_sequence'], error_message='conversation_sync_events source and target snapshots differ',
        make_row=lambda doc: {k: doc[k] for k in (*_SYNC_EVENT_GET_FIELDS, 'created_at_ms')},
        make_expected=lambda r: {k: r[k] for k in _SYNC_EVENT_GET_FIELDS[:4]} | {'matches': True},
        single_row_predicate=lambda r: len(r['event_json_hex']) > _SYNC_EVENT_BATCH_HEX_BYTES,
    )


def _sync_event_catalog_page_checker(session):
    prev_hex: str | None = None

    def check(page):
        nonlocal prev_hex
        prev_hex = _imp_call('migration.import.validate_sync_event_page', {
            'page': page, 'tenant_id': session.tenant_id, 'owner_id': session.owner_id,
            'max_page_rows': OPERATOR_SESSION['maximumCatalogPageRows'], 'previous_hex': prev_hex,
        })['previous_hex']

    return check


def _import_conversation_sync_events(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    def verify_one(doc):
        if _query(session, 'migration.conversation.sync.event.get', {k: doc[k] for k in _SYNC_EVENT_GET_FIELDS[:4]}) != {k: doc[k] for k in _SYNC_EVENT_GET_FIELDS}:
            raise MigrationImportError('conversation_sync_events source and target snapshots differ')

    _import_document_domain(
        source, session, checkpoint, 'conversation_sync_events', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table('conversation_sync_events'), build_document=lambda r: _conversation_sync_event_document(source, session, r),
        restore_operation='migration.conversation.sync.event.restore', get_operation='migration.conversation.sync.event.get',
        get_identity=lambda d: {k: d[k] for k in _SYNC_EVENT_GET_FIELDS[:4]}, scan_operation='migration.conversation.sync.event.scan',
        cursor_label='sync-events:', identity_of_row=lambda r: r,
        point_key=lambda r: (_text(r['conversation_id']), _nonneg_int(r['owner_user_id']), _nonneg_int(r['sync_sequence'])),
        chain_seed='tofu-db.conversation-sync-event-chain.v1', verify_document=verify_one,
        verify_documents=lambda docs: _verify_conversation_sync_events(session, docs),
        precheck=_owner_precheck(session.owner_id, 'user_id', 'sync change owner is outside the operator scope'),
        scan_payload_extra={'tenant_id': session.tenant_id, 'owner_user_id': session.owner_id},
        catalog_page_check=_sync_event_catalog_page_checker(session), catalog_by_count=True,
        restore_batch=lambda docs: _command(session, 'migration.conversation.sync.event.restore_batch', {'rows': [d for _r, d in docs]}),
        restore_batchable=lambda d: len(d['event_json_hex']) <= _SYNC_EVENT_BATCH_HEX_BYTES,
        restore_batch_max_rows=256, restore_batch_max_bytes=8 * 1024 * 1024, document_bytes=lambda d: len(d['event_json_hex']) // 2,
    )


def _import_conversation_sync_heads(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    keys = ('tenant_id', 'owner_user_id', 'conversation_id')

    def verify_head(doc):
        if _query(session, 'migration.conversation.sync.head.get', {k: doc[k] for k in keys}) != {k: doc[k] for k in (*keys, 'sync_sequence')}:
            raise MigrationImportError('conversation_sync_heads source and target snapshots differ')

    _import_document_domain(
        source, session, checkpoint, 'conversation_sync_heads', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table('conversation_sync_heads'),
        build_document=lambda r: {'tenant_id': session.tenant_id, 'owner_user_id': session.owner_id, 'conversation_id': _text(r['conversation_id']), 'sync_sequence': _nonneg_int(r['sync_sequence']), 'updated_at_ms': _nonneg_int(r['updated_at'])},
        restore_operation='migration.conversation.sync.head.restore', get_operation='migration.conversation.sync.head.get',
        get_identity=lambda d: {k: d[k] for k in keys}, scan_operation='migration.conversation.sync.head.scan',
        verify_document=verify_head, cursor_label='sync-heads:', identity_of_row=lambda r: r,
        point_key=lambda r: (_text(r['conversation_id']), _nonneg_int(r['owner_user_id'])),
        chain_seed='tofu-db.conversation-sync-head-chain.v1',
        precheck=_owner_precheck(session.owner_id, 'user_id', 'sync change owner is outside the operator scope'),
        scan_payload_extra={'tenant_id': session.tenant_id, 'owner_user_id': session.owner_id},
    )


def _replay_frozen_transcript(source, session, document, *, trashed=False):
    from lib.storage.tofudb_migration.tofudb_migration_transcript import frozen_pages
    identity = document['source']['conversation_id']
    _command(session, 'migration.frozen.transcript.begin', document['source'])
    for index, (raw, desc) in enumerate(frozen_pages(source, identity, session.owner_id, trashed=trashed)):
        if index >= len(document['pages']) or desc != document['pages'][index]:
            raise MigrationImportError('frozen transcript source page changed')
        if len(raw) <= MAX_SOURCE_CHUNK_BYTES:
            _command(session, 'migration.frozen.transcript.restore', {'conversation_id': identity, 'page_index': index, 'start': desc['start'], 'page_json': raw.decode('utf-8')})
        else:
            _command(session, 'migration.frozen.transcript.upload.begin', {'conversation_id': identity, 'page_index': index, 'start': desc['start'], 'bytes': len(raw), 'sha256': desc['sha256']})
            for offset in range(0, len(raw), MAX_SOURCE_CHUNK_BYTES):
                _command(session, 'migration.frozen.transcript.upload.append', {'offset': offset, 'hex': raw[offset:offset + MAX_SOURCE_CHUNK_BYTES].hex()})
            _command(session, 'migration.frozen.transcript.upload.finish', {})
    _command(session, 'migration.frozen.transcript.finish', {'conversation_id': identity, 'page_count': len(document['pages']), 'message_count': document['messages'], 'decoded_bytes': document['decoded_bytes']})


def _import_frozen_transcripts(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    from lib.storage.tofudb_migration.tofudb_migration_transcript import frozen_snapshot

    def verify(doc):
        ident = doc['source']['conversation_id']
        if _query(session, 'migration.frozen.transcript.get', {'conversation_id': ident}) != doc:
            raise MigrationImportError('frozen transcript source and target manifests differ')
        _command(session, 'migration.frozen.transcript.finish', {'conversation_id': ident, 'page_count': len(doc['pages']), 'message_count': doc['messages'], 'decoded_bytes': doc['decoded_bytes']})
        for idx, desc in enumerate(doc['pages']):
            chunk = _query(session, 'migration.frozen.transcript.chunk', {'conversation_id': ident, 'page_index': idx, 'offset': 0})
            if not isinstance(chunk, dict) or chunk.get('page') != desc:
                raise MigrationImportError('frozen transcript native page bytes differ')

    table = _plan_table('frozen_transcripts')
    _import_document_domain(
        source, session, checkpoint, 'frozen_transcripts', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table={**table, 'columns': [c for c in table['columns'] if c != 'messages_json']},
        build_document=lambda r: frozen_snapshot(source, r), restore_operation='', get_operation='', get_identity=lambda r: {},
        scan_operation='migration.frozen.transcript.scan', cursor_label='frozen_transcripts:', identity_of_row=lambda r: r,
        point_key=lambda r: (_text(r['conversation_id']), session.owner_id), chain_seed='tofu-db.frozen-transcript-chain.v1',
        precheck=_owner_precheck(session.owner_id, 'user_id', 'frozen transcript owner is outside the operator scope'),
        restore_document=lambda d: _replay_frozen_transcript(source, session, d), verify_document=verify,
    )


def _import_raw_archives(source, session, checkpoint, *, batch_rows, after_verified_prefix):
    def verify_usage():
        total, = source.raw_archive_usage(session.owner_id)
        for scope, exp in (({'scope': 'owner'}, {'count': total['count']}), ({'scope': 'tenant'}, {'stored_bytes': total['stored_bytes']})):
            if _query(session, 'migration.raw.archive.stats', scope) != exp:
                raise MigrationImportError('raw archive total counters differ')
        for group in ('conversation_id', 'attempt_id'):
            for row in source.raw_archive_usage(session.owner_id, group):
                scope = {'scope': 'conversation' if group == 'conversation_id' else 'attempt', group: row[group]}
                exp = {'stored_bytes': row['stored_bytes'], **({'count': row['count']} if group == 'conversation_id' else {})}
                if _query(session, 'migration.raw.archive.stats', scope) != exp:
                    raise MigrationImportError('raw archive grouped counters differ')

    _import_document_domain(
        source, session, checkpoint, 'raw_archives', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table('raw_archives'), build_document=_raw_archive_document,
        restore_operation='migration.raw.archive.restore', get_operation='migration.raw.archive.get',
        get_identity=lambda d: {'archive_id': d['archive_id']}, scan_operation='migration.raw.archive.scan',
        cursor_label='raw_archives:', identity_of_row=lambda r: r, point_key=lambda r: (_text(r['archive_id']),),
        chain_seed='tofu-db.raw-archive-chain.v1',
        precheck=_owner_precheck(session.owner_id, 'user_id', 'raw archive owner is outside the operator scope'),
        verify_catalog=verify_usage,
    )


def _import_browser_observations(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('browser_observations', 'storage_browser_site_observations')
    owner = _session_owner(session)
    orow = _point(source, _plan_table('browser_observations', 'storage_browser_site_observation_owners'), (owner,))
    touched_at_ms = _nonneg_int(orow['touched_at_ms']) if orow is not None else 0

    def build(row):
        return {'origin': _text(row['origin']), 'route_family': _text(row['route_family']), 'operation': _text(row['operation']),
                'observation': _browser_observation_document(row), 'version': 1,
                'updated_at_ms': _nonneg_int(row['last_observed_at_ms']), 'owner_touched_at_ms': touched_at_ms}

    def verify_one(doc):
        obs = _query(session, 'migration.browser.observation.get', {k: doc[k] for k in ('origin', 'route_family', 'operation')})
        if obs != {k: doc[k] for k in ('origin', 'route_family', 'operation', 'observation', 'version', 'updated_at_ms')}:
            raise MigrationImportError('browser observation source and target snapshots differ')

    def check_cat(rows: int) -> None:
        seen, cursor, observed_touch = 0, None, 0
        while True:
            page = _query(session, 'migration.browser.observation.scan', {'cursor': cursor})
            if not isinstance(page, dict) or not isinstance(page.get('rows'), list) or len(page['rows']) > OPERATOR_SESSION['maximumCatalogPageRows']:
                raise MigrationImportError('invalid browser observation catalog page')
            for ident in page['rows']:
                srow = _point(source, table, (owner, _text(ident['origin']), _text(ident['route_family']), _text(ident['operation'])))
                if srow is None:
                    raise MigrationImportError('browser observation target holds a row the source does not')
                verify_one(build(srow))
                seen += 1
            following = page.get('cursor')
            if following is None:
                observed_touch = _nonneg_int(page.get('owner_touched_at_ms') or 0)
                break
            if not page['rows'] or not isinstance(following, str) or not following.startswith('browser_observations:') or following == cursor:
                raise MigrationImportError('browser observation catalog cursor did not advance')
            cursor = following
        if seen != rows or observed_touch != touched_at_ms:
            raise MigrationImportError('browser observation source and target catalogs differ')

    _run_verified_chained(
        source, session, checkpoint, 'browser_observations', table, seed='tofu-db.browser-observation-chain.v1',
        label='browser observation', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=build, restore_op='migration.browser.observation.restore', verify_one=verify_one,
        precheck=_owner_precheck(owner, 'owner_user_id', 'browser observations belong to owners outside the operator scope'),
        check_catalog=check_cat,
    )


def _import_project_brain_legacy_cutover(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    domain, owner = 'project_brain_legacy_cutover', _session_owner(session)
    fold_fields = ('project_key', 'head_sequence', 'checkpoint_sequence', 'projection_json', 'updated_at_ms')
    docs = [d for d in project_brain_fold.fold_legacy_projections(source) if d['owner_user_id'] == owner]
    progress = _resume_or_empty(checkpoint, domain)
    digest = hashlib.sha256(b'tofu-db.project-brain-legacy-fold.v1').hexdigest()
    for d in docs:
        digest = _record_chain(digest, {k: d[k] for k in fold_fields})
    if progress is not None:
        if not progress['complete'] or progress['rows'] != len(docs) or progress['sha256'] != digest:
            raise MigrationImportError('resumed project brain legacy cutover verification differs')
        return
    rows, pending, last = 0, 0, []
    for d in docs:
        fdoc = {k: d[k] for k in fold_fields}
        _command(session, 'migration.project.brain.project.restore', fdoc)
        if _query(session, 'migration.project.brain.project.get', {'project_key': d['project_key']}) != fdoc:
            raise MigrationImportError('project brain legacy cutover source and target differ')
        rows, last, pending = rows + 1, [d['owner_user_id'], d['project_key']], pending + 1
        if pending == batch_rows:
            _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=False, after_verified_prefix=after_verified_prefix)
            pending = 0
    expected, seen, cursor = {d['project_key'] for d in docs}, set(), None
    while True:
        page = _query(session, 'migration.project.brain.project.scan', {'cursor': cursor})
        if not isinstance(page, dict) or not isinstance(page.get('rows'), list) or len(page['rows']) > OPERATOR_SESSION['maximumCatalogPageRows']:
            raise MigrationImportError('invalid project brain legacy fold catalog page')
        for ident in page['rows']:
            pk = ident.get('project_key')
            if pk in expected:
                if pk in seen:
                    raise MigrationImportError('project brain legacy fold catalog repeats a projection')
                seen.add(pk)
        following = page.get('cursor')
        if following is None:
            break
        if not page['rows'] or not isinstance(following, str) or not following.startswith('project_brain:') or following == cursor:
            raise MigrationImportError('project brain legacy fold catalog cursor did not advance')
        cursor = following
    if seen != expected:
        raise MigrationImportError('project brain legacy fold source and target catalogs differ')
    _FOLD_OCCUPANCY.clear()
    _FOLD_OCCUPANCY.update(expected)
    _publish(checkpoint, domain, cursor=last, rows=rows, digest=digest, complete=True, after_verified_prefix=after_verified_prefix)


def _import_billing_payments(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    table = _plan_table('billing_payments')

    def verify_one(doc):
        if _query(session, 'migration.billing.payment.get', {'id': doc['id']}) != doc:
            raise MigrationImportError('billing payment source and target snapshots differ')

    def verify_cat() -> int:
        rows = 0
        for ident in _billing_catalog(session, 'payments'):
            if set(ident) != {'id'} or not isinstance(ident['id'], str):
                raise MigrationImportError('invalid billing payment catalog identity')
            row = _point(source, table, (ident['id'],))
            if row is None:
                raise MigrationImportError('billing payment target holds an extra row')
            verify_one(_billing_payment_document(row))
            rows += 1
        if [r.get('count') for r in _billing_catalog(session, 'payment_count')] != ([rows] if rows else []):
            raise MigrationImportError('billing payment count differs')
        for derived in ('payment_id_claims', 'payment_provider_claims', 'payment_created_index'):
            drows = 0
            for ident in _billing_catalog(session, derived):
                if set(ident) != {'id'} or not isinstance(ident['id'], str):
                    raise MigrationImportError('invalid billing payment index identity')
                row = _point(source, table, (ident['id'],))
                if row is None:
                    raise MigrationImportError('billing payment index has an extra target')
                if derived == 'payment_provider_claims' and not _text(row['provider_id'] or ''):
                    raise MigrationImportError('billing payment provider index has an extra target')
                drows += 1
            if derived == 'payment_provider_claims':
                if drows != sum(bool(_text(r['provider_id'] or '')) for r in _scan(source, table)):
                    raise MigrationImportError('billing payment provider index count differs')
            elif drows != rows:
                raise MigrationImportError('billing payment index count differs')
        return rows

    def check_cat(rows: int) -> None:
        if verify_cat() != rows:
            raise MigrationImportError('billing payment catalog count differs')

    _run_verified_chained(
        source, session, checkpoint, 'billing_payments', table, seed='tofu-db.billing-payments.snapshot.v1',
        label='billing payment', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        build_fn=_billing_payment_document, restore_op='migration.billing.payment.restore',
        restore_payload=lambda d: {'document': d}, verify_one=verify_one, check_catalog=check_cat,
        final_catalog_fn=check_cat, resume_err='resumed billing payment prefix differs', diff_err='billing payment catalog count differs',
    )


def _import_billing_redeem_codes(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    del batch_rows
    domain, table = 'billing_redeem_codes', _plan_table('billing_redeem_codes')
    batches = _imp_call('migration.import.redeem_batches', {'rows': [_wire_row(r) for r in _scan(source, table)]})
    progress = _resume_or_empty(checkpoint, domain)

    def digest_batches(prefix: list[dict[str, Any]]) -> str:
        d = hashlib.sha256(b'tofu-db.billing-redeem.snapshot.v1').hexdigest()
        for b in prefix:
            d = _record_chain(d, b)
        return d

    def verify_batch(batch: dict[str, Any]) -> None:
        obs = _query(session, 'migration.billing.redeem.get', {'code': batch['codes'][0]})
        exp = {**{k: batch[k] for k in ('amount_micro', 'batch', 'created_by', 'created_at', 'expires_at', 'note', 'codes')}, 'code': batch['codes'][0], 'record_id': batch['codes'][0]}
        if obs is None or any(obs.get(k) != v for k, v in exp.items()):
            raise MigrationImportError('billing redeem source and target snapshots differ')
        states = {s['code']: s for s in batch['redeemed']}
        for code in batch['codes']:
            found, st = _query(session, 'migration.billing.redeem.get', {'code': code}), states.get(code)
            if found is None or found.get('redeemed_by') != (st['redeemed_by'] if st else '') or found.get('redeemed_at') != (st['redeemed_at'] if st else 0):
                raise MigrationImportError('billing redeem source and target snapshots differ')

    def verify_cat() -> None:
        src_codes = {_text(r['code']) for r in _scan(source, table)}
        src_redeemed = {_text(r['code']) for r in _scan(source, table) if _text(r['redeemed_by'] or '')}
        if [r.get('count') for r in _billing_catalog(session, 'redeem_count')] != ([len(src_codes)] if src_codes else []):
            raise MigrationImportError('billing redeem code count differs')
        for cname, field, expected_set, subset_err in (('redeem_locators', 'code', src_codes, False), ('redeem_states', 'code', src_redeemed, True), ('redeem_batches', 'record_id', {b['codes'][0] for b in batches}, False)):
            found = set()
            for shard in _billing_catalog(session, cname):
                if not isinstance(shard, list):
                    raise MigrationImportError(f'invalid billing {cname} catalog')
                for r in shard:
                    v = r.get(field)
                    if not isinstance(v, str) or (subset_err and v not in expected_set):
                        raise MigrationImportError(f'billing {cname} catalog differs')
                    found.add(v)
            if found != expected_set:
                raise MigrationImportError(f'billing {cname} catalog differs')

    start = 0
    if progress is not None:
        completed = progress['rows']
        if progress['complete'] and completed != len(batches):
            raise MigrationImportError('resumed billing redeem verification differs')
        if completed > len(batches) or digest_batches(batches[:completed]) != progress['sha256']:
            raise MigrationImportError('resumed billing redeem prefix differs')
        for b in batches[:completed]:
            verify_batch(b)
        if progress['complete']:
            verify_cat()
            return
        start = completed
    for idx in range(start, len(batches)):
        _command(session, 'migration.billing.redeem.restore', batches[idx])
        verify_batch(batches[idx])
        _publish(checkpoint, domain, cursor=[idx], rows=idx + 1, digest=digest_batches(batches[:idx + 1]), complete=False, after_verified_prefix=after_verified_prefix)
    verify_cat()
    _publish(checkpoint, domain, cursor=[], rows=len(batches), digest=digest_batches(batches), complete=True, after_verified_prefix=after_verified_prefix)


# ── Compact table-driven document, owner, and poll domain importers ──────────

def _import_table_driven_doc_domain(spec: dict[str, Any], source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    owner = _session_owner(session) if spec.get('owner_col') or spec.get('owner_pk') or spec.get('fold_extra') else None
    precheck = spec['precheck_fn'](source, session) if 'precheck_fn' in spec else (
        _owner_precheck(owner, spec['owner_col'], spec['owner_err']) if spec.get('owner_col') else None
    )
    fields = spec['id_fields']
    pk_fields = spec.get('pk_fields', fields)
    _import_document_domain(
        source, session, checkpoint, spec['domain'], batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
        table=_plan_table(spec.get('plan_domain', spec['domain']), spec.get('table_name')),
        build_document=spec['build'], restore_operation=spec['op_prefix'] + '.restore',
        get_operation=spec['op_prefix'] + '.get', get_identity=lambda d, fs=fields: {k: d[k] for k in fs},
        scan_operation=spec['op_prefix'] + '.scan', cursor_label=spec['cursor_label'],
        identity_of_row=lambda r: r,
        point_key=(lambda r, fs=pk_fields, o=owner: (o, *(_text(r[k]) for k in fs))) if spec.get('owner_pk') else (lambda r, fs=pk_fields: tuple(_text(r[k]) for k in fs)),
        chain_seed=spec['seed'], precheck=precheck, skip_catalog_check=spec.get('skip_catalog', False),
        catalog_extra_keys=(lambda o=owner: frozenset((o, k) for k in _FOLD_OCCUPANCY)) if spec.get('fold_extra') else None,
    )


def _import_composite_doc_domain(domain: str, sub_specs: Sequence[dict[str, Any]], subs: tuple[str, ...], seed: bytes, source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    for spec in sub_specs:
        _import_table_driven_doc_domain(spec, source, session, checkpoint, batch_rows=batch_rows, after_verified_prefix=after_verified_prefix)
    _publish_subdomains(checkpoint, domain, subs, seed=seed, after_verified_prefix=after_verified_prefix)


def _import_optimizer(source, session, checkpoint, *, batch_rows, after_verified_prefix) -> None:
    owner = _session_owner(session)
    chk = _owner_precheck(owner, 'user_id', 'optimizer snapshots belong to owners outside the operator scope')
    for sub, tname, bfn, seed in (('proposals', 'optimizer_proposals', _optimizer_proposal_document, 'tofu-db.optimizer-proposal-chain.v1'), ('actions', 'optimizer_action_log', _optimizer_action_document, 'tofu-db.optimizer-action-chain.v1')):
        _import_document_domain(
            source, session, checkpoint, f'optimizer.{sub}', batch_rows=batch_rows, after_verified_prefix=after_verified_prefix,
            table=_plan_table('optimizer', tname), build_document=bfn, restore_operation='migration.optimizer.restore',
            get_operation='migration.optimizer.get', get_identity=lambda d, s=sub: {'table': s, 'id': d['id']},
            scan_operation='migration.optimizer.scan', cursor_label='optimizer:', identity_of_row=lambda r: r,
            point_key=lambda r: (owner, _text(r['id'])), chain_seed=seed, precheck=chk,
            restore_payload=lambda d, s=sub: {'table': s, 'document': d, 'updated_at_ms': 1}, scan_payload_extra={'table': sub},
        )
    _publish_subdomains(checkpoint, 'optimizer', ('proposals', 'actions'), seed=b'tofu-db.optimizer.v1', after_verified_prefix=after_verified_prefix)


_STD_DOC_SPECS: dict[str, dict[str, Any]] = {
    'attempts': {'domain': 'attempts', 'build': _attempt_document, 'op_prefix': 'migration.attempt', 'id_fields': ('conversation_id', 'attempt_id'), 'pk_fields': ('attempt_id',), 'cursor_label': 'attempts:', 'seed': 'tofu-db.attempt-chain.v1', 'precheck_fn': lambda s, sess: lambda r: _require_attempt_source_owner(s, sess, r)},
    'compaction_archives': {'domain': 'compaction_archives', 'build': _compaction_archive_document, 'op_prefix': 'migration.compaction.archive', 'id_fields': ('archive_id',), 'cursor_label': 'compaction_archives:', 'seed': 'tofu-db.compaction-archive-chain.v1', 'owner_col': 'user_id', 'owner_err': 'archive owner is outside the operator scope'},
    'chat_artifacts': {'domain': 'chat_artifacts', 'build': _chat_artifact_document, 'op_prefix': 'migration.chat.artifact', 'id_fields': ('id',), 'cursor_label': 'chat_artifacts:', 'seed': 'tofu-db.chat-artifact-snapshot-chain.v1', 'skip_catalog': True},
    'tool_result_artifacts': {'domain': 'tool_result_artifacts', 'build': _tool_result_document, 'op_prefix': 'migration.tool.result', 'id_fields': ('content_sha256',), 'cursor_label': 'tool_results:', 'seed': 'tofu-db.tool-result-snapshot-chain.v1', 'owner_col': 'user_id', 'owner_pk': True, 'owner_err': 'tool result snapshots belong to owners outside the operator scope'},
    'project_brain_projects': {'domain': 'project_brain_projects', 'build': _project_brain_document, 'op_prefix': 'migration.project.brain.project', 'id_fields': ('project_key',), 'cursor_label': 'project_brain:', 'seed': 'tofu-db.project-brain-chain.v1', 'owner_col': 'owner_user_id', 'owner_pk': True, 'fold_extra': True, 'owner_err': 'project brain snapshots belong to owners outside the operator scope'},
    'log_aggregates': {'domain': 'log_aggregates', 'build': _log_aggregate_document, 'op_prefix': 'migration.log.aggregate', 'id_fields': ('fingerprint',), 'cursor_label': 'log_aggregates:', 'seed': 'tofu-db.log-aggregate-chain.v1'},
}
_MODEL_ROUTING_SPECS = (
    {'domain': 'model_routing.authorities', 'plan_domain': 'model_routing', 'table_name': 'storage_model_routing_authorities', 'build': _model_routing_authority_document, 'op_prefix': 'migration.model.routing.authority', 'id_fields': ('tenant_id',), 'cursor_label': 'model_routing:', 'seed': 'tofu-db.model-routing-authority-chain.v1', 'owner_col': 'owner_user_id', 'owner_pk': True, 'owner_err': 'model routing snapshots belong to owners outside the operator scope'},
    {'domain': 'model_routing.secrets', 'plan_domain': 'model_routing', 'table_name': 'storage_model_routing_secrets', 'build': _model_routing_secret_document, 'op_prefix': 'migration.model.routing.secret', 'id_fields': ('tenant_id', 'secret_reference'), 'cursor_label': 'model_routing:', 'seed': 'tofu-db.model-routing-secret-chain.v1', 'owner_col': 'owner_user_id', 'owner_pk': True, 'owner_err': 'model routing snapshots belong to owners outside the operator scope'},
)
_PLUGIN_STORE_SPECS = (
    {'domain': 'plugin_store.manifests', 'plan_domain': 'plugin_store', 'table_name': 'storage_plugin_manifests', 'build': _plugin_manifest_document, 'op_prefix': 'migration.plugin.manifest', 'id_fields': ('namespace',), 'cursor_label': 'plugin_manifests:', 'seed': 'tofu-db.plugin-manifest-chain.v1'},
    {'domain': 'plugin_store.rows', 'plan_domain': 'plugin_store', 'table_name': 'storage_plugin_rows', 'build': _plugin_row_document, 'op_prefix': 'migration.plugin.rows', 'id_fields': ('namespace', 'table_name', 'row_key'), 'cursor_label': 'plugin_rows:', 'seed': 'tofu-db.plugin-rows-chain.v1'},
    {'domain': 'plugin_store.unique_values', 'plan_domain': 'plugin_store', 'table_name': 'storage_plugin_unique_values', 'build': _plugin_unique_document, 'op_prefix': 'migration.plugin.unique', 'id_fields': ('namespace', 'table_name', 'index_name', 'index_value'), 'cursor_label': 'plugin_unique:', 'seed': 'tofu-db.plugin-unique-chain.v1'},
)


# ── Top-level orchestration, rollback certification, and CLI ─────────────────

def _require_source_table_coverage(source: SQLiteMigrationSource) -> None:
    from lib.storage.tofudb_migration.tofudb_migration_coverage import source_table_coverage
    from lib.storage.tofudb_migration.tofudb_migration_projection import require_materialized_turns
    require_materialized_turns(source)
    cov = source_table_coverage(source, PLAN)
    if not cov['sourceTableCoverageComplete']:
        raise MigrationImportError('source contains unmapped populated tables: ' + ', '.join(cov['unmappedPopulatedTables']))


def import_sqlite_authority(
    source_path: Any, session: OfflineMigrationSession, checkpoint_path: Any, target_authority_uuid: str, *,
    batch_rows: int = 16, after_verified_prefix: AfterVerified | None = None,
    binding: MigrationBinding | None = None, require_complete_source_coverage: bool = False,
) -> MigrationBinding:
    """Import declared domains from one pinned SQLite snapshot into Tofu-DB."""
    if type(batch_rows) is not int or not 1 <= batch_rows <= MAX_SOURCE_BATCH_ROWS:
        raise MigrationImportError('invalid migration batch size')
    try:
        with SQLiteMigrationSource(source_path, maximum_row_bytes=MAX_SOURCE_WIDE_ROW_BYTES) as source:
            if require_complete_source_coverage:
                _require_source_table_coverage(source)
            resolved = compute_binding(source, target_authority_uuid)
            if binding is not None and binding != resolved:
                raise MigrationImportError('supplied migration binding differs from current source or plan')
            if resolved.target_authority_uuid != target_authority_uuid:
                raise MigrationImportError('target authority identity differs')
            if resolved.plan_sha256 != PLAN_SHA256:
                raise MigrationImportError('mapping plan digest differs')
            _preflight_managed_record_namespaces(source)
            from lib.storage.tofudb_migration.tofudb_migration_tombstones import import_tombstones
            from lib.storage.tofudb_migration.tofudb_migration_trash import import_trash
            kw = {'batch_rows': batch_rows, 'after_verified_prefix': after_verified_prefix}
            std = lambda name: (lambda s, sess, cp, _n=name, **k: _import_table_driven_doc_domain(_STD_DOC_SPECS[_n], s, sess, cp, **k))
            with MigrationCheckpoint(checkpoint_path, resolved) as checkpoint:
                for step in (
                    _import_tenant_users, import_trash, _import_conversations, std('attempts'),
                    _import_attempt_events, _import_turns, _import_storage_events,
                    _import_conversation_sync_events, _import_conversation_sync_heads, import_tombstones,
                    _import_frozen_transcripts, _import_raw_archives, std('compaction_archives'),
                    _import_credentials, _import_providers, _import_billing, _import_task_results,
                    _import_continuations, _import_records, _import_command_receipts_v2, _import_command_receipts,
                    retired.import_retired, retired_large.import_archives,
                    lambda s, sess, cp, **k: _import_paper_budget(s, sess, cp, 'paper_build_budget', **k),
                    lambda s, sess, cp, **k: _import_paper_budget(s, sess, cp, 'paper_document_budget', **k),
                    _import_desktop_egress, _import_daily_cost, _import_rate_limit_events,
                    _import_orchestration, _import_swarm, _import_integration, _import_paper, _import_knowledge,
                    std('chat_artifacts'), std('tool_result_artifacts'), _import_browser_observations,
                    lambda s, sess, cp, **k: _import_composite_doc_domain('model_routing', _MODEL_ROUTING_SPECS, ('authorities', 'secrets'), b'tofu-db.model-routing.v1', s, sess, cp, **k),
                    lambda s, sess, cp, **k: _import_composite_doc_domain('plugin_store', _PLUGIN_STORE_SPECS, ('manifests', 'rows', 'unique_values'), b'tofu-db.plugin-store.v1', s, sess, cp, **k),
                    _import_project_brain_legacy_cutover, std('project_brain_projects'),
                    _import_optimizer, std('log_aggregates'), _import_billing_payments, _import_billing_redeem_codes,
                    lambda s, sess, cp, **k: _import_simple_owner_domain(s, sess, cp, 'queue_items', table=_plan_table('queue_items'), seed=b'tofu-db.queue-item-snapshot-chain.v1', label='queue item', build_fn=_queue_item_document, restore_op='migration.queue.item.restore', get_op='migration.queue.item.get', get_key_fn=lambda d: {'id': d['id']}, scan_op='migration.queue.item.scan', scan_prefix='queue_item:', scan_key_field='id', scan_fields={'id'}, extract_id_fn=lambda x: x, extra_err='queue target holds an item the source does not', after_verified_prefix=k['after_verified_prefix']),
                    lambda s, sess, cp, **k: _import_simple_owner_domain(s, sess, cp, 'autopilot_markers', table=_plan_table('autopilot_markers'), seed=b'tofu-db.autopilot-marker-snapshot-chain.v1', label='autopilot marker', build_fn=_autopilot_marker_document, restore_op='migration.queue.autopilot.marker.restore', get_op='migration.queue.autopilot.marker.get', get_key_fn=lambda d: {'conv_id': d['conv_id']}, scan_op='migration.queue.autopilot.marker.scan', scan_prefix='queue_autopilot:', scan_key_field='conv_id', scan_fields={'conv_id'}, extract_id_fn=lambda x: x, extra_err='autopilot target holds a marker the source does not', after_verified_prefix=k['after_verified_prefix']),
                    lambda s, sess, cp, **k: _import_parent_with_polls(s, sess, cp, 'timers', parent_tname='storage_timers', poll_tname='storage_timer_poll_log', seed=b'tofu-db.timer-snapshot-chain.v1', parent_label='timer', poll_label='timer poll', fk_name='timer_id', build_parent=_timer_document, build_poll=_timer_poll_document, parent_ops=('migration.timer.restore', 'migration.timer.get', 'migration.timer.scan', 'timer:'), poll_ops=('migration.timer.poll.restore', 'migration.timer.poll.get', 'migration.timer.poll.scan'), after_verified_prefix=k['after_verified_prefix']),
                    lambda s, sess, cp, **k: _import_parent_with_polls(s, sess, cp, 'scheduled_tasks', parent_tname='storage_scheduled_tasks', poll_tname='storage_proactive_poll_log', seed=b'tofu-db.scheduler-snapshot-chain.v1', parent_label='scheduler task', poll_label='scheduler poll', fk_name='task_id', build_parent=_scheduler_task_document, build_poll=_scheduler_poll_document, parent_ops=('migration.scheduler.task.restore', 'migration.scheduler.task.get', 'migration.scheduler.task.scan', 'scheduler_task:'), poll_ops=('migration.scheduler.poll.restore', 'migration.scheduler.poll.get', 'migration.scheduler.poll.scan'), after_verified_prefix=k['after_verified_prefix']),
                    _import_worker_jobs,
                ):
                    step(source, session, checkpoint, **kw)
            return resolved
    except (MigrationSourceError, MigrationCheckpointError) as exc:
        raise MigrationImportError(str(exc)) from exc


def certify_rollback(source_path: Any, checkpoint_path: Any, *, target_authority_uuid: str | None = None) -> dict[str, Any]:
    """Certify that abandoning the partial Tofu-DB target is safe."""
    domain_names = [d['name'] for d in PLAN['domains']]
    try:
        if not Path(checkpoint_path).is_file():
            raise MigrationImportError('checkpoint binding differs: no verified migration journal exists')
        with SQLiteMigrationSource(source_path, maximum_row_bytes=MAX_SOURCE_WIDE_ROW_BYTES) as source:
            live = compute_binding(source, target_authority_uuid or str(uuid.uuid4()))
            with MigrationCheckpoint(checkpoint_path, live) as checkpoint:
                binding = checkpoint.binding
                if target_authority_uuid is not None and binding.target_authority_uuid != target_authority_uuid:
                    raise MigrationImportError('target authority identity differs from the migration binding')
                if binding.plan_sha256 != PLAN_SHA256:
                    raise MigrationImportError('checkpoint binding plan digest differs from this importer')
                entries = {name: entry for name in domain_names if (entry := checkpoint.domain(name)) is not None}
    except (MigrationSourceError, MigrationCheckpointError) as exc:
        raise MigrationImportError(str(exc)) from exc
    return _imp_call('migration.import.certify_rollback_verdict', {'domains': domain_names, 'entries': entries})


def _cli_error(error: str, message: str) -> int:
    print(json.dumps({'ok': False, 'error': error, 'message': message}, separators=(',', ':')), file=sys.stderr)
    return 2


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog='python -m lib.storage.tofudb_migration.tofudb_migration_import', description='Explicit SQLite to Tofu-DB domain import; never a startup path.')
    for flags, kw in (
        (('--source',), {'type': Path, 'required': True}), (('--checkpoint',), {'type': Path, 'required': True}),
        (('--binary',), {'type': Path}), (('--target',), {'type': Path}), (('--owner-id',), {'type': int}),
        (('--tenant-id',), {'type': int}), (('--authority-uuid',), {}),
        (('--batch-rows',), {'type': int, 'default': OPERATOR_SESSION['maximumCatalogPageRows']}),
        (('--checkpoint-rows',), {'type': int, 'default': 0}), (('--progress-file',), {'type': Path}),
        (('--rollback',), {'action': 'store_true'}),
    ):
        parser.add_argument(*flags, **kw)
    args = parser.parse_args(argv)
    global _PROGRESS_FILE, _PROGRESS_DOMAIN_INDEX, _PROGRESS_DOMAIN_COUNT, _CHECKPOINT_ROWS
    _CHECKPOINT_ROWS = max(0, int(args.checkpoint_rows or 0))
    _PROGRESS_DOMAIN_INDEX = {d['name']: i for i, d in enumerate(PLAN['domains'])}
    _PROGRESS_DOMAIN_COUNT = len(PLAN['domains'])
    if args.progress_file is not None:
        pfile = args.progress_file.expanduser()
        if not pfile.is_absolute():
            return _cli_error('MigrationImportError', 'migration progress file requires an absolute path')
        _PROGRESS_FILE = pfile
    source, checkpoint = args.source.expanduser(), args.checkpoint.expanduser()
    if not source.is_absolute() or not checkpoint.is_absolute():
        return _cli_error('MigrationImportError', 'migration source and checkpoint require absolute paths')
    if args.rollback:
        try:
            verdict = certify_rollback(source, checkpoint, target_authority_uuid=args.authority_uuid)
        except (MigrationImportError, OSError, ValueError) as exc:
            verdict = {'rollbackSafe': False, 'sourceUntouched': False, 'completeDomains': [], 'incompleteDomains': [],
                       'unchangedDomains': sorted(d['name'] for d in PLAN['domains']), 'reason': f'{type(exc).__name__}: {exc}'}
        print(json.dumps(verdict, separators=(',', ':'), sort_keys=True))
        return 0 if verdict['rollbackSafe'] else 2
    missing = [n for n in ('binary', 'target', 'owner_id', 'tenant_id', 'authority_uuid') if getattr(args, n) is None]
    if missing:
        return _cli_error('MigrationImportError', 'import mode requires ' + ', '.join('--' + n.replace('_', '-') for n in missing))
    session = None
    try:
        with SQLiteMigrationSource(source) as cov_src:
            _require_source_table_coverage(cov_src)
        session = OfflineMigrationSession(args.binary, args.target, args.authority_uuid, owner_id=args.owner_id, tenant_id=args.tenant_id, timeout=_REQUEST_DEADLINE_MS / 1000)
        binding = import_sqlite_authority(source, session, checkpoint, args.authority_uuid, batch_rows=args.batch_rows, require_complete_source_coverage=True)
        print(json.dumps({'ok': True, 'planId': PLAN['id'], 'sourceSha256': binding.source_sha256, 'sourceSchemaVersion': binding.source_schema_version, 'targetAuthorityUuid': binding.target_authority_uuid, 'planSha256': binding.plan_sha256}, separators=(',', ':'), sort_keys=True))
        return 0
    except (MigrationImportError, StorageV2Error, OSError, ValueError) as exc:
        notes = getattr(exc, '__notes__', None)
        msg = f'{exc} [{" ".join(str(n) for n in notes)}]' if notes else str(exc)
        return _cli_error(type(exc).__name__, msg)
    finally:
        if session is not None:
            session.close()


if __name__ == '__main__':
    raise SystemExit(main())

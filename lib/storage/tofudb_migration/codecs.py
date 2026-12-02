"""Stateless SQL-authority storage format codecs for offline Tofu-DB migration.

All codec transforms, validation, canonicalization, and zlib/base64 framing run
in pure Rust (`packages/tofu-storage-ops` via `lib/storage/_ops_rust_bridge.py`).
"""

from __future__ import annotations

import base64
from collections.abc import Collection, Mapping, Sequence
from dataclasses import dataclass
import json
from pathlib import Path
from typing import Any
import zlib  # retained as module attribute for test assertions

import orjson

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import COMMAND_ID_REUSED_MESSAGE, StorageError
from lib.storage.protocol import MAX_FRAME_BYTES, validate_finite_json_numbers

_TOFUDB_IR_RECEIPTS = json.loads((Path(__file__).resolve().parents[3] / 'contracts' / 'tofudb_ir_v1.json').read_text(encoding='utf-8'))['commandReceipts']


class JsonBytes(bytes):
    __slots__ = ()


class DecodedJsonString(str):
    __slots__ = ()


STORAGE_PROJECTION_CODEC_KEY = '_tofuStorageProjectionCodec'
STORAGE_PROJECTION_CODEC_VERSION = 1
STORAGE_PROJECTION_MAX_HYDRATION_RATIO = 2
ARCHIVED_MESSAGE_CODEC_KEY = '_tofuArchivedMessageCodec'
ARCHIVED_MESSAGE_CODEC_VERSION = 1
ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES = 64 * 1024
MAX_DECODED_ARCHIVED_MESSAGE_BYTES = MAX_FRAME_BYTES
MAX_STORED_ARCHIVED_MESSAGE_PAYLOAD_BYTES = MAX_FRAME_BYTES
RECEIPT_COMPRESSION_THRESHOLD_BYTES: int = int(_TOFUDB_IR_RECEIPTS['compressionThresholdBytes'])
MAX_INLINE_RECEIPT_BYTES: int = int(_TOFUDB_IR_RECEIPTS['maximumInlineBytes'])
COMPRESSED_RECEIPT_MAGIC = b'tofu.receipt.zlib.v1\x00'
COMMAND_RECEIPT_LOOKUP_SQL = (
    "SELECT 'legacy' AS receipt_format, CASE WHEN operation = ? AND request_digest = ? THEN 1 ELSE 0 END "
    "AS request_matches, response_json FROM storage_command_receipts WHERE command_id = ? UNION ALL "
    "SELECT 'v2' AS receipt_format, CASE WHEN operation = ? AND request_digest = ? THEN 1 ELSE 0 END "
    "AS request_matches, response_json FROM storage_command_receipts_v2 WHERE command_key = ?"
)
TASK_EVENT_COMPRESSION_MIN_BYTES = 64 * 1024
MAX_DECODED_TASK_EVENT_BYTES = MAX_FRAME_BYTES
MAX_STORED_TASK_EVENT_BYTES = MAX_FRAME_BYTES
COMPRESSED_TASK_EVENT_MAGIC = b'tofu.task-event.zlib.v1\x00'
TASK_RESULT_FIELD_CODEC_KEY = '_tofuTaskResultFieldCodec'
TASK_RESULT_FIELD_CODEC_VERSION = 1
TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES = 32 * 1024
MAX_DECODED_TASK_RESULT_FIELD_BYTES = MAX_FRAME_BYTES
MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES = MAX_FRAME_BYTES
TASK_RESULT_COMPRESSIBLE_FIELDS = ('segments', 'metadata', 'tool_rounds', 'content', 'thinking', 'error')
PROJECTION_HEAD_MAX_PATCHES = 64
PROJECTION_HEAD_MAX_PATCH_BYTES = 1024 * 1024
_ = (COMMAND_ID_REUSED_MESSAGE, zlib)


class ProjectionCodecError(ValueError):
    """The private projection reference envelope is malformed or incomplete."""


class ArchivedMessageCodecError(ProjectionCodecError):
    """One frozen message compression envelope is invalid."""


class TaskResultFieldCodecError(ProjectionCodecError):
    """One private task-result field envelope is invalid."""


@dataclass(frozen=True, slots=True)
class ArchivedMessageSequenceEncoding:
    stored_document: bytes
    projection_encoded_messages: int
    compressed_messages: int
    projected_document_bytes: int

    @property
    def stored_document_bytes(self) -> int:
        return len(self.stored_document)

    @property
    def stored_messages(self) -> list[dict[str, Any]]:
        value = orjson.loads(bytes(self.stored_document))
        if not isinstance(value, list):
            raise ArchivedMessageCodecError('invalid stored archived-message codec: encoded message sequence is not an array')
        return value


@dataclass(frozen=True, slots=True)
class TaskResultFieldEncoding:
    stored_value: Any
    stored_document: bytes
    compressed_fields: tuple[str, ...]

    @property
    def stored_document_bytes(self) -> int:
        return len(self.stored_document)


@dataclass(frozen=True, slots=True)
class TurnProjectionHeadState:
    materialized_revision: int | None
    patch_count: int
    patch_bytes: int
    checkpoint_revision: int | None = None

    @property
    def active(self) -> bool:
        return self.materialized_revision is not None

    @property
    def checkpoint_active(self) -> bool:
        return self.checkpoint_revision is not None


_ERR_MAP = {
    'ProjectionCodecError': ProjectionCodecError,
    'ArchivedMessageCodecError': ArchivedMessageCodecError,
    'TaskResultFieldCodecError': TaskResultFieldCodecError,
}


def _map_codec_error(error_type: str, message: str, code: str | None, _d: Any) -> Exception | None:
    if error_type == 'StorageError':
        return StorageError(code or 'database_integrity', message)
    cls = _ERR_MAP.get(error_type)
    return cls(message) if cls is not None else None


def _codec_call(op: str, payload: dict[str, Any], *, strict: bool = False) -> Any:
    return _ops_call(op, payload, strict=strict, error_mapper=_map_codec_error)


def _b64(raw: bytes) -> str:
    return base64.b64encode(raw).decode('ascii')


def _to_raw_bytes(value: Any, err_msg: str) -> bytes:
    if isinstance(value, memoryview):
        return value.tobytes()
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode('utf-8')
    raise StorageError('database_integrity', err_msg)


def _arch_limits() -> dict[str, int]:
    return {'compression_min_bytes': ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES, 'max_decoded_bytes': MAX_DECODED_ARCHIVED_MESSAGE_BYTES, 'max_stored_payload_bytes': MAX_STORED_ARCHIVED_MESSAGE_PAYLOAD_BYTES}


def _task_event_limits() -> dict[str, int]:
    return {'compression_min_bytes': TASK_EVENT_COMPRESSION_MIN_BYTES, 'max_decoded_bytes': MAX_DECODED_TASK_EVENT_BYTES, 'max_stored_bytes': MAX_STORED_TASK_EVENT_BYTES}


def _task_result_limits() -> dict[str, int]:
    return {'compression_min_bytes': TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES, 'max_decoded_bytes': MAX_DECODED_TASK_RESULT_FIELD_BYTES, 'max_stored_payload_bytes': MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES}


def _alias_shared_refs(proj: Any, original_codec: Any) -> Any:
    if not isinstance(proj, dict) or not isinstance(original_codec, dict):
        return proj
    refs, rounds, segs = original_codec.get('segmentToolRoundReferences'), proj.get('toolRounds'), proj.get('segments')
    if not (isinstance(refs, list) and isinstance(rounds, list) and isinstance(segs, list)):
        return proj
    by_id = {r['toolCallId']: r for r in rounds if isinstance(r, dict) and isinstance(r.get('toolCallId'), str)}
    for ref in refs:
        if not isinstance(ref, dict):
            continue
        idx, tr = ref.get('segmentIndex'), by_id.get(ref.get('toolCallId'))
        if not isinstance(idx, int) or tr is None or not (0 <= idx < len(segs)) or not isinstance(segs[idx], dict):
            continue
        seg = segs[idx]
        if ref.get('inputFromToolRound') is True and 'toolArgs' in tr:
            seg['input'] = tr['toolArgs']
        if ref.get('resultContentFromToolRound') is True and isinstance(seg.get('result'), dict) and 'toolContent' in tr:
            seg['result']['content'] = tr['toolContent']
    return proj


def encode_projection_for_storage(projection: Any) -> Any:
    if not (isinstance(projection, dict) and isinstance(projection.get('segments'), list) and isinstance(projection.get('toolRounds'), list)):
        return projection
    return _codec_call('codecs.projection.encode', {'projection': projection}, strict=True)


def decode_projection_from_storage(projection: Any) -> Any:
    if not isinstance(projection, dict) or projection.get(STORAGE_PROJECTION_CODEC_KEY) is None:
        return projection
    return _alias_shared_refs(_codec_call('codecs.projection.decode', {'projection': projection}, strict=True), projection.get(STORAGE_PROJECTION_CODEC_KEY))


def encode_projection_sequence_for_storage(projections: Any, *, accept_stored: bool = False) -> list[dict[str, Any]]:
    return _codec_call('codecs.projection.encode_sequence', {'projections': projections, 'accept_stored': accept_stored}, strict=True)


def decode_projection_sequence_from_storage(projections: Any) -> list[dict[str, Any]]:
    decoded = _codec_call('codecs.projection.decode_sequence', {'projections': projections}, strict=True)
    if isinstance(projections, list) and isinstance(decoded, list):
        for orig, dec in zip(projections, decoded):
            if isinstance(orig, dict):
                _alias_shared_refs(dec, orig.get(STORAGE_PROJECTION_CODEC_KEY))
    return decoded


def projection_hydration_byte_upper_bound(value: Any) -> int:
    if value is None:
        return 0
    if isinstance(value, (memoryview, bytes, str)):
        raw = value.tobytes() if isinstance(value, memoryview) else (value.encode('utf-8') if isinstance(value, str) else value)
        return _codec_call('codecs.projection.hydration_upper_bound', {'raw_b64': _b64(raw)})
    try:
        return _codec_call('codecs.projection.hydration_upper_bound', {'value': value}, strict=True)
    except ProjectionCodecError:
        raise
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        raise ProjectionCodecError('stored projection is not serializable') from exc


def encode_archived_message_sequence_with_metrics(messages: Any, *, accept_stored: bool = False) -> ArchivedMessageSequenceEncoding:
    try:
        res = _codec_call('codecs.archived_message.encode', {'messages': messages, 'accept_stored': accept_stored, **_arch_limits()}, strict=True)
    except ProjectionCodecError:
        raise
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        raise ArchivedMessageCodecError('invalid stored archived-message codec: message is not serializable') from exc
    return ArchivedMessageSequenceEncoding(
        stored_document=JsonBytes(base64.b64decode(res['stored_document_b64'])),
        projection_encoded_messages=int(res['projection_encoded_messages']),
        compressed_messages=int(res['compressed_messages']),
        projected_document_bytes=int(res['projected_document_bytes']),
    )


def encode_archived_message_sequence_for_storage(messages: Any, *, accept_stored: bool = False) -> list[dict[str, Any]]:
    return encode_archived_message_sequence_with_metrics(messages, accept_stored=accept_stored).stored_messages


def decode_archived_message_sequence_from_storage(messages: Any) -> list[dict[str, Any]]:
    return _codec_call('codecs.archived_message.decode', {'messages': messages, **_arch_limits()}, strict=True)


def command_receipt_key_v2(command_id: str) -> bytes:
    return bytes.fromhex(_codec_call('codecs.receipt.key_v2', {'command_id': command_id if isinstance(command_id, str) else None})['key_hex'])


def command_receipt_identity_v2(command_id: str, operation: str, request_digest: str) -> tuple[bytes, bytes]:
    res = _codec_call('codecs.receipt.identity_v2', {
        'command_id': command_id if isinstance(command_id, str) else None,
        'operation': operation if isinstance(operation, str) else None,
        'request_digest': request_digest if isinstance(request_digest, str) else None,
    })
    return bytes.fromhex(res['key_hex']), bytes.fromhex(res['digest_hex'])


def decode_command_receipt_lookup(rows: Sequence[Mapping[str, Any]]) -> tuple[bool, Any]:
    encoded_rows = []
    for row in rows:
        item = dict(row)
        raw = item.get('response_json')
        if isinstance(raw, (bytes, memoryview)):
            item['response_json_b64'] = _b64(raw.tobytes() if isinstance(raw, memoryview) else raw)
            item.pop('response_json', None)
        encoded_rows.append(item)
    res = _codec_call('codecs.receipt.decode_lookup', {'rows': encoded_rows, 'threshold_bytes': RECEIPT_COMPRESSION_THRESHOLD_BYTES})
    return bool(res['found']), res['response']


def encode_receipt_response(response: Any) -> bytes:
    try:
        res = _codec_call('codecs.receipt.encode', {'response': response, 'threshold_bytes': RECEIPT_COMPRESSION_THRESHOLD_BYTES}, strict=True)
    except StorageError:
        raise
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        raise StorageError('database_protocol_error', 'Command response is not serializable for a receipt') from exc
    return base64.b64decode(res['bytes_b64'])


def decode_receipt_response(value: Any) -> Any:
    raw = _to_raw_bytes(value, 'Stored command receipt has an invalid type')
    return _codec_call('codecs.receipt.decode', {'bytes_b64': _b64(raw), 'threshold_bytes': RECEIPT_COMPRESSION_THRESHOLD_BYTES})


def encode_task_event_payload(raw: bytes) -> bytes:
    if not isinstance(raw, bytes):
        raise StorageError('database_protocol_error', 'Task event encoding requires JSON bytes')
    raw_bytes = bytes(raw)
    res = _codec_call('codecs.task_event.encode', {'bytes_b64': _b64(raw_bytes), **_task_event_limits()})
    return raw_bytes if res['unchanged'] else base64.b64decode(res['bytes_b64'])


def task_event_decoded_size(value: Any) -> int:
    raw = _to_raw_bytes(value, 'Stored task event has an invalid payload type')
    return int(_codec_call('codecs.task_event.decoded_size', {'bytes_b64': _b64(raw), **_task_event_limits()}))


def decode_task_event_payload(value: Any) -> bytes:
    raw = _to_raw_bytes(value, 'Stored task event has an invalid payload type')
    return base64.b64decode(_codec_call('codecs.task_event.decode', {'bytes_b64': _b64(raw), **_task_event_limits()})['bytes_b64'])


def encode_task_result_fields_for_storage(value: Any, *, accept_stored: bool = False) -> TaskResultFieldEncoding:
    validate_finite_json_numbers(value)
    try:
        res = _codec_call('codecs.task_result_field.encode', {'value': value, 'accept_stored': accept_stored, **_task_result_limits()}, strict=True)
    except ProjectionCodecError:
        raise
    except (TypeError, ValueError, UnicodeEncodeError) as exc:
        raise TaskResultFieldCodecError('invalid stored task-result field codec: task result is not serializable') from exc
    compressed = tuple(res['compressed_fields'])
    return TaskResultFieldEncoding(
        stored_value=value if (not compressed and not accept_stored) else res['stored_value'],
        stored_document=JsonBytes(base64.b64decode(res['stored_document_b64'])),
        compressed_fields=compressed,
    )


def decode_task_result_fields_from_storage(value: Any, *, fields: Collection[str] | None = None) -> Any:
    if not isinstance(value, Mapping):
        return value
    return _codec_call('codecs.task_result_field.decode', {'value': dict(value), 'fields': None if fields is None else list(fields), **_task_result_limits()}, strict=True)


def projection_head_state(row: Mapping[str, Any]) -> TurnProjectionHeadState:
    res = _codec_call('codecs.projection_head_state', {'row': dict(row)})
    return TurnProjectionHeadState(res['materialized_revision'], res['patch_count'], res['patch_bytes'], res['checkpoint_revision'])


def conversation_change_envelope(*, conversation_id: str, sync_sequence: int, change_type: str, occurred_at: int, payload: Mapping[str, Any], turn_id: str = '', attempt_id: str = '') -> dict[str, Any]:
    return _codec_call('codecs.conversation_change_envelope', {
        'conversation_id': conversation_id, 'sync_sequence': sync_sequence, 'change_type': change_type,
        'occurred_at': occurred_at, 'payload': dict(payload), 'turn_id': turn_id, 'attempt_id': attempt_id,
    })


def tool_result_content_digest(content: str, encoded: bytes, media_type: str) -> str:
    from lib.tool_results.tool_result_query_contract import MEDIA_TYPE
    return _codec_call('codecs.tool_result_content_digest', {'content': content, 'encoded_b64': _b64(encoded), 'media_type': media_type, 'query_media_type': MEDIA_TYPE})


def load_json_document(value: Any) -> Any:
    if isinstance(value, DecodedJsonString):
        return str(value)
    if value is None or isinstance(value, (list, int, float, bool)):
        return value
    if isinstance(value, dict):
        return _codec_call('codecs.load_json_document', {'value': value})
    raw = bytes(value) if isinstance(value, JsonBytes) else (value.tobytes() if isinstance(value, memoryview) else (value.encode('utf-8') if isinstance(value, str) else value))
    return _codec_call('codecs.load_json_document', {'raw_b64': _b64(raw)})


def load_record_value(namespace: str, raw_value: Any) -> Any:
    value = load_json_document(raw_value)
    if namespace == 'task_results':
        try:
            return decode_task_result_fields_from_storage(value)
        except ProjectionCodecError as exc:
            raise StorageError('database_integrity', 'Stored task result field encoding is invalid') from exc
    return value

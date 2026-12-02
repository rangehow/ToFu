"""Stateless SQL-authority storage format codecs for offline Tofu-DB migration.

Relocated from the retired Python ``lib.storage_authority_sql`` package so
offline SQLite -> Tofu-DB migration and its unit tests stay decoupled from the
deleted Python sidecar runtime. All live SQL operations run in Rust
``packages/tofu-sql-authority``.
"""

from __future__ import annotations

import base64
import binascii
from collections.abc import Collection, Mapping, Sequence
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import struct
from typing import Any
import zlib

import orjson

from lib.storage.errors import COMMAND_ID_REUSED_MESSAGE, StorageError
from lib.storage.protocol import MAX_FRAME_BYTES, validate_finite_json_numbers


_REPO_ROOT = Path(__file__).resolve().parents[3]
_TOFUDB_IR_RECEIPTS = json.loads(
    (_REPO_ROOT / "contracts" / "tofudb_ir_v1.json").read_text(encoding="utf-8")
)["commandReceipts"]


class JsonBytes(bytes):
    """A UTF-8 JSON document bound for a logical ``JSONDOC`` column."""

    __slots__ = ()


class DecodedJsonString(str):
    """A driver-decoded JSON string, distinct from encoded JSON text."""

    __slots__ = ()


# ── Projection codec ─────────────────────────────────────────────────────────
STORAGE_PROJECTION_CODEC_KEY = "_tofuStorageProjectionCodec"
STORAGE_PROJECTION_CODEC_VERSION = 1
STORAGE_PROJECTION_MAX_HYDRATION_RATIO = 2


class ProjectionCodecError(ValueError):
    """The private projection reference envelope is malformed or incomplete."""


def _segment_tool_call_id(segment: dict[str, Any]) -> str:
    value = segment.get("id") or segment.get("toolCallId")
    return value if isinstance(value, str) else ""


def _unique_tool_rounds_by_id(tool_rounds: list[Any]) -> dict[str, dict[str, Any]]:
    indexed: dict[str, dict[str, Any]] = {}
    duplicate_ids: set[str] = set()
    for candidate in tool_rounds:
        if not isinstance(candidate, dict):
            continue
        tool_call_id = candidate.get("toolCallId")
        if not isinstance(tool_call_id, str) or not tool_call_id:
            continue
        if tool_call_id in indexed:
            duplicate_ids.add(tool_call_id)
            continue
        indexed[tool_call_id] = candidate
    for tool_call_id in duplicate_ids:
        indexed.pop(tool_call_id, None)
    return indexed


def _is_projection_shape(value: Any) -> bool:
    return (
        isinstance(value, dict)
        and isinstance(value.get("segments"), list)
        and isinstance(value.get("toolRounds"), list)
    )


def _unique_segment_tool_call_ids(segments: list[Any]) -> set[str]:
    counts: dict[str, int] = {}
    for candidate in segments:
        if not isinstance(candidate, dict):
            continue
        tool_call_id = _segment_tool_call_id(candidate)
        if tool_call_id:
            counts[tool_call_id] = counts.get(tool_call_id, 0) + 1
    return {tool_call_id for tool_call_id, count in counts.items() if count == 1}


def _proj_codec_error(reason: str) -> ProjectionCodecError:
    return ProjectionCodecError(f"invalid stored projection codec: {reason}")


def encode_projection_for_storage(projection: Any) -> Any:
    if not _is_projection_shape(projection):
        return projection
    if STORAGE_PROJECTION_CODEC_KEY in projection:
        raise _proj_codec_error("public projection uses the reserved codec key")

    segments = projection["segments"]
    tool_rounds_by_id = _unique_tool_rounds_by_id(projection["toolRounds"])
    unique_segment_ids = _unique_segment_tool_call_ids(segments)
    encoded_segments: list[Any] | None = None
    references: list[dict[str, Any]] = []

    for segment_index, candidate in enumerate(segments):
        if not isinstance(candidate, dict):
            continue
        tool_call_id = _segment_tool_call_id(candidate)
        if tool_call_id not in unique_segment_ids:
            continue
        tool_round = tool_rounds_by_id.get(tool_call_id)
        if tool_round is None:
            continue

        input_from_tool_round = (
            "input" in candidate
            and "toolArgs" in tool_round
            and candidate["input"] == tool_round["toolArgs"]
        )
        result = candidate.get("result")
        result_content_from_tool_round = (
            isinstance(result, dict)
            and "content" in result
            and "toolContent" in tool_round
            and result["content"] == tool_round["toolContent"]
        )
        if not input_from_tool_round and not result_content_from_tool_round:
            continue

        if encoded_segments is None:
            encoded_segments = list(segments)
        encoded_segment = dict(candidate)
        reference: dict[str, Any] = {
            "segmentIndex": segment_index,
            "toolCallId": tool_call_id,
        }
        if input_from_tool_round:
            encoded_segment.pop("input", None)
            reference["inputFromToolRound"] = True
        if result_content_from_tool_round:
            encoded_result = dict(result)
            encoded_result.pop("content", None)
            encoded_segment["result"] = encoded_result
            reference["resultContentFromToolRound"] = True
        encoded_segments[segment_index] = encoded_segment
        references.append(reference)

    if not references or encoded_segments is None:
        return projection

    encoded_projection = dict(projection)
    encoded_projection["segments"] = encoded_segments
    encoded_projection[STORAGE_PROJECTION_CODEC_KEY] = {
        "version": STORAGE_PROJECTION_CODEC_VERSION,
        "segmentToolRoundReferences": references,
    }
    return encoded_projection


def decode_projection_from_storage(projection: Any) -> Any:
    if not isinstance(projection, dict):
        return projection
    codec = projection.get(STORAGE_PROJECTION_CODEC_KEY)
    if codec is None:
        return projection
    if not _is_projection_shape(projection):
        raise _proj_codec_error("projection shape is missing")
    if not isinstance(codec, dict):
        raise _proj_codec_error("codec envelope is not an object")
    version = codec.get("version")
    if (
        not isinstance(version, int)
        or isinstance(version, bool)
        or version != STORAGE_PROJECTION_CODEC_VERSION
    ):
        raise _proj_codec_error("unsupported codec version")
    references = codec.get("segmentToolRoundReferences")
    segments = projection["segments"]
    if (
        not isinstance(references, list)
        or not references
        or len(references) > len(segments)
    ):
        raise _proj_codec_error("reference list is invalid")

    tool_rounds_by_id = _unique_tool_rounds_by_id(projection["toolRounds"])
    decoded_segments = list(segments)
    referenced_segment_indexes: set[int] = set()
    referenced_tool_call_ids: set[str] = set()

    for reference in references:
        if not isinstance(reference, dict):
            raise _proj_codec_error("reference is not an object")
        segment_index = reference.get("segmentIndex")
        if (
            not isinstance(segment_index, int)
            or isinstance(segment_index, bool)
            or segment_index < 0
            or segment_index >= len(segments)
            or segment_index in referenced_segment_indexes
        ):
            raise _proj_codec_error("segment index is invalid")
        referenced_segment_indexes.add(segment_index)

        tool_call_id = reference.get("toolCallId")
        if (
            not isinstance(tool_call_id, str)
            or not tool_call_id
            or tool_call_id in referenced_tool_call_ids
        ):
            raise _proj_codec_error("tool-call identity is invalid")
        referenced_tool_call_ids.add(tool_call_id)
        candidate = decoded_segments[segment_index]
        if (
            not isinstance(candidate, dict)
            or _segment_tool_call_id(candidate) != tool_call_id
        ):
            raise _proj_codec_error("segment identity does not match reference")
        tool_round = tool_rounds_by_id.get(tool_call_id)
        if tool_round is None:
            raise _proj_codec_error("referenced tool round is absent or ambiguous")

        restore_input = reference.get("inputFromToolRound") is True
        restore_result_content = (
            reference.get("resultContentFromToolRound") is True
        )
        if not restore_input and not restore_result_content:
            raise _proj_codec_error("reference contains no restorable field")

        decoded_segment = dict(candidate)
        if restore_input and "input" not in decoded_segment:
            if "toolArgs" not in tool_round:
                raise _proj_codec_error("referenced tool arguments are absent")
            decoded_segment["input"] = tool_round["toolArgs"]
        if restore_result_content:
            result = decoded_segment.get("result")
            if not isinstance(result, dict):
                raise _proj_codec_error("segment result is not an object")
            decoded_result = dict(result)
            if "content" not in decoded_result:
                if "toolContent" not in tool_round:
                    raise _proj_codec_error("referenced tool result is absent")
                decoded_result["content"] = tool_round["toolContent"]
            decoded_segment["result"] = dict(sorted(decoded_result.items()))
        decoded_segments[segment_index] = dict(sorted(decoded_segment.items()))

    decoded_projection = dict(projection)
    decoded_projection.pop(STORAGE_PROJECTION_CODEC_KEY, None)
    decoded_projection["segments"] = decoded_segments
    return dict(sorted(decoded_projection.items()))


def encode_projection_sequence_for_storage(
    projections: Any,
    *,
    accept_stored: bool = False,
) -> list[dict[str, Any]]:
    if not isinstance(projections, list):
        raise _proj_codec_error("projection sequence is not an array")
    encoded: list[dict[str, Any]] = []
    for candidate in projections:
        if not isinstance(candidate, dict):
            raise _proj_codec_error("projection sequence member is not an object")
        public = (
            decode_projection_from_storage(candidate)
            if accept_stored else candidate
        )
        encoded.append(encode_projection_for_storage(public))
    return encoded


def decode_projection_sequence_from_storage(projections: Any) -> list[dict[str, Any]]:
    if not isinstance(projections, list):
        raise _proj_codec_error("projection sequence is not an array")
    decoded: list[dict[str, Any]] = []
    for candidate in projections:
        if not isinstance(candidate, dict):
            raise _proj_codec_error("projection sequence member is not an object")
        value = decode_projection_from_storage(candidate)
        if not isinstance(value, dict):
            raise _proj_codec_error("decoded projection member is not an object")
        decoded.append(value)
    return decoded


def projection_hydration_byte_upper_bound(value: Any) -> int:
    if value is None:
        return 0
    if isinstance(value, memoryview):
        encoded = value.tobytes()
        has_codec = STORAGE_PROJECTION_CODEC_KEY.encode() in encoded
    elif isinstance(value, bytes):
        encoded = value
        has_codec = STORAGE_PROJECTION_CODEC_KEY.encode() in encoded
    elif isinstance(value, str):
        encoded = value.encode("utf-8")
        has_codec = STORAGE_PROJECTION_CODEC_KEY in value
    else:
        try:
            encoded = orjson.dumps(value, option=orjson.OPT_SORT_KEYS)
        except (TypeError, orjson.JSONEncodeError) as exc:
            raise ProjectionCodecError("stored projection is not serializable") from exc
        has_codec = isinstance(value, dict) and STORAGE_PROJECTION_CODEC_KEY in value
    ratio = STORAGE_PROJECTION_MAX_HYDRATION_RATIO if has_codec else 1
    return len(encoded) * ratio


# ── Archived message codec ───────────────────────────────────────────────────
ARCHIVED_MESSAGE_CODEC_KEY = "_tofuArchivedMessageCodec"
ARCHIVED_MESSAGE_CODEC_VERSION = 1
ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES = 64 * 1024
MAX_DECODED_ARCHIVED_MESSAGE_BYTES = MAX_FRAME_BYTES
MAX_STORED_ARCHIVED_MESSAGE_PAYLOAD_BYTES = MAX_FRAME_BYTES
_ARCHIVED_MESSAGE_ENCODING = "zlib-base64"
_ARCHIVED_MESSAGE_CODEC_FIELDS = frozenset(
    {"version", "encoding", "decodedBytes", "payload"}
)


class ArchivedMessageCodecError(ProjectionCodecError):
    """One frozen message compression envelope is invalid."""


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
            raise _arch_codec_error("encoded message sequence is not an array")
        return value


def _arch_codec_error(reason: str) -> ArchivedMessageCodecError:
    return ArchivedMessageCodecError(f"invalid stored archived-message codec: {reason}")


def _compress_projected_message(message: dict[str, Any]) -> dict[str, Any]:
    if ARCHIVED_MESSAGE_CODEC_KEY in message:
        raise _arch_codec_error("public message uses the reserved codec key")
    try:
        raw = orjson.dumps(message, option=orjson.OPT_SORT_KEYS)
    except (TypeError, orjson.JSONEncodeError) as exc:
        raise _arch_codec_error("message is not serializable") from exc
    if len(raw) > MAX_DECODED_ARCHIVED_MESSAGE_BYTES:
        raise _arch_codec_error("decoded message exceeds its byte budget")
    if len(raw) < ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES:
        return message

    compressed = zlib.compress(raw, level=1)
    envelope = {
        ARCHIVED_MESSAGE_CODEC_KEY: {
            "version": ARCHIVED_MESSAGE_CODEC_VERSION,
            "encoding": _ARCHIVED_MESSAGE_ENCODING,
            "decodedBytes": len(raw),
            "payload": base64.b64encode(compressed).decode("ascii"),
        }
    }
    encoded = orjson.dumps(envelope, option=orjson.OPT_SORT_KEYS)
    return envelope if len(encoded) < len(raw) else message


def encode_archived_message_sequence_with_metrics(
    messages: Any,
    *,
    accept_stored: bool = False,
) -> ArchivedMessageSequenceEncoding:
    public_messages = (
        decode_archived_message_sequence_from_storage(messages)
        if accept_stored else messages
    )
    if not isinstance(public_messages, list):
        raise _arch_codec_error("message sequence is not an array")
    for message in public_messages:
        if not isinstance(message, dict):
            raise _arch_codec_error("message sequence member is not an object")
        if ARCHIVED_MESSAGE_CODEC_KEY in message:
            raise _arch_codec_error("public message uses the reserved codec key")

    projected_messages = encode_projection_sequence_for_storage(public_messages)
    stored_messages = [_compress_projected_message(m) for m in projected_messages]
    projection_encoded_messages = sum(
        STORAGE_PROJECTION_CODEC_KEY in m for m in projected_messages
    )
    compressed_messages = sum(
        ARCHIVED_MESSAGE_CODEC_KEY in m for m in stored_messages
    )
    try:
        projected_document_bytes = len(
            orjson.dumps(projected_messages, option=orjson.OPT_SORT_KEYS)
        )
        del projected_messages
        stored_document = JsonBytes(
            orjson.dumps(stored_messages, option=orjson.OPT_SORT_KEYS)
        )
    except (TypeError, orjson.JSONEncodeError) as exc:
        raise _arch_codec_error("message sequence is not serializable") from exc
    return ArchivedMessageSequenceEncoding(
        stored_document=stored_document,
        projection_encoded_messages=projection_encoded_messages,
        compressed_messages=compressed_messages,
        projected_document_bytes=projected_document_bytes,
    )


def encode_archived_message_sequence_for_storage(
    messages: Any,
    *,
    accept_stored: bool = False,
) -> list[dict[str, Any]]:
    return encode_archived_message_sequence_with_metrics(
        messages, accept_stored=accept_stored
    ).stored_messages


def _decode_compressed_message(message: dict[str, Any]) -> dict[str, Any]:
    if set(message) != {ARCHIVED_MESSAGE_CODEC_KEY}:
        raise _arch_codec_error("compression envelope has sibling fields")
    envelope = message.get(ARCHIVED_MESSAGE_CODEC_KEY)
    if not isinstance(envelope, dict):
        raise _arch_codec_error("compression envelope is not an object")
    if set(envelope) != _ARCHIVED_MESSAGE_CODEC_FIELDS:
        raise _arch_codec_error("compression envelope fields are invalid")
    version = envelope.get("version")
    if (
        not isinstance(version, int)
        or isinstance(version, bool)
        or version != ARCHIVED_MESSAGE_CODEC_VERSION
    ):
        raise _arch_codec_error("compression envelope version is unsupported")
    if envelope.get("encoding") != _ARCHIVED_MESSAGE_ENCODING:
        raise _arch_codec_error("compression envelope encoding is unsupported")
    decoded_bytes = envelope.get("decodedBytes")
    if (
        not isinstance(decoded_bytes, int)
        or isinstance(decoded_bytes, bool)
        or decoded_bytes < ARCHIVED_MESSAGE_COMPRESSION_MIN_BYTES
        or decoded_bytes > MAX_DECODED_ARCHIVED_MESSAGE_BYTES
    ):
        raise _arch_codec_error("decoded message length is invalid")
    payload = envelope.get("payload")
    if (
        not isinstance(payload, str)
        or not payload
        or len(payload) > MAX_STORED_ARCHIVED_MESSAGE_PAYLOAD_BYTES
    ):
        raise _arch_codec_error("compressed message payload is invalid")
    try:
        compressed = base64.b64decode(payload, validate=True)
    except (binascii.Error, ValueError) as exc:
        raise _arch_codec_error("compressed message base64 is invalid") from exc
    if not compressed:
        raise _arch_codec_error("compressed message payload is empty")

    decompressor = zlib.decompressobj()
    try:
        raw = decompressor.decompress(compressed, decoded_bytes + 1)
    except zlib.error as exc:
        raise _arch_codec_error("compressed message payload is corrupt") from exc
    if (
        len(raw) != decoded_bytes
        or not decompressor.eof
        or decompressor.unconsumed_tail
        or decompressor.unused_data
    ):
        raise _arch_codec_error("compressed message length mismatched")
    try:
        decoded = orjson.loads(raw)
    except orjson.JSONDecodeError as exc:
        raise _arch_codec_error("decoded message JSON is invalid") from exc
    if not isinstance(decoded, dict):
        raise _arch_codec_error("decoded message is not an object")
    if ARCHIVED_MESSAGE_CODEC_KEY in decoded:
        raise _arch_codec_error("nested compression envelope is invalid")
    return decoded


def decode_archived_message_sequence_from_storage(messages: Any) -> list[dict[str, Any]]:
    if not isinstance(messages, list):
        raise _arch_codec_error("message sequence is not an array")
    decoded_messages: list[dict[str, Any]] = []
    for candidate in messages:
        if not isinstance(candidate, dict):
            raise _arch_codec_error("message sequence member is not an object")
        projected = (
            _decode_compressed_message(candidate)
            if ARCHIVED_MESSAGE_CODEC_KEY in candidate
            else candidate
        )
        decoded = decode_projection_from_storage(projected)
        if not isinstance(decoded, dict):
            raise _arch_codec_error("decoded message is not an object")
        decoded_messages.append(decoded)
    return decoded_messages


# ── Command receipt codec ────────────────────────────────────────────────────
RECEIPT_COMPRESSION_THRESHOLD_BYTES: int = int(
    _TOFUDB_IR_RECEIPTS["compressionThresholdBytes"]
)
MAX_INLINE_RECEIPT_BYTES: int = int(_TOFUDB_IR_RECEIPTS["maximumInlineBytes"])
COMPRESSED_RECEIPT_MAGIC = b"tofu.receipt.zlib.v1\x00"
_RECEIPT_MAGIC_PREFIX = b"tofu.receipt."
_DECODED_LENGTH = struct.Struct("!I")
_COMMAND_KEY_DOMAIN = b"tofu.command-receipt.command.v2\x00"

COMMAND_RECEIPT_LOOKUP_SQL = (
    "SELECT 'legacy' AS receipt_format, "
    "CASE WHEN operation = ? AND request_digest = ? THEN 1 ELSE 0 END "
    "AS request_matches, response_json FROM storage_command_receipts "
    "WHERE command_id = ? UNION ALL "
    "SELECT 'v2' AS receipt_format, "
    "CASE WHEN operation = ? AND request_digest = ? THEN 1 ELSE 0 END "
    "AS request_matches, response_json FROM storage_command_receipts_v2 "
    "WHERE command_key = ?"
)


def command_receipt_key_v2(command_id: str) -> bytes:
    if not isinstance(command_id, str) or not command_id:
        raise StorageError("database_protocol_error", "A valid command_id is required")
    return hashlib.sha256(_COMMAND_KEY_DOMAIN + command_id.encode("utf-8")).digest()


def command_receipt_identity_v2(
    command_id: str,
    operation: str,
    request_digest: str,
) -> tuple[bytes, bytes]:
    if not isinstance(operation, str) or not operation:
        raise StorageError("database_protocol_error", "A valid receipt operation is required")
    if not isinstance(request_digest, str):
        raise StorageError("database_protocol_error", "A valid request digest is required")
    try:
        digest_bytes = bytes.fromhex(request_digest)
    except ValueError as exc:
        raise StorageError("database_protocol_error", "A valid request digest is required") from exc
    if len(digest_bytes) != hashlib.sha256().digest_size:
        raise StorageError("database_protocol_error", "A valid request digest is required")
    return command_receipt_key_v2(command_id), digest_bytes


def decode_command_receipt_lookup(rows: Sequence[Mapping[str, Any]]) -> tuple[bool, Any]:
    if not rows:
        return False, None
    if len(rows) != 1:
        raise StorageError(
            "database_integrity", "Command receipt exists in multiple storage formats"
        )
    row = rows[0]
    if row.get("receipt_format") not in {"legacy", "v2"}:
        raise StorageError("database_integrity", "Stored command receipt format is invalid")
    request_matches = row.get("request_matches")
    if request_matches not in (0, 1, False, True):
        raise StorageError("database_integrity", "Stored command receipt match is invalid")
    if not bool(request_matches):
        raise StorageError("database_conflict", COMMAND_ID_REUSED_MESSAGE)
    return True, decode_receipt_response(row.get("response_json"))


def encode_receipt_response(response: Any) -> bytes:
    try:
        raw = orjson.dumps(response, option=orjson.OPT_SORT_KEYS)
    except (TypeError, orjson.JSONEncodeError) as exc:
        raise StorageError(
            "database_protocol_error", "Command response is not serializable for a receipt"
        ) from exc
    if len(raw) <= RECEIPT_COMPRESSION_THRESHOLD_BYTES or len(raw) > 0xFFFF_FFFF:
        return raw
    encoded = (
        COMPRESSED_RECEIPT_MAGIC
        + _DECODED_LENGTH.pack(len(raw))
        + zlib.compress(raw, level=1)
    )
    return encoded if len(encoded) < len(raw) else raw


def _receipt_bytes(value: Any) -> bytes:
    if isinstance(value, memoryview):
        return value.tobytes()
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode("utf-8")
    raise StorageError("database_integrity", "Stored command receipt has an invalid type")


def _decode_receipt_json(value: bytes) -> Any:
    try:
        return orjson.loads(value)
    except orjson.JSONDecodeError as exc:
        raise StorageError("database_integrity", "Stored command receipt JSON is invalid") from exc


def decode_receipt_response(value: Any) -> Any:
    encoded = _receipt_bytes(value)
    if not encoded.startswith(COMPRESSED_RECEIPT_MAGIC):
        if encoded.startswith(_RECEIPT_MAGIC_PREFIX):
            raise StorageError(
                "database_integrity", "Stored command receipt uses an unsupported codec"
            )
        return _decode_receipt_json(encoded)

    header_start = len(COMPRESSED_RECEIPT_MAGIC)
    payload_start = header_start + _DECODED_LENGTH.size
    if len(encoded) <= payload_start:
        raise StorageError("database_integrity", "Stored compressed receipt is truncated")
    (decoded_length,) = _DECODED_LENGTH.unpack(encoded[header_start:payload_start])
    if decoded_length <= RECEIPT_COMPRESSION_THRESHOLD_BYTES:
        raise StorageError("database_integrity", "Stored compressed receipt length is invalid")

    decompressor = zlib.decompressobj()
    try:
        raw = decompressor.decompress(encoded[payload_start:], decoded_length + 1)
    except zlib.error as exc:
        raise StorageError("database_integrity", "Stored compressed receipt is corrupt") from exc
    if (
        len(raw) != decoded_length
        or not decompressor.eof
        or decompressor.unconsumed_tail
        or decompressor.unused_data
    ):
        raise StorageError("database_integrity", "Stored compressed receipt length mismatched")
    return _decode_receipt_json(raw)


# ── Task-event payload codec ─────────────────────────────────────────────────
TASK_EVENT_COMPRESSION_MIN_BYTES = 64 * 1024
MAX_DECODED_TASK_EVENT_BYTES = MAX_FRAME_BYTES
MAX_STORED_TASK_EVENT_BYTES = MAX_FRAME_BYTES
COMPRESSED_TASK_EVENT_MAGIC = b"tofu.task-event.zlib.v1\x00"
_TASK_EVENT_MAGIC_PREFIX = b"tofu.task-event."


def _task_event_payload_bytes(value: Any) -> bytes:
    if isinstance(value, memoryview):
        return value.tobytes()
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode("utf-8")
    raise StorageError("database_integrity", "Stored task event has an invalid payload type")


def encode_task_event_payload(raw: bytes) -> bytes:
    if not isinstance(raw, bytes):
        raise StorageError("database_protocol_error", "Task event encoding requires JSON bytes")
    raw = bytes(raw)
    if len(raw) > MAX_DECODED_TASK_EVENT_BYTES:
        raise StorageError("database_protocol_error", "Task event exceeds its decoded byte budget")
    if len(raw) < TASK_EVENT_COMPRESSION_MIN_BYTES:
        return raw
    compressed = zlib.compress(raw, level=1)
    encoded = COMPRESSED_TASK_EVENT_MAGIC + _DECODED_LENGTH.pack(len(raw)) + compressed
    return encoded if len(encoded) < len(raw) else raw


def _task_event_decoded_size_from_encoded(encoded: bytes) -> int:
    if len(encoded) > MAX_STORED_TASK_EVENT_BYTES:
        raise StorageError("database_integrity", "Stored task event exceeds its byte budget")
    if not encoded.startswith(COMPRESSED_TASK_EVENT_MAGIC):
        if encoded.startswith(_TASK_EVENT_MAGIC_PREFIX):
            raise StorageError(
                "database_integrity", "Stored task event uses an unsupported codec"
            )
        return len(encoded)

    header_start = len(COMPRESSED_TASK_EVENT_MAGIC)
    payload_start = header_start + _DECODED_LENGTH.size
    if len(encoded) <= payload_start:
        raise StorageError("database_integrity", "Stored compressed task event is truncated")
    (decoded_length,) = _DECODED_LENGTH.unpack(encoded[header_start:payload_start])
    if (
        decoded_length < TASK_EVENT_COMPRESSION_MIN_BYTES
        or decoded_length > MAX_DECODED_TASK_EVENT_BYTES
    ):
        raise StorageError("database_integrity", "Stored compressed task-event length is invalid")
    return decoded_length


def task_event_decoded_size(value: Any) -> int:
    return _task_event_decoded_size_from_encoded(_task_event_payload_bytes(value))


def decode_task_event_payload(value: Any) -> bytes:
    encoded = _task_event_payload_bytes(value)
    decoded_length = _task_event_decoded_size_from_encoded(encoded)
    if not encoded.startswith(COMPRESSED_TASK_EVENT_MAGIC):
        return encoded

    payload_start = len(COMPRESSED_TASK_EVENT_MAGIC) + _DECODED_LENGTH.size
    decompressor = zlib.decompressobj()
    try:
        raw = decompressor.decompress(encoded[payload_start:], decoded_length + 1)
    except zlib.error as exc:
        raise StorageError("database_integrity", "Stored compressed task event is corrupt") from exc
    if (
        len(raw) != decoded_length
        or not decompressor.eof
        or decompressor.unconsumed_tail
        or decompressor.unused_data
    ):
        raise StorageError(
            "database_integrity", "Stored compressed task-event length mismatched"
        )
    return raw


# ── Task-result field codec ──────────────────────────────────────────────────
TASK_RESULT_FIELD_CODEC_KEY = "_tofuTaskResultFieldCodec"
TASK_RESULT_FIELD_CODEC_VERSION = 1
TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES = 32 * 1024
MAX_DECODED_TASK_RESULT_FIELD_BYTES = MAX_FRAME_BYTES
MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES = MAX_FRAME_BYTES
TASK_RESULT_COMPRESSIBLE_FIELDS = (
    "segments",
    "metadata",
    "tool_rounds",
    "content",
    "thinking",
    "error",
)
_TASK_RESULT_FIELD_ENCODING = "zlib-base64"
_TASK_RESULT_FIELD_CODEC_FIELDS = frozenset(
    {"version", "encoding", "decodedBytes", "payload"}
)


class TaskResultFieldCodecError(ProjectionCodecError):
    """One private task-result field envelope is invalid."""


@dataclass(frozen=True, slots=True)
class TaskResultFieldEncoding:
    stored_value: Any
    stored_document: bytes
    compressed_fields: tuple[str, ...]

    @property
    def stored_document_bytes(self) -> int:
        return len(self.stored_document)


def _tr_codec_error(reason: str) -> TaskResultFieldCodecError:
    return TaskResultFieldCodecError(f"invalid stored task-result field codec: {reason}")


def _serialized_task_result_document(value: Any) -> bytes:
    validate_finite_json_numbers(value)
    try:
        storage_value = encode_projection_for_storage(value)
        return JsonBytes(orjson.dumps(storage_value, option=orjson.OPT_SORT_KEYS))
    except ProjectionCodecError:
        raise
    except (TypeError, orjson.JSONEncodeError) as exc:
        raise _tr_codec_error("task result is not serializable") from exc


def _encoded_text_field(text: str) -> dict[str, Any] | str:
    source = text.encode("utf-8")
    if len(source) > MAX_DECODED_TASK_RESULT_FIELD_BYTES:
        raise _tr_codec_error("decoded field exceeds its byte budget")
    if len(source) < TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES:
        return text
    compressed = zlib.compress(source, level=1)
    payload = base64.b64encode(compressed).decode("ascii")
    if len(payload) > MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES:
        return text
    envelope = {
        TASK_RESULT_FIELD_CODEC_KEY: {
            "version": TASK_RESULT_FIELD_CODEC_VERSION,
            "encoding": _TASK_RESULT_FIELD_ENCODING,
            "decodedBytes": len(source),
            "payload": payload,
        }
    }
    encoded = orjson.dumps(envelope, option=orjson.OPT_SORT_KEYS)
    return envelope if len(encoded) < len(source) else text


def encode_task_result_fields_for_storage(
    value: Any,
    *,
    accept_stored: bool = False,
) -> TaskResultFieldEncoding:
    public_value = (
        decode_task_result_fields_from_storage(value) if accept_stored else value
    )
    if not isinstance(public_value, Mapping):
        return TaskResultFieldEncoding(
            stored_value=public_value,
            stored_document=_serialized_task_result_document(public_value),
            compressed_fields=(),
        )
    stored_value: Mapping[str, Any] | dict[str, Any] = public_value
    compressed_fields: list[str] = []
    for field in TASK_RESULT_COMPRESSIBLE_FIELDS:
        candidate = public_value.get(field)
        if isinstance(candidate, Mapping) and TASK_RESULT_FIELD_CODEC_KEY in candidate:
            raise _tr_codec_error("public field uses the reserved codec key")
        if not isinstance(candidate, str):
            continue
        encoded = _encoded_text_field(candidate)
        if encoded is candidate:
            continue
        if stored_value is public_value:
            stored_value = dict(public_value)
        stored_value[field] = encoded
        compressed_fields.append(field)
    return TaskResultFieldEncoding(
        stored_value=stored_value,
        stored_document=_serialized_task_result_document(stored_value),
        compressed_fields=tuple(compressed_fields),
    )


def _decoded_text_field(
    candidate: Mapping[str, Any],
    *,
    decoded_budget_bytes: int,
    payload_budget_bytes: int,
) -> tuple[str, int, int]:
    if set(candidate) != {TASK_RESULT_FIELD_CODEC_KEY}:
        raise _tr_codec_error("field envelope has sibling fields")
    envelope = candidate.get(TASK_RESULT_FIELD_CODEC_KEY)
    if not isinstance(envelope, Mapping):
        raise _tr_codec_error("field envelope is not an object")
    if set(envelope) != _TASK_RESULT_FIELD_CODEC_FIELDS:
        raise _tr_codec_error("field envelope fields are invalid")
    version = envelope.get("version")
    if (
        not isinstance(version, int)
        or isinstance(version, bool)
        or version != TASK_RESULT_FIELD_CODEC_VERSION
    ):
        raise _tr_codec_error("field envelope version is unsupported")
    if envelope.get("encoding") != _TASK_RESULT_FIELD_ENCODING:
        raise _tr_codec_error("field envelope encoding is unsupported")
    decoded_bytes = envelope.get("decodedBytes")
    if (
        not isinstance(decoded_bytes, int)
        or isinstance(decoded_bytes, bool)
        or decoded_bytes < TASK_RESULT_FIELD_COMPRESSION_MIN_BYTES
        or decoded_bytes > MAX_DECODED_TASK_RESULT_FIELD_BYTES
    ):
        raise _tr_codec_error("decoded field length is invalid")
    if decoded_bytes > decoded_budget_bytes:
        raise _tr_codec_error("selected decoded fields exceed their byte budget")
    payload = envelope.get("payload")
    if (
        not isinstance(payload, str)
        or not payload
        or len(payload) > MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES
    ):
        raise _tr_codec_error("compressed field payload is invalid")
    if not payload.isascii():
        raise _tr_codec_error("compressed field base64 is invalid")
    payload_bytes = len(payload)
    if payload_bytes > payload_budget_bytes:
        raise _tr_codec_error("selected stored fields exceed their byte budget")
    try:
        compressed = base64.b64decode(payload, validate=True)
    except (binascii.Error, ValueError) as exc:
        raise _tr_codec_error("compressed field base64 is invalid") from exc
    if not compressed:
        raise _tr_codec_error("compressed field payload is empty")
    decompressor = zlib.decompressobj()
    try:
        source = decompressor.decompress(compressed, decoded_bytes + 1)
    except zlib.error as exc:
        raise _tr_codec_error("compressed field payload is corrupt") from exc
    if (
        len(source) != decoded_bytes
        or not decompressor.eof
        or decompressor.unconsumed_tail
        or decompressor.unused_data
    ):
        raise _tr_codec_error("compressed field length mismatched")
    try:
        return source.decode("utf-8"), decoded_bytes, payload_bytes
    except UnicodeDecodeError as exc:
        raise _tr_codec_error("decoded field is not UTF-8") from exc


def decode_task_result_fields_from_storage(
    value: Any,
    *,
    fields: Collection[str] | None = None,
) -> Any:
    if not isinstance(value, Mapping):
        return value
    selected = (
        frozenset(TASK_RESULT_COMPRESSIBLE_FIELDS)
        if fields is None
        else frozenset(fields)
    )
    unknown = selected - frozenset(TASK_RESULT_COMPRESSIBLE_FIELDS)
    if unknown:
        raise ValueError("unknown task-result codec fields: " + ", ".join(sorted(unknown)))
    decoded: Mapping[str, Any] | dict[str, Any] = value
    decoded_bytes = 0
    payload_bytes = 0
    for field in TASK_RESULT_COMPRESSIBLE_FIELDS:
        if field not in selected:
            continue
        candidate = value.get(field)
        if not (
            isinstance(candidate, Mapping)
            and TASK_RESULT_FIELD_CODEC_KEY in candidate
        ):
            continue
        if decoded is value:
            decoded = dict(value)
        hydrated, decoded_size, payload_size = _decoded_text_field(
            candidate,
            decoded_budget_bytes=MAX_DECODED_TASK_RESULT_FIELD_BYTES - decoded_bytes,
            payload_budget_bytes=MAX_STORED_TASK_RESULT_FIELD_PAYLOAD_BYTES - payload_bytes,
        )
        decoded[field] = hydrated
        decoded_bytes += decoded_size
        payload_bytes += payload_size
    return decoded


# ── Migration helpers (projection head, record load, change envelope, digest) ─
PROJECTION_HEAD_MAX_PATCHES = 64
PROJECTION_HEAD_MAX_PATCH_BYTES = 1024 * 1024
_MISSING = object()
_CONVERSATION_SYNC_EVENT_CONTRACT = "tofu.conversation-sync.event/v1"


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


def _row_value(row: Mapping[str, Any], field: str, default: Any = _MISSING) -> Any:
    try:
        return row[field]
    except (IndexError, KeyError, TypeError):
        if default is _MISSING:
            raise StorageError("database_integrity", f"Turn row is missing {field}") from None
        return default


def _nonnegative_integer(value: Any, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise StorageError("database_integrity", f"Turn {field} must be a nonnegative integer")
    return value


def projection_head_state(row: Mapping[str, Any]) -> TurnProjectionHeadState:
    raw_checkpoint = _row_value(row, "projection_checkpoint_revision", None)
    checkpoint_revision = (
        None
        if raw_checkpoint is None
        else _nonnegative_integer(raw_checkpoint, "projection checkpoint revision")
    )
    raw_materialized = _row_value(row, "projection_materialized_revision", None)
    materialized_revision = (
        None
        if raw_materialized is None
        else _nonnegative_integer(raw_materialized, "projection materialized revision")
    )
    patch_count = _nonnegative_integer(
        _row_value(row, "projection_patch_count", 0), "projection patch count"
    )
    patch_bytes = _nonnegative_integer(
        _row_value(row, "projection_patch_bytes", 0), "projection patch bytes"
    )
    if materialized_revision is None:
        if patch_count or patch_bytes:
            raise StorageError(
                "database_integrity",
                "Materialized Turn has residual projection patch metadata",
            )
    elif (
        patch_count < 1
        or patch_count > PROJECTION_HEAD_MAX_PATCHES
        or patch_bytes < 1
        or patch_bytes > PROJECTION_HEAD_MAX_PATCH_BYTES
    ):
        raise StorageError("database_integrity", "Turn projection patch head exceeds its budget")
    if checkpoint_revision is not None:
        current_revision = _nonnegative_integer(
            _row_value(row, "projection_revision"), "projection revision"
        )
        expected_checkpoint_revision = (
            materialized_revision
            if materialized_revision is not None
            else current_revision
        )
        if checkpoint_revision != expected_checkpoint_revision:
            raise StorageError(
                "database_integrity",
                "Turn projection checkpoint revision is inconsistent",
            )
    return TurnProjectionHeadState(
        materialized_revision=materialized_revision,
        patch_count=patch_count,
        patch_bytes=patch_bytes,
        checkpoint_revision=checkpoint_revision,
    )


def conversation_change_envelope(
    *,
    conversation_id: str,
    sync_sequence: int,
    change_type: str,
    occurred_at: int,
    payload: Mapping[str, Any],
    turn_id: str = "",
    attempt_id: str = "",
) -> dict[str, Any]:
    event: dict[str, Any] = {
        "contract": _CONVERSATION_SYNC_EVENT_CONTRACT,
        "type": change_type,
        "conversationId": conversation_id,
        "syncSeq": sync_sequence,
        "occurredAt": occurred_at,
        "payload": dict(payload),
    }
    if turn_id:
        event["turnId"] = turn_id
    if attempt_id:
        event["attemptId"] = attempt_id
    return event


def tool_result_content_digest(content: str, encoded: bytes, media_type: str) -> str:
    from lib.tool_results.tool_result_query_contract import MEDIA_TYPE

    if media_type == MEDIA_TYPE:
        try:
            value = json.loads(content)
        except (TypeError, ValueError):
            value = None
        if type(value) is dict and "resultId" in value:
            canonical = {k: v for k, v in value.items() if k != "resultId"}
            canonical_bytes = json.dumps(
                canonical, ensure_ascii=False, sort_keys=True, separators=(",", ":")
            ).encode("utf-8")
            return hashlib.sha256(canonical_bytes).hexdigest()
    return hashlib.sha256(encoded).hexdigest()


def load_json_document(value: Any) -> Any:
    if isinstance(value, DecodedJsonString):
        return str(value)
    if value is None or isinstance(value, (list, int, float, bool)):
        return value
    if isinstance(value, dict):
        decoded = value
    else:
        if isinstance(value, JsonBytes):
            value = bytes(value)
        if isinstance(value, memoryview):
            value = value.tobytes()
        if isinstance(value, str):
            value = value.encode("utf-8")
        decoded = orjson.loads(value)
    try:
        return decode_projection_from_storage(decoded)
    except ProjectionCodecError as exc:
        raise StorageError(
            "database_integrity", "Stored turn projection encoding is invalid"
        ) from exc


def load_record_value(namespace: str, raw_value: Any) -> Any:
    value = load_json_document(raw_value)
    if namespace == "task_results":
        try:
            return decode_task_result_fields_from_storage(value)
        except ProjectionCodecError as exc:
            raise StorageError(
                "database_integrity", "Stored task result field encoding is invalid"
            ) from exc
    return value

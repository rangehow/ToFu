"""Standalone storage.v2 wire client for the Tofu-DB daemon.

Public transport owner for application adapters and independent harnesses.
No application imports, process launch, database paths, or automatic replay.
An optional orjson encoder accelerates compatible large request payloads; the
optional orjson decoder parses each response once with results identical to
the stdlib decoder (``_response_json``).

Protocol source of truth: ``contracts/storage_v2.json`` and
``packages/tofu-db/src/protocol.rs`` / ``daemon.rs`` / ``server.rs``.

Frame layout: u32 big-endian body length, canonical flat MessagePack body,
u32 big-endian CRC32C (Castagnoli) over the body.  Message maps use strictly
increasing numeric field IDs; unknown fields are rejected by the peer.

Large semantic requests and successful responses use the bounded chunk streams
defined by the same contract; callers still observe one request/response pair.
"""

from __future__ import annotations

from .generated_v2 import (
    COMMITTED_EVENTS_CONTRACT,
    MAX_COMMAND_ID_BYTES,
    MAX_COMMIT_NOTICE_KEYS,
    MAX_OPERATION_BYTES,
)

import base64
import json
import select
import socket
import time
from contextlib import nullcontext

from . import _ops_rust_bridge as _ops_bridge
from ._loopback import _remaining, create_connection
import struct
from dataclasses import dataclass
from typing import Any, Iterable

from .generated_contract import STORAGE_SCHEMA_VERSION

try:
    import orjson as _fast_json
except ImportError:
    _fast_json = None
_fast_json_fragment = getattr(_fast_json, 'Fragment', None)


# ── Contract constants (contracts/storage_v2.json) ──────────────────────
PROTOCOL_VERSION = 2
KIND_HELLO = 1
KIND_REQUEST = 2
KIND_RESPONSE = 3
KIND_BLOB_CHUNK = 4
KIND_RESPONSE_CHUNK = 5

FIELD_KIND = 0
FIELD_PROTOCOL_VERSION = 1
FIELD_CORRELATION_ID = 2
FIELD_DEADLINE_UNIX_MS = 3
FIELD_OWNER_ID = 4
FIELD_TENANT_ID = 5
FIELD_COMMAND_ID = 6
FIELD_SCHEMA_ID = 7
FIELD_OPERATION = 8
FIELD_PAYLOAD = 9
FIELD_STATUS = 10
FIELD_ERROR_CODE = 11
FIELD_ERROR_MESSAGE = 12
FIELD_RETRYABLE = 13
FIELD_STREAM_ID = 14
FIELD_CHUNK_INDEX = 15
FIELD_FINAL = 16
FIELD_MINIMUM_VERSION = 17
FIELD_MAXIMUM_VERSION = 18
FIELD_SCHEMA_IDS = 19
FIELD_AUTH_TOKEN = 20
FIELD_TOTAL_PAYLOAD_BYTES = 21

MAX_FRAME_BODY_BYTES = 8 * 1024 * 1024
MAX_PAYLOAD_BYTES = 8_384_512
MAX_BLOB_CHUNK_BYTES = 1024 * 1024
AUTH_TOKEN_BYTES = 32

# packages/tofu-db/src/daemon.rs AUTH_TOKEN_DOMAIN
_AUTH_TOKEN_DOMAIN = b"tofu.storage.v2.auth-token\0"

class StorageV2Error(Exception):
    """One classified storage.v2 failure response."""

    def __init__(self, status: int, code: str, message: str, retryable: bool):
        super().__init__(f"storage.v2 {status} {code}: {message}")
        self.status = status
        self.code = code
        self.message = message
        self.retryable = retryable


class StorageV2ProtocolError(Exception):
    """The peer violated framing, checksum, or session rules."""


class StorageV2ConnectionClosedError(StorageV2ProtocolError):
    """The peer closed the connection at a frame boundary.

    Distinct from a mid-frame truncation: no byte of the awaited frame was
    consumed, so the local frame parser is still synchronized and the failure
    is a transport-lifetime event (idle reaping, daemon restart), never a
    framing violation. Callers may classify it as an availability failure and
    replay on a fresh session instead of a fail-fast protocol error.
    """


class StorageV2AdmissionRejected(Exception):
    """The local process response-byte budget rejected this response.

    A caller-supplied legacy admission hook explicitly declined a body.
    The built-in process buffer owner instead selects anonymous file overflow
    without queueing or policy rejection. This type preserves external hook
    compatibility and classified transport failure behavior.
    """


# The optional encoder accelerates large text payloads already common in the
# application. A bounded shape walk admits only values with byte-identical
# stdlib/orjson encodings. Floats, custom objects, non-string keys and excessive
# depth/width use the original encoder, including its original failure behavior.
_JSON_ACCELERATOR_MIN_TEXT_CHARACTERS = 8192
_JSON_ACCELERATOR_MAX_VALUES = 4096
_JSON_ACCELERATOR_MAX_DEPTH = 32

# Responses decode with orjson whenever its result provably equals the stdlib
# fallback json.loads(payload.decode("utf-8")). Measured on orjson 3.12
# (docs/RESOURCE_CONTROL.md, "Large snapshot JSON decoding"), the two decoders
# return different values in exactly two cases, both visible as decimal digit
# runs: integer literals outside int64/uint64 (19+ digits) become floats, and
# float mantissas beyond 768 significant digits are truncated before rounding.
# Every other difference is an orjson JSONDecodeError (NaN/Infinity tokens,
# unpaired surrogate escapes, overflow to infinity, nesting beyond 1024 levels)
# that falls back to stdlib, which then returns or raises exactly as before.
_EXACT_DECODE_INTEGER_DIGITS = 19
# A mantissa has at most two digit runs (integer and fraction part), so every
# float that reaches orjson carries at most 254 digits, far below 768.
_EXACT_DECODE_MAX_DIGIT_RUN = 128
_DIGIT_RUN_MASK = bytes(0x30 if 0x30 <= byte <= 0x39 else 0 for byte in range(256))
_DIGIT_RUN_PROBE = b"0" * _EXACT_DECODE_INTEGER_DIGITS
_INT64_MIN_MAGNITUDE = 1 << 63
_UINT64_LIMIT = 1 << 64


def _digit_run_may_differ(payload: bytes | bytearray, start: int, end: int) -> bool:
    """Whether the maximal digit run ``payload[start:end]`` can decode differently.

    The run's JSON role is inferred from adjacent bytes only. String text that
    resembles a number token is a false positive, which merely selects stdlib.
    """
    if end - start >= _EXACT_DECODE_MAX_DIGIT_RUN:
        return True
    if end < len(payload) and payload[end] in b".eE":
        return False  # mantissa digits of a float token
    negative = start > 0 and payload[start - 1] == 0x2D  # "-"
    if end - start <= 20:
        magnitude = int(payload[start:end])
        fits_64_bits = (magnitude <= _INT64_MIN_MAGNITUDE) if negative else (magnitude < _UINT64_LIMIT)
        if fits_64_bits:
            return False
    # Beyond 64 bits only an integer literal in value position differs; string
    # text, fraction digits and exponent digits do not. A whitespace gap longer
    # than the inspected window is treated as a value position.
    before = start - 2 if negative else start - 1
    preceding = payload[max(0, before - 63):before + 1].rstrip(b" \t\r\n")
    return not preceding or preceding[-1] in b"[,:"


def _accelerated_decode_may_differ(payload: bytes | bytearray) -> bool:
    """C-speed scan for digit runs of 19+ digits; each is classified in place."""
    mask = payload.translate(_DIGIT_RUN_MASK)
    start = mask.find(_DIGIT_RUN_PROBE)
    while start >= 0:
        end = mask.find(b"\0", start + _EXACT_DECODE_INTEGER_DIGITS)
        if end < 0:
            end = len(mask)
        if _digit_run_may_differ(payload, start, end):
            return True
        start = mask.find(_DIGIT_RUN_PROBE, end)
    return False


def _stdlib_payload_bytes(payload: Any) -> bytes:
    return json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")


def _payload_bytes(payload: Any) -> bytes:
    if _fast_json is None or type(payload) is not dict:
        return _stdlib_payload_bytes(payload)
    if _fast_json_fragment is not None and any(
            type(value) is _fast_json_fragment for value in payload.values()):
        # Top-level values a caller already encoded once (orjson.Fragment);
        # every replay splices those exact bytes.
        return _fast_json.dumps(payload)
    remaining = _JSON_ACCELERATOR_MAX_VALUES
    text_characters = 0

    def compatible(value: Any, depth: int) -> bool:
        nonlocal remaining, text_characters
        remaining -= 1
        if remaining < 0 or depth > _JSON_ACCELERATOR_MAX_DEPTH:
            return False
        kind = type(value)
        if kind is str:
            text_characters += len(value)
            return True
        if value is None or kind is bool:
            return True
        if kind is int:
            return -(1 << 63) <= value < (1 << 64)
        if kind is dict:
            return all(type(key) is str and compatible(item, depth + 1)
                       for key, item in value.items())
        if kind is list or kind is tuple:
            return all(compatible(item, depth + 1) for item in value)
        return False

    if compatible(payload, 0) and text_characters >= _JSON_ACCELERATOR_MIN_TEXT_CHARACTERS:
        try:
            return _fast_json.dumps(payload)
        except _fast_json.JSONEncodeError:
            # In particular, preserve stdlib's handling of unpaired surrogates.
            pass
    return _stdlib_payload_bytes(payload)


def _response_json(payload: bytes | bytearray) -> Any:
    """Decode one response exactly as ``json.loads(payload.decode("utf-8"))``.

    orjson parses once, without a UTF-8 text copy, unless the digit-run scan
    finds a literal it could decode differently. Its JSONDecodeError selects
    the stdlib parser, which then returns or raises exactly as before.
    """
    if _fast_json is not None and not _accelerated_decode_may_differ(payload):
        try:
            return _fast_json.loads(payload)
        except _fast_json.JSONDecodeError:
            pass
    return json.loads(payload.decode("utf-8"))


# ── CRC32C (Castagnoli), slicing-by-8, pure Python ─────────────────────
def _build_crc32c_table() -> tuple[tuple[int, ...], ...]:
    polynomial = 0x82F63B78
    table = []
    row = []
    for byte in range(256):
        crc = byte
        for _ in range(8):
            crc = (crc >> 1) ^ polynomial if crc & 1 else crc >> 1
        row.append(crc)
    table.append(row)
    for _ in range(7):
        previous = table[-1]
        table.append([(value >> 8) ^ table[0][value & 0xFF] for value in previous])
    return tuple(tuple(row) for row in table)


_CRC32C_TABLE = _build_crc32c_table()


def crc32c(data: bytes, crc: int = 0) -> int:
    # Slicing-by-8: identical result to the per-byte table loop, ~8x fewer
    # Python-level steps. Frame checksums dominate large-response reads.
    crc ^= 0xFFFFFFFF
    length = len(data)
    offset = 0
    while offset + 8 <= length:
        word = int.from_bytes(data[offset:offset + 8], 'little') ^ crc
        crc = (
            _CRC32C_TABLE[7][word & 0xFF]
            ^ _CRC32C_TABLE[6][(word >> 8) & 0xFF]
            ^ _CRC32C_TABLE[5][(word >> 16) & 0xFF]
            ^ _CRC32C_TABLE[4][(word >> 24) & 0xFF]
            ^ _CRC32C_TABLE[3][(word >> 32) & 0xFF]
            ^ _CRC32C_TABLE[2][(word >> 40) & 0xFF]
            ^ _CRC32C_TABLE[1][(word >> 48) & 0xFF]
            ^ _CRC32C_TABLE[0][word >> 56]
        )
        offset += 8
    while offset < length:
        crc = (crc >> 8) ^ _CRC32C_TABLE[0][(crc ^ data[offset]) & 0xFF]
        offset += 1
    return crc ^ 0xFFFFFFFF


# Optional compiled accelerator: frame checksums dominate large-response
# reads (a sidebar page is tens of KiB; the pure-Python loop costs ~100ns
# per byte). A lazy, bounded worker may build a tiny CRC32C extension
# into an owner-checked, ABI-keyed cache and publish it atomically; the
# pure-Python path above remains the verified fallback, so this module still
# has no hard build dependency. The extension's result is checked against
# the reference implementation before adoption.
_NATIVE_CRC32C_SOURCE = r'''
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <stdint.h>
#include <string.h>

static uint32_t crc32c_table[8][256];
static int crc32c_table_ready = 0;

static void crc32c_build_table(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t crc = i;
        for (int k = 0; k < 8; k++) {
            crc = (crc & 1) ? (crc >> 1) ^ 0x82F63B78u : crc >> 1;
        }
        crc32c_table[0][i] = crc;
    }
    for (int k = 1; k < 8; k++) {
        for (uint32_t i = 0; i < 256; i++) {
            crc32c_table[k][i] =
                (crc32c_table[k - 1][i] >> 8)
                ^ crc32c_table[0][crc32c_table[k - 1][i] & 0xFF];
        }
    }
    crc32c_table_ready = 1;
}

static PyObject *crc32c_native(PyObject *self, PyObject *args) {
    Py_buffer view;
    unsigned int crc = 0;
    if (!PyArg_ParseTuple(args, "y*|I:crc32c", &view, &crc)) {
        return NULL;
    }
    if (!crc32c_table_ready) {
        crc32c_build_table();
    }
    const unsigned char *p = (const unsigned char *)view.buf;
    Py_ssize_t n = view.len;
    Py_ssize_t i = 0;
    crc ^= 0xFFFFFFFFu;
    /* The buffer export pins the bytes. A spilled body is an mmapped file
       whose pages can fault in from disk; holding the GIL here froze every
       thread of the API host. */
    Py_BEGIN_ALLOW_THREADS
    while (i + 8 <= n) {
        uint64_t word;
        memcpy(&word, p + i, 8);
        word ^= crc;
        crc = crc32c_table[7][word & 0xFF]
            ^ crc32c_table[6][(word >> 8) & 0xFF]
            ^ crc32c_table[5][(word >> 16) & 0xFF]
            ^ crc32c_table[4][(word >> 24) & 0xFF]
            ^ crc32c_table[3][(word >> 32) & 0xFF]
            ^ crc32c_table[2][(word >> 40) & 0xFF]
            ^ crc32c_table[1][(word >> 48) & 0xFF]
            ^ crc32c_table[0][word >> 56];
        i += 8;
    }
    while (i < n) {
        crc = (crc >> 8) ^ crc32c_table[0][(crc ^ p[i]) & 0xFF];
        i++;
    }
    Py_END_ALLOW_THREADS
    PyBuffer_Release(&view);
    return PyLong_FromUnsignedLong(crc ^ 0xFFFFFFFFu);
}

static PyMethodDef crc32c_methods[] = {
    {"crc32c", crc32c_native, METH_VARARGS, "CRC32C (Castagnoli)."},
    {NULL, NULL, 0, NULL}
};

static struct PyModuleDef crc32c_module = {
    PyModuleDef_HEAD_INIT, "_tofudb_crc32c_native", NULL, -1, crc32c_methods
};

PyMODINIT_FUNC PyInit__tofudb_crc32c_native(void) {
    return PyModule_Create(&crc32c_module);
}
'''


_crc32c_fallback = crc32c
_NATIVE_CRC32C = None


def crc32c(data: bytes, crc: int = 0) -> int:
    """Use a verified accelerator when ready; compilation never blocks callers."""
    global _NATIVE_CRC32C
    if _NATIVE_CRC32C is None:
        from ._crc32c_accelerator import accelerator
        _NATIVE_CRC32C = accelerator(_NATIVE_CRC32C_SOURCE, _crc32c_fallback)
    implementation = _NATIVE_CRC32C or _crc32c_fallback
    return implementation(data, crc)


def _b64(data: bytes | bytearray) -> str:
    return base64.b64encode(data).decode("ascii")


def _call_wire(op: str, payload: dict[str, Any], **kwargs: Any) -> Any:
    try:
        return _ops_bridge.call(op, payload, **kwargs)
    except _ops_bridge.RustRpcError as exc:
        if exc.error_type == "StorageV2ProtocolError":
            raise StorageV2ProtocolError(exc.message) from None
        if exc.error_type == "StorageV2Error":
            details = exc.extra.get("details") or {}
            raise StorageV2Error(
                int(details.get("status", -1)),
                str(details.get("code") or "unknown"),
                str(details.get("message") or ""),
                bool(details.get("retryable", False)),
            ) from None
        raise


def derive_auth_token(secret: bytes) -> bytes:
    """Derive the 32-byte Hello capability from the shared ASCII secret.

    Mirrors ``derive_auth_token`` in packages/tofu-db/src/daemon.rs; the
    daemon additionally requires 32..256 ASCII bytes for the secret itself.
    """
    res = _call_wire("tofu_db.derive_auth_token", {"secret_b64": _b64(secret)})
    return base64.b64decode(res["token_b64"])


# ── Canonical MessagePack subset encoder ────────────────────────────────
def _put_uint(out: bytearray, value: int) -> None:
    if value < 0:
        raise ValueError("storage.v2 only encodes non-negative integers")
    if value <= 0x7F:
        out.append(value)
    elif value <= 0xFF:
        out += b"\xcc" + bytes((value,))
    elif value <= 0xFFFF:
        out += b"\xcd" + struct.pack(">H", value)
    elif value <= 0xFFFFFFFF:
        out += b"\xce" + struct.pack(">I", value)
    else:
        out += b"\xcf" + struct.pack(">Q", value)


def _put_binary(out: bytearray, value: bytes) -> None:
    length = len(value)
    if length <= 0xFF:
        out += b"\xc4" + bytes((length,))
    elif length <= 0xFFFF:
        out += b"\xc5" + struct.pack(">H", length)
    else:
        out += b"\xc6" + struct.pack(">I", length)
    out += value


def _put_string(out: bytearray, value: str) -> None:
    encoded = value.encode("utf-8")
    length = len(encoded)
    if length <= 31:
        out.append(0xA0 | length)
    elif length <= 0xFF:
        out += b"\xd9" + bytes((length,))
    elif length <= 0xFFFF:
        out += b"\xda" + struct.pack(">H", length)
    else:
        out += b"\xdb" + struct.pack(">I", length)
    out += encoded


def _encode_field_value(out: bytearray, value: Any) -> None:
    if value is None:
        out.append(0xC0)
    elif isinstance(value, bool):
        out.append(0xC3 if value else 0xC2)
    elif isinstance(value, int):
        _put_uint(out, value)
    elif isinstance(value, str):
        _put_string(out, value)
    elif isinstance(value, (bytes, bytearray)):
        _put_binary(out, bytes(value))
    elif isinstance(value, (list, tuple)):
        length = len(value)
        if length <= 15:
            out.append(0x90 | length)
        else:
            out.append(0xDC)  # array 16; matches the Rust encoder
            out += struct.pack(">H", length)
        for item in value:
            _encode_field_value(out, item)
    else:
        raise TypeError(f"unsupported storage.v2 field value: {type(value)!r}")


def encode_message(fields: dict[int, Any]) -> bytes:
    """Encode one flat field map with strictly increasing numeric IDs."""
    ordered = sorted(fields)
    if ordered != list(fields):
        raise ValueError("storage.v2 fields must be added in increasing ID order")
    out = bytearray()
    out.append(0x80 | len(fields))
    for field in ordered:
        _put_uint(out, field)
        _encode_field_value(out, fields[field])
    if len(out) > MAX_FRAME_BODY_BYTES:
        raise ValueError("storage.v2 frame body exceeds 8 MiB")
    return bytes(out)


# ── MessagePack subset decoder (responses) ──────────────────────────────
class _Decoder:
    def __init__(self, data: memoryview):
        self._data = data
        self._offset = 0

    def _take(self, count: int) -> bytes:
        end = self._offset + count
        if end > len(self._data):
            raise StorageV2ProtocolError("truncated storage.v2 frame body")
        chunk = bytes(self._data[self._offset : end])
        self._offset = end
        return chunk

    def value(self) -> Any:
        (marker,) = self._take(1)
        if marker <= 0x7F:
            return marker
        if 0x80 <= marker <= 0x8F:
            return self._map(marker & 0x0F)
        if 0x90 <= marker <= 0x9F:
            return [self.value() for _ in range(marker & 0x0F)]
        if 0xA0 <= marker <= 0xBF:
            return self._take(marker & 0x1F).decode("utf-8")
        if marker == 0xC0:
            return None
        if marker == 0xC2:
            return False
        if marker == 0xC3:
            return True
        if marker == 0xC4:
            return self._take(self._take(1)[0])
        if marker == 0xC5:
            return self._take(struct.unpack(">H", self._take(2))[0])
        if marker == 0xC6:
            return self._take(struct.unpack(">I", self._take(4))[0])
        if marker == 0xCC:
            return self._take(1)[0]
        if marker == 0xCD:
            return struct.unpack(">H", self._take(2))[0]
        if marker == 0xCE:
            return struct.unpack(">I", self._take(4))[0]
        if marker == 0xCF:
            return struct.unpack(">Q", self._take(8))[0]
        if marker == 0xD9:
            return self._take(self._take(1)[0]).decode("utf-8")
        if marker == 0xDA:
            return self._take(struct.unpack(">H", self._take(2))[0]).decode("utf-8")
        if marker == 0xDB:
            return self._take(struct.unpack(">I", self._take(4))[0]).decode("utf-8")
        if marker == 0xDC:
            return [self.value() for _ in range(struct.unpack(">H", self._take(2))[0])]
        raise StorageV2ProtocolError(f"unsupported storage.v2 marker 0x{marker:02x}")

    def _map(self, length: int) -> dict[int, Any]:
        result: dict[int, Any] = {}
        for _ in range(length):
            key = self.value()
            result[key] = self.value()
        return result

    def finished(self) -> bool:
        return self._offset == len(self._data)


def decode_message(body: bytes | bytearray) -> dict[int, Any]:
    """Decode one frame body into owned values; no view of ``body`` escapes.

    Any buffer is accepted, including a received bytearray or an overflow
    mapping that closes after decoding.
    """
    with memoryview(body) as view:
        decoder = _Decoder(view)
        value = decoder.value()
        finished = decoder.finished()
    if not isinstance(value, dict) or not finished:
        raise StorageV2ProtocolError("storage.v2 frame body is not one flat map")
    return value


def _admit_request_text(operation: str, command_id: str | None) -> None:
    """Refuse a request text field the daemon's frame validation would reject.

    The daemon answers such a frame by closing the connection, which a client
    cannot tell from an availability failure: it would replay a request that
    can never succeed. Same bounds and wording as ``protocol.rs::validate_text``.
    """
    _call_wire("tofu_db.admit_request_text", {
        "operation": operation,
        "command_id": command_id,
        "max_operation_bytes": MAX_OPERATION_BYTES,
        "max_command_id_bytes": MAX_COMMAND_ID_BYTES,
    })


def pack_frame(body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + body + struct.pack(">I", crc32c(body))


def _read_exact(sock: socket.socket, count: int, *, frame_start: bool = False) -> bytearray:
    # One buffer of the declared size: recv() would allocate the remaining size
    # on every call, and appending pieces would copy each frame again.
    buffer = bytearray(count)
    with memoryview(buffer) as view:
        offset = 0
        while offset < count:
            received = sock.recv_into(view[offset:], count - offset)
            if not received:
                if frame_start and not offset:
                    raise StorageV2ConnectionClosedError(
                        "storage.v2 peer closed the connection at a frame boundary")
                raise StorageV2ProtocolError("storage.v2 peer closed mid-frame")
            offset += received
    return buffer


def recv_frame(
    sock: socket.socket,
    *,
    before_payload: Any = None,
) -> dict[int, Any]:
    return _recv_frame(lambda count, frame_start=False: _read_exact(sock, count, frame_start=frame_start),
                       before_payload=before_payload)


def _closed_receive(at_frame_boundary: bool) -> Exception:
    if at_frame_boundary:
        return StorageV2ConnectionClosedError("storage.v2 peer closed the connection at a frame boundary")
    return StorageV2ProtocolError("storage.v2 peer closed mid-frame")


def _recv_frame(read_exact: Any, *, before_payload: Any = None) -> dict[int, Any]:
    (length,) = struct.unpack(">I", read_exact(4, frame_start=True))
    if length == 0 or length > MAX_FRAME_BODY_BYTES:
        raise StorageV2ProtocolError(f"invalid storage.v2 body length {length}")
    reservation = before_payload(length) if before_payload is not None else None
    from ._frame_body import received_frame_body
    with received_frame_body(lambda count: read_exact(count), length, reservation) as body:
        (checksum,) = struct.unpack(">I", read_exact(4))
        with memoryview(body) as view:
            actual_checksum = crc32c(view)
        if checksum != actual_checksum:
            raise StorageV2ProtocolError("storage.v2 frame checksum mismatch")
        return decode_message(body)


@dataclass
class StorageV2Response:
    """One decoded response, success or classified failure."""

    status: int
    schema_id: int
    payload: bytes | bytearray
    error_code: str | None
    error_message: str | None
    retryable: bool

    def json(self) -> Any:
        if not self.payload:
            return None
        return _response_json(self.payload)

    def value(self) -> Any:
        """Return the semantic result, unwrapping a private commit envelope.

        ``json()`` continues to expose the exact decoded wire payload for
        clients that deliver the bounded post-commit notifications.
        """
        result = self.json()
        if not isinstance(result, dict) or '_storageCommitContract' not in result:
            return result
        probe = {k: (None if k == 'value' else v) for k, v in result.items()}
        _call_wire(
            'tofu_db.validate_commit_envelope',
            {
                'envelope': probe,
                'contract': COMMITTED_EVENTS_CONTRACT,
                'max_keys': MAX_COMMIT_NOTICE_KEYS,
            },
            strict=False,
        )
        return result['value']

    def raise_for_error(self) -> None:
        if self.status != 0:
            raise StorageV2Error(
                self.status,
                self.error_code or "unknown",
                self.error_message or "",
                self.retryable,
            )


class StorageV2Session:
    """One authenticated storage.v2 connection (Hello exactly once)."""

    def __init__(
        self,
        host: str,
        port: int,
        secret: bytes,
        *,
        owner_id: int,
        tenant_id: int | None,
        schema_ids: Iterable[int] = (STORAGE_SCHEMA_VERSION,),
        timeout: float = 10.0,
        correlation_seed: int = 1,
        response_admission: Any = None,
        cancellation=None,
    ):
        hello_args = _call_wire("tofu_db.validate_hello_args", {
            "owner_id": owner_id,
            "tenant_id": tenant_id,
            "schema_ids": list(schema_ids),
            "secret_b64": _b64(secret),
        })
        token = base64.b64decode(hello_args["token_b64"])
        schemas = hello_args["schemas"]
        self._owner_id = owner_id
        self._tenant_id = tenant_id
        self._counter = correlation_seed & 0xFFFFFFFF
        self._timeout = timeout
        # Optional duck-typed process response-byte budget (acquire/release/
        # observe_frame, e.g. lib/storage/frame_admission.py). ``None`` keeps
        # the historical standalone-transport behavior with per-response
        # caps only; application clients inject the shared process budget.
        self._response_admission = response_admission
        correlation = self._next_correlation()
        hello = encode_message({
            FIELD_KIND: KIND_HELLO,
            FIELD_CORRELATION_ID: correlation,
            FIELD_MINIMUM_VERSION: PROTOCOL_VERSION,
            FIELD_MAXIMUM_VERSION: PROTOCOL_VERSION,
            FIELD_SCHEMA_IDS: schemas,
            FIELD_AUTH_TOKEN: token,
        })
        started = time.monotonic()
        self._sock = create_connection((host, port), timeout=timeout, **(
            {'cancellation': cancellation} if cancellation is not None else {}))
        try:
            binding = cancellation.bind(self.interrupt) if cancellation is not None else nullcontext()
            with binding:
                self._sock.settimeout(timeout if cancellation is None else
                                      _remaining(timeout, started))
                self._sock.sendall(pack_frame(hello))
                if cancellation is not None:
                    self._sock.settimeout(_remaining(timeout, started))
                acknowledgement = recv_frame(self._sock)
                if cancellation is not None:
                    self._sock.settimeout(timeout)
            ack_corr = acknowledgement.get(FIELD_CORRELATION_ID)
            ack = _call_wire("tofu_db.validate_hello_ack", {
                "kind": acknowledgement.get(FIELD_KIND),
                "correlation_b64": _b64(ack_corr) if isinstance(ack_corr, (bytes, bytearray)) else None,
                "expected_correlation_b64": _b64(correlation),
                "status": acknowledgement.get(FIELD_STATUS, -1),
                "error_code": acknowledgement.get(FIELD_ERROR_CODE),
                "error_message": acknowledgement.get(FIELD_ERROR_MESSAGE),
                "retryable": acknowledgement.get(FIELD_RETRYABLE),
                "schema_id": acknowledgement.get(FIELD_SCHEMA_ID),
                "offered_schemas": schemas,
            })
            self.schema_id = int(ack["schema_id"])
        except BaseException:
            self.close()
            raise

    def set_timeout(self, timeout: float) -> None:
        """Adjust the socket operation timeout for subsequent requests.

        Pooled sessions are shared across callers with different per-attempt
        budgets: the wire deadline inside each request stays the daemon-side
        bound, while this socket timeout is the client-side transport bound
        for a wedged peer. Callers set it before every request on a reused
        session; it never changes protocol semantics.
        """
        self._timeout = max(0.001, float(timeout))
        self._sock.settimeout(self._timeout)

    def probe_liveness(self) -> bool:
        """Check idle receive readiness without changing socket configuration.

        EOF, reset and unsolicited bytes all make an idle session unusable:
        the daemon never speaks first. A zero-time readiness check detects
        each without receiving bytes or toggling blocking/timeout modes.
        poll avoids select's descriptor-number ceiling where available;
        platforms without poll use select on this one owned socket.
        """
        try:
            if self._sock.fileno() < 0:
                return False
            poll_factory = getattr(select, "poll", None)
            if poll_factory is not None:
                poller = poll_factory()
                poller.register(self._sock, select.POLLIN)
                return not poller.poll(0)
            readable, _, errors = select.select([self._sock], [], [self._sock], 0)
            return not readable and not errors
        except (OSError, ValueError):
            return False

    def _next_correlation(self) -> bytes:
        self._counter = (self._counter + 1) & 0xFFFFFFFF
        if self._counter == 0:
            self._counter = 1
        # Exactly 16 bytes, never all-zero (protocol validates both).
        return b"tofu-diff-" + struct.pack(">I", self._counter) + b"\x01\x01"

    def request(
        self,
        operation: str,
        payload: dict[str, Any] | None,
        *,
        command_id: str | None,
        deadline_unix_ms: int,
    ) -> StorageV2Response:
        _admit_request_text(operation, command_id)
        correlation = self._next_correlation()
        payload_bytes = _payload_bytes(payload if payload is not None else {})
        if len(payload_bytes) > MAX_PAYLOAD_BYTES:
            stream_id = correlation
            chunk_count = (
                len(payload_bytes) + MAX_BLOB_CHUNK_BYTES - 1
            ) // MAX_BLOB_CHUNK_BYTES
            if chunk_count > (1 << 32):
                raise ValueError("storage.v2 chunk index exceeds its u32 representation")
            for index, offset in enumerate(
                range(0, len(payload_bytes), MAX_BLOB_CHUNK_BYTES)
            ):
                chunk = payload_bytes[offset : offset + MAX_BLOB_CHUNK_BYTES]
                chunk_body = encode_message(
                    {
                        FIELD_KIND: KIND_BLOB_CHUNK,
                        FIELD_PROTOCOL_VERSION: PROTOCOL_VERSION,
                        FIELD_CORRELATION_ID: correlation,
                        FIELD_DEADLINE_UNIX_MS: deadline_unix_ms,
                        FIELD_OWNER_ID: self._owner_id,
                        FIELD_TENANT_ID: self._tenant_id,
                        FIELD_COMMAND_ID: command_id,
                        FIELD_SCHEMA_ID: self.schema_id,
                        FIELD_PAYLOAD: chunk,
                        FIELD_STREAM_ID: stream_id,
                        FIELD_CHUNK_INDEX: index,
                        FIELD_FINAL: index + 1 == chunk_count,
                        FIELD_TOTAL_PAYLOAD_BYTES: len(payload_bytes),
                    }
                )
                self._sock.sendall(pack_frame(chunk_body))
            wire_payload = b""
        else:
            wire_payload = payload_bytes
        body = encode_message(
            {
                FIELD_KIND: KIND_REQUEST,
                FIELD_PROTOCOL_VERSION: PROTOCOL_VERSION,
                FIELD_CORRELATION_ID: correlation,
                FIELD_DEADLINE_UNIX_MS: deadline_unix_ms,
                FIELD_OWNER_ID: self._owner_id,
                FIELD_TENANT_ID: self._tenant_id,
                FIELD_COMMAND_ID: command_id,
                FIELD_SCHEMA_ID: self.schema_id,
                FIELD_OPERATION: operation,
                FIELD_PAYLOAD: wire_payload,
            }
        )
        self._sock.sendall(pack_frame(body))
        return self._receive_response(
            correlation, command_id=command_id,
            read_frame=lambda before_payload: recv_frame(self._sock, before_payload=before_payload))

    def send_many(
        self,
        requests: Iterable[tuple[str, dict[str, Any] | None]],
        *,
        deadline_unix_ms: int,
    ) -> Any:
        """The send half of ``request_many``; ``.receive()`` on the result reads it.

        Only an exchange whose requests all fit one send segment and need no
        streamed upload splits (then a send never waits on the peer); for any
        other this sends nothing and returns None. Between the halves the
        session carries the exchange and serves nothing else.
        """
        frames, slots = self._request_frames(requests, deadline_unix_ms)
        send_capacity = self._sock.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
        if not frames or None in slots:
            return None
        plan = _call_wire("tofu_db.plan_request_segments", {
            "frame_lengths": [len(frame) for _, frame in frames],
            "send_capacity": int(send_capacity),
        })
        if not plan["fits_single_segment"]:
            return None
        self._sock.sendall(b"".join(frame for _, frame in frames))
        session = self

        class _Pending:
            def receive(self) -> list[StorageV2Response]:
                return session._receive_many(frames)
        return _Pending()

    def _request_frames(self, requests, deadline_unix_ms):
        frames, slots = [], []
        for operation, payload in requests:
            _admit_request_text(operation, None)
            payload_bytes = _payload_bytes(payload if payload is not None else {})
            if len(payload_bytes) > MAX_PAYLOAD_BYTES:
                slots.append(None)
                continue
            correlation = self._next_correlation()
            slots.append(len(frames))
            frames.append((correlation, pack_frame(encode_message({
                FIELD_KIND: KIND_REQUEST,
                FIELD_PROTOCOL_VERSION: PROTOCOL_VERSION,
                FIELD_CORRELATION_ID: correlation,
                FIELD_DEADLINE_UNIX_MS: deadline_unix_ms,
                FIELD_OWNER_ID: self._owner_id,
                FIELD_TENANT_ID: self._tenant_id,
                FIELD_COMMAND_ID: None,
                FIELD_SCHEMA_ID: self.schema_id,
                FIELD_OPERATION: operation,
                FIELD_PAYLOAD: payload_bytes,
            }))))
        return frames, slots

    def _receive_many(self, frames) -> list[StorageV2Response]:
        from ._frame_body import ReceiveBuffer
        received = ReceiveBuffer(self._sock, _closed_receive)
        responses = [self._receive_response(
            correlation, command_id=None,
            read_frame=lambda before_payload: _recv_frame(
                received.read_exact, before_payload=before_payload))
            for correlation, _ in frames]
        if not received.drained:
            raise StorageV2ProtocolError("storage.v2 peer sent bytes after the pipelined responses")
        return responses

    def request_many(
        self,
        requests: Iterable[tuple[str, dict[str, Any] | None]],
        *,
        deadline_unix_ms: int,
    ) -> list[StorageV2Response | None]:
        """Pipelined queries: each response is read only after every request is sent.

        The daemon serves a session's frames in order, so responses arrive in
        request order and each is validated exactly as ``request`` validates
        one. Requests go out in segments that fit this socket's send buffer:
        a send never waits for a peer that is itself waiting for its responses
        to be read. A request whose payload needs a streamed upload is not
        sent: its element is ``None``, and the caller sends it alone with
        ``request``.
        """
        frames, slots = self._request_frames(requests, deadline_unix_ms)
        from ._frame_body import ReceiveBuffer
        received = ReceiveBuffer(self._sock, _closed_receive)
        send_capacity = self._sock.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
        plan = _call_wire("tofu_db.plan_request_segments", {
            "frame_lengths": [len(frame) for _, frame in frames],
            "send_capacity": int(send_capacity),
        })
        responses: list[StorageV2Response] = []
        for start, end in plan["segments"]:
            self._sock.sendall(b"".join(frame for _, frame in frames[start:end]))
            for correlation, _ in frames[start:end]:
                responses.append(self._receive_response(
                    correlation, command_id=None,
                    read_frame=lambda before_payload: _recv_frame(
                        received.read_exact, before_payload=before_payload)))
        if not received.drained:
            raise StorageV2ProtocolError("storage.v2 peer sent bytes after the pipelined responses")
        return [None if slot is None else responses[slot] for slot in slots]

    def _receive_response(self, correlation: bytes, *, command_id: str | None,
                          read_frame: Any) -> StorageV2Response:
        response_payload = bytearray()
        response_final = False
        response_chunks = 0
        admission = self._response_admission
        reserved_bytes = 0
        reservations = []

        def _admit_response_frame(frame_body_bytes: int) -> Any:
            nonlocal reserved_bytes
            if admission is None:
                return
            reserve_frame = getattr(admission, 'reserve_frame', None)
            if reserve_frame is not None:
                reservation = reserve_frame(frame_body_bytes)
                reservations.append(reservation)
                admission.observe_frame("response", frame_body_bytes)
                return reservation
            acquired = admission.acquire(
                frame_body_bytes,
                # Never a silent wait: the budget wait is bounded well
                # inside the wire deadline, then classified as a rejection.
                timeout_s=min(5.0, max(0.05, self._timeout)),
                # A command may already be durable when its response
                # arrives; drain completed command responses first, exactly
                # like the storage.v1 frame admission.
                response_priority=command_id is not None,
            )
            if not acquired:
                raise StorageV2AdmissionRejected(
                    "storage.v2 response byte budget exhausted "
                    f"({frame_body_bytes} bytes declined)")
            reserved_bytes += frame_body_bytes
            admission.observe_frame("response", frame_body_bytes)

        expected_corr_b64 = _b64(correlation)
        expected_stream_b64: str | None = None
        try:
            while True:
                message = read_frame(_admit_response_frame if admission is not None else None)
                msg_corr = message.get(FIELD_CORRELATION_ID)
                corr_b64 = _b64(msg_corr) if isinstance(msg_corr, (bytes, bytearray)) else None
                raw_schema = message.get(FIELD_SCHEMA_ID, 0)
                schema_val = int(raw_schema) if isinstance(raw_schema, (int, str)) else None
                field_ids = list(message) if all(type(k) is int for k in message) else None
                if message.get(FIELD_KIND) == KIND_RESPONSE_CHUNK:
                    chunk = message.get(FIELD_PAYLOAD)
                    stream_id = message.get(FIELD_STREAM_ID)
                    raw_idx = message.get(FIELD_CHUNK_INDEX, -1)
                    res = _call_wire("tofu_db.validate_response_chunk", {
                        "correlation_b64": corr_b64,
                        "expected_correlation_b64": expected_corr_b64,
                        "schema_id": schema_val,
                        "expected_schema_id": self.schema_id,
                        "field_ids": field_ids,
                        "protocol_version": message.get(FIELD_PROTOCOL_VERSION),
                        "response_final": response_final,
                        "chunk_is_bytes": isinstance(chunk, bytes),
                        "chunk_len": len(chunk) if isinstance(chunk, (bytes, bytearray)) else 0,
                        "stream_id_is_bytes": isinstance(stream_id, bytes),
                        "stream_id_b64": _b64(stream_id) if isinstance(stream_id, bytes) else None,
                        "expected_stream_id_b64": expected_stream_b64,
                        "chunk_index": int(raw_idx) if isinstance(raw_idx, (int, str)) else -1,
                        "expected_chunk_index": response_chunks,
                        "final": message.get(FIELD_FINAL),
                    })
                    expected_stream_b64 = res["stream_id_b64"]
                    response_payload += chunk
                    response_chunks = int(res["next_chunk_index"])
                    response_final = bool(res["final"])
                    continue
                raw_status = message.get(FIELD_STATUS, -1)
                frame_res = _call_wire("tofu_db.validate_response_frame", {
                    "correlation_b64": corr_b64,
                    "expected_correlation_b64": expected_corr_b64,
                    "schema_id": schema_val,
                    "expected_schema_id": self.schema_id,
                    "kind": message.get(FIELD_KIND),
                    "field_ids": field_ids,
                    "protocol_version": message.get(FIELD_PROTOCOL_VERSION),
                    "response_chunks": response_chunks,
                    "response_final": response_final,
                    "status": int(raw_status) if isinstance(raw_status, (int, str)) else -1,
                    "payload_empty": message.get(FIELD_PAYLOAD) in (b"", None),
                    "error_code_is_none": message.get(FIELD_ERROR_CODE) is None,
                    "error_message_is_none": message.get(FIELD_ERROR_MESSAGE) is None,
                    "retryable": message.get(FIELD_RETRYABLE),
                })
                if frame_res["use_streamed_payload"]:
                    message[FIELD_PAYLOAD] = response_payload
                break
        finally:
            for reservation in reservations:
                reservation.close()
            if reserved_bytes:
                admission.release(reserved_bytes)
        return StorageV2Response(
            status=int(message[FIELD_STATUS]),
            schema_id=int(message[FIELD_SCHEMA_ID]),
            payload=message.get(FIELD_PAYLOAD) or b"",
            error_code=message.get(FIELD_ERROR_CODE),
            error_message=message.get(FIELD_ERROR_MESSAGE),
            retryable=bool(message.get(FIELD_RETRYABLE)),
        )

    def interrupt(self) -> None:
        """Wake an exclusively owned blocking exchange; the session is retired."""
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def close(self) -> None:
        try:
            self._sock.close()
        except OSError:
            pass

    def __enter__(self) -> "StorageV2Session":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

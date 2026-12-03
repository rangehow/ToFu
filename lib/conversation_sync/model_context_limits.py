"""Dependency-light continuation projection contract shared across processes."""

import json

MAX_ENTRY_BYTES = 8 * 1024 * 1024
MAX_MESSAGES = 16384
MAX_RESUME_ARCHIVE_CANDIDATES = 8
MAX_TURN_WITNESSES = 4096
MAX_JSON_SAFE_INTEGER = 2**53 - 1


def json_within_bytes(value, remaining):
    try:
        for part in json.JSONEncoder(ensure_ascii=False, allow_nan=False, separators=(",", ":")).iterencode(value):
            remaining -= len(part.encode("utf-8"))
            if remaining < 0:
                return False
    except (TypeError, ValueError, RecursionError):
        return False
    return True

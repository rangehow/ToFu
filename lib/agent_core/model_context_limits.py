"""Compatibility exports for the shared model-continuation limits contract.

The dependency-light owner is ``lib.conversation_sync.model_context_limits``.
This legacy path preserves existing imports, including the formerly exposed
``json`` module; it defines no continuation policy or implementation.
"""

from lib.conversation_sync.model_context_limits import (
    MAX_ENTRY_BYTES,
    MAX_JSON_SAFE_INTEGER,
    MAX_MESSAGES,
    MAX_RESUME_ARCHIVE_CANDIDATES,
    MAX_TURN_WITNESSES,
    json,
    json_within_bytes,
)

__all__ = [
    'MAX_ENTRY_BYTES', 'MAX_JSON_SAFE_INTEGER', 'MAX_MESSAGES',
    'MAX_RESUME_ARCHIVE_CANDIDATES', 'MAX_TURN_WITNESSES', 'json',
    'json_within_bytes',
]

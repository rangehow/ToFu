"""Typed error envelope for backend -> frontend error reporting (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

from lib.error_envelope import _constants as _constants_mod  # noqa: E402
from lib.error_envelope._build import (  # noqa: E402,F401
    from_exception,
    make_envelope,
    normalize_envelope,
)
from lib.error_envelope._causes import task_start_failure_cause  # noqa: E402,F401
from lib.error_envelope._classify import _classify_exception  # noqa: E402,F401
from lib.error_envelope._constants import (  # noqa: E402,F401
    KINDS,
    _RETRYABLE_KINDS,
    _WARNING_KINDS,
)
from lib.error_envelope._rejection import BadRequest  # noqa: E402,F401
from lib.error_envelope._schema import typed_error_envelope_schema  # noqa: E402,F401
from lib.error_envelope._serde import from_json, is_envelope, to_json  # noqa: E402,F401

_LAZY_EXPORTS = frozenset({
    '_TITLES',
    '_SETTINGS_HINT_CN', '_SETTINGS_HINT_EN',
    '_PERMISSION_HINT_CN', '_PERMISSION_HINT_EN',
    '_TIMEOUT_HINT_CN', '_TIMEOUT_HINT_EN',
    '_NETWORK_HINT_CN', '_NETWORK_HINT_EN',
    '_UNREACHABLE_HINT_CN', '_UNREACHABLE_HINT_EN',
})


def __getattr__(name: str):
    if name in _LAZY_EXPORTS:
        val = getattr(_constants_mod, name)
        globals()[name] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


__all__ = [
    'BadRequest',
    'KINDS',
    'make_envelope',
    'from_exception',
    'normalize_envelope',
    'to_json',
    'from_json',
    'is_envelope',
    'typed_error_envelope_schema',
    'task_start_failure_cause',
    '_classify_exception',
]

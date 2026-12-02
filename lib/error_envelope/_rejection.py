"""The one typed client-fault exception (``BadRequest``)."""

from __future__ import annotations

from lib.error_envelope._rust_bridge import call as _rust_call


class BadRequest(ValueError):
    """The caller's request is invalid; ``field`` names the offending input."""

    def __init__(self, message: str, *, field: str = ''):
        super().__init__(message)
        self.field = field

    def to_envelope(self) -> dict:
        return _rust_call('ee_bad_request_envelope', {
            'detail': str(self),
            'field': self.field,
        }, strict=False)


__all__ = ['BadRequest']

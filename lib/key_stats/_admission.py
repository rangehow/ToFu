"""Request-local admission policy for already-observed billing stops."""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar

_STRICT_BILLING_STOP_ADMISSION: ContextVar[bool] = ContextVar(
    'strict_billing_stop_admission', default=False)


def is_strict_billing_stop_admission() -> bool:
    return _STRICT_BILLING_STOP_ADMISSION.get()


@contextmanager
def strict_billing_stop_admission() -> Iterator[None]:
    token = _STRICT_BILLING_STOP_ADMISSION.set(True)
    try:
        yield
    finally:
        _STRICT_BILLING_STOP_ADMISSION.reset(token)

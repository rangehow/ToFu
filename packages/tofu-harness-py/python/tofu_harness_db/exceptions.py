"""Typed exception hierarchy raised by `tofu-harness-db`.

Responsibility:
    Re-exports the exact exception classes created by the native Rust extension
    so `except BranchConflictError:` / `except NotFoundError:` /
    `except IdempotencyConflictError:` / `except HarnessDbError:` match native
    errors directly with zero wrapper indirection.
"""

from __future__ import annotations

from ._loader import native

HarnessDbError: type[Exception] = native.HarnessDbError
BranchConflictError: type[Exception] = native.BranchConflictError
NotFoundError: type[Exception] = native.NotFoundError
IdempotencyConflictError: type[Exception] = native.IdempotencyConflictError
SqlAuthorizerDeniedError: type[Exception] = native.SqlAuthorizerDeniedError

__all__ = [
    "BranchConflictError",
    "HarnessDbError",
    "IdempotencyConflictError",
    "NotFoundError",
    "SqlAuthorizerDeniedError",
]

"""Thin JSON boundary to the Rust resource-fabric authority.

The decisions live in ``packages/tofu-resource-fabric`` (``tofu-fabric``):
inventory normalization, ``tofu://`` workspace resolution, placement,
capability checks, service topology, version checks and retry decisions. This
module only locates that binary, sends one JSON object on stdin and decodes one
JSON object from stdout. It intentionally owns no inventory, no cache, no
retry loop and no fallback implementation.

Entry points: :func:`available`, :func:`build_inventory`,
:func:`resource_center`, :func:`resolve_path`, :func:`resolve_uri`,
:func:`place`, :func:`capabilities`, :func:`version_check`,
:func:`retry_decision`. Dependencies: the Python standard library only.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

#: A local decision call is cheap; this bound only prevents a wedged binary
#: from hanging a tool turn. It is a liveness contract, not a tuning setting.
DEFAULT_TIMEOUT_S = 30.0

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CANDIDATE_DIRS = (
    _REPO_ROOT / 'target' / 'release',
    _REPO_ROOT / 'target' / 'debug',
    _REPO_ROOT / 'packages' / 'tofu-resource-fabric' / 'target' / 'release',
    _REPO_ROOT / 'packages' / 'tofu-resource-fabric' / 'target' / 'debug',
)


class FabricError(RuntimeError):
    """A typed refusal or transport failure from the fabric boundary."""

    def __init__(self, code: str, message: str, reasons: list[str] | None = None):
        super().__init__(message)
        self.code = str(code)
        self.message = str(message)
        self.reasons = list(reasons or [])

    def __str__(self) -> str:
        if self.reasons:
            return f'{self.code}: {self.message} ({"; ".join(self.reasons)})'
        return f'{self.code}: {self.message}'


class FabricUnavailable(FabricError):
    """The Rust authority is not built or cannot be executed on this host."""


def binary_path() -> Path | None:
    """Locate the built ``tofu-fabric`` binary without inventing a fallback."""
    for directory in _CANDIDATE_DIRS:
        candidate = directory / 'tofu-fabric'
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which('tofu-fabric')
    return Path(found) if found else None


def available() -> bool:
    return binary_path() is not None


def call(
    command: str,
    payload: dict[str, Any],
    *,
    timeout: float = DEFAULT_TIMEOUT_S,
) -> dict[str, Any]:
    """Run one fabric command and return its decoded ``ok`` object.

    Raises :class:`FabricUnavailable` when the binary is absent,
    :class:`FabricError` for a typed refusal or an unreadable reply. No shell is
    involved; model/user data travels as JSON on stdin, never as argv.
    """
    path = binary_path()
    if path is None:
        raise FabricUnavailable(
            'fabric_unavailable',
            'the tofu-fabric binary is not built; run `cargo build -p '
            'tofu-resource-fabric` in the repository',
        )
    try:
        body = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode('utf-8')
    except (TypeError, ValueError) as error:
        raise FabricError('invalid_request', f'fabric payload is not JSON: {error}') from error
    try:
        completed = subprocess.run(
            [str(path), command],
            input=body,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise FabricError(
            'fabric_timeout', f'fabric command {command!r} exceeded {timeout:g}s'
        ) from error
    except OSError as error:
        raise FabricUnavailable(
            'fabric_unavailable', f'cannot execute {path}: {error}'
        ) from error
    text = completed.stdout.decode('utf-8', 'replace').strip()
    try:
        reply = json.loads(text) if text else None
    except json.JSONDecodeError as error:
        raise FabricError(
            'invalid_output',
            f'fabric command {command!r} returned non-JSON '
            f'(exit {completed.returncode}, stderr={completed.stderr[:400]!r})',
        ) from error
    if not isinstance(reply, dict):
        raise FabricError(
            'invalid_output',
            f'fabric command {command!r} returned no JSON object '
            f'(exit {completed.returncode}, stderr={completed.stderr[:400]!r})',
        )
    if completed.returncode != 0 or reply.get('ok') is not True:
        error = reply.get('error') if isinstance(reply.get('error'), dict) else {}
        raise FabricError(
            str(error.get('code') or 'fabric_failed'),
            str(error.get('message') or f'fabric command {command!r} failed'),
            [str(reason) for reason in error.get('reasons') or []],
        )
    return reply


def _with_now(payload: dict[str, Any], now: float | None) -> dict[str, Any]:
    if now is not None:
        payload['now'] = float(now)
    return payload


def build_inventory(projection: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    return call('build-inventory', _with_now({'projection': projection}, now))


def validate(inventory: dict[str, Any]) -> dict[str, Any]:
    return call('validate', {'inventory': inventory})


def resource_center(inventory: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    return call('resource-center', _with_now({'inventory': inventory}, now))


def resolve_path(
    inventory: dict[str, Any],
    workspace_id: str,
    logical_path: str,
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call(
        'resolve',
        _with_now(
            {
                'inventory': inventory,
                'workspace_id': str(workspace_id),
                'path': str(logical_path),
            },
            now,
        ),
    )
    return reply['resolution']


def resolve_uri(
    inventory: dict[str, Any],
    uri: str,
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call(
        'resolve-uri',
        _with_now({'inventory': inventory, 'uri': str(uri)}, now),
    )
    return reply['resolution']


def place(
    inventory: dict[str, Any],
    request: dict[str, Any],
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call('place', _with_now({'inventory': inventory, 'request': request}, now))
    return reply['decision']


def capabilities(
    inventory: dict[str, Any],
    resource_id: str,
    *,
    path: str | None = None,
    now: float | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {'inventory': inventory, 'resource_id': str(resource_id)}
    if path is not None:
        payload['path'] = str(path)
    return call('capabilities', _with_now(payload, now))


def version_check(
    expected: dict[str, Any] | None,
    current: dict[str, Any] | None,
) -> dict[str, Any]:
    reply = call('version-check', {'expected': expected, 'current': current})
    return reply['state']


def retry_decision(operation: str, outcome: dict[str, Any]) -> dict[str, Any]:
    reply = call('retry', {'operation': str(operation), 'outcome': outcome})
    return reply['decision']


__all__ = [
    'DEFAULT_TIMEOUT_S',
    'FabricError',
    'FabricUnavailable',
    'available',
    'binary_path',
    'build_inventory',
    'call',
    'capabilities',
    'place',
    'resolve_path',
    'resolve_uri',
    'resource_center',
    'retry_decision',
    'validate',
    'version_check',
]

"""Write-time redaction of known credential values (pure-Rust backed).

Entry points: :func:`known_credential_redactor`, :func:`redact_value`,
:func:`credential_redaction_scope`.
Values are never logged; failures log only the exception type.
"""

from __future__ import annotations

import os
import threading
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any

from lib.log import get_logger
from lib.tool_results import _rust_bridge as _bridge

if TYPE_CHECKING:
    from lib.model_routing.repository import OwnerBoundary, RepositoryPort

logger = get_logger(__name__)

__all__ = [
    'KnownCredentialRedactor',
    'known_credential_redactor',
    'credential_redaction_scope',
    'redact_value',
]


def credential_variants(value: str) -> tuple[str, ...]:
    """The matched forms of one value: raw, URL-encoded, form-encoded."""
    return tuple(_bridge.call('tr_cred_variants', {'value': value}))


@dataclass(frozen=True)
class KnownCredentialRedactor:
    block: int
    longest: int
    handle_id: int
    variant_count: int

    @classmethod
    def build(cls, labelled_values) -> 'KnownCredentialRedactor':
        pairs = [
            [str(label), value]
            for label, value in labelled_values
            if isinstance(value, str)
        ]
        res = _bridge.call('tr_cred_build', {'labelled_values': pairs})
        return cls(
            block=int(res['block']),
            longest=int(res['longest']),
            handle_id=int(res['id']),
            variant_count=int(res['variant_count']),
        )

    def __bool__(self) -> bool:
        return bool(self.variant_count)

    def _matches(self, text: str) -> list[tuple[int, int, str]]:
        if not self.variant_count or len(text) < 2 * self.block - 1:
            return []
        hits = _bridge.call('tr_cred_matches', {'id': self.handle_id, 'text': text})
        return [(int(s), int(e), str(m)) for s, e, m in hits]

    def contains(self, text: str) -> bool:
        return bool(self._matches(text))

    def redact(self, text: str) -> str:
        matches = self._matches(text)
        if not matches:
            return text
        parts: list[str] = []
        cursor = 0
        for start, end, marker in matches:
            parts.append(text[cursor:start])
            parts.append(marker)
            cursor = end
        parts.append(text[cursor:])
        return ''.join(parts)

    def redact_stream(self, pending: str, chunk: str, *, final: bool = False) -> tuple[str, str]:
        if not self.variant_count:
            return pending + chunk, ''
        res = _bridge.call(
            'tr_cred_redact_stream',
            {'id': self.handle_id, 'pending': pending, 'chunk': chunk, 'final': bool(final)},
        )
        return str(res['output']), str(res['pending'])

    def redact_value(self, value: Any) -> Any:
        if not self.variant_count:
            return value
        return self._walk(value, {})

    def _walk(self, value, strings):
        if type(value) is str:
            held = strings.get(id(value))
            if held is None:
                held = (value, self.redact(value))
                strings[id(value)] = held
            return held[1]
        if isinstance(value, str):
            return self.redact(value)
        if isinstance(value, dict):
            changed = None
            for key, item in value.items():
                new = self._walk(item, strings)
                if new is not item:
                    if changed is None:
                        changed = dict(value)
                    changed[key] = new
            return value if changed is None else changed
        if isinstance(value, (list, tuple)):
            items = [self._walk(item, strings) for item in value]
            if all(new is old for new, old in zip(items, value)):
                return value
            return items if isinstance(value, list) else tuple(items)
        return value


def _vault_values():
    from lib import credentials_vault
    for name, value in sorted(credentials_vault.get_entries_with_prefixes(('',)).items()):
        yield credentials_vault.env_var_name(name), value


def _server_config_path() -> str:
    from lib.config_dir import config_path
    return config_path('server_config.json')


def _server_config_values(path: str):
    for label, value in _bridge.call('tr_cred_parse_server_config', {'path': path}):
        yield label, value


def _model_routing_values(boundary: OwnerBoundary, *, repository=None):
    from lib.model_routing.known_secrets import owner_credential_keys
    for credential_id, key in owner_credential_keys(boundary, repository=repository):
        yield f'model-routing {credential_id}', key


def _stat_identity(path) -> tuple | None:
    try:
        stat = os.stat(path)
    except OSError:
        return None
    return (stat.st_ino, stat.st_size, stat.st_mtime_ns)


def _source_identity(owner_user_id: int | None) -> tuple:
    from lib import credentials_vault
    config_path = _server_config_path()
    identity = (
        _bridge.daemon_generation(),
        str(credentials_vault._STORE_PATH), _stat_identity(credentials_vault._STORE_PATH),
        config_path, _stat_identity(config_path),
    )
    if owner_user_id is None:
        return identity
    from lib.model_routing.change_notifications import model_routing_secrets_stamp_path
    stamp = model_routing_secrets_stamp_path(user_id=owner_user_id)
    return (*identity, stamp, _stat_identity(stamp))


_EMPTY = KnownCredentialRedactor(0, 0, 0, 0)
_lock = threading.Lock()
_building = threading.local()
_cached: dict = {}
_failing: set = set()


@dataclass
class _ScopedCredentials:
    boundary: OwnerBoundary
    repository: RepositoryPort | None
    cached: dict = field(default_factory=dict)
    failing: set = field(default_factory=set)
    lock: Any = field(default_factory=threading.Lock)


_scope: ContextVar[_ScopedCredentials | None] = ContextVar('credential_redaction_scope', default=None)


@contextmanager
def credential_redaction_scope(*, task: dict, owner_user_id: int):
    from lib.model_routing import OwnerBoundary
    from lib.model_routing.request_authority import request_routing_repository
    boundary = OwnerBoundary.create(owner_user_id, task.get('_tenant_id'))
    repository = request_routing_repository(task, boundary)
    current = _scope.get()
    if (repository is not None and current is not None
            and current.repository is repository and current.boundary == boundary):
        yield
        return
    token = _scope.set(_ScopedCredentials(boundary, repository))
    try:
        if repository is not None:
            known_credential_redactor(owner_user_id=owner_user_id)
        yield
    finally:
        _scope.reset(token)


def known_credential_redactor(*, owner_user_id: int | None = None) -> KnownCredentialRedactor:
    scope = _scope.get() if owner_user_id is not None else None
    scoped = scope if scope is not None and scope.repository is not None else None
    if scoped is not None and owner_user_id != scoped.boundary.owner_user_id:
        from lib.model_routing.domain import ModelRoutingError
        raise ModelRoutingError(
            "credential owner is outside its run's model-routing authority",
            kind='model_route_unavailable',
        )
    boundary = None
    if scope is not None and owner_user_id == scope.boundary.owner_user_id:
        boundary = scope.boundary
    elif owner_user_id is not None:
        from lib.model_routing import OwnerBoundary
        boundary = OwnerBoundary.create(owner_user_id)
    identity = _source_identity(None if scoped is not None else owner_user_id)
    cache = scoped.cached if scoped is not None else _cached
    lock = scoped.lock if scoped is not None else _lock
    cached = cache.get(boundary)
    if cached is not None and cached[0] == identity:
        return cached[1]
    if getattr(_building, 'active', False):
        return cached[1] if cached is not None else _EMPTY
    with lock:
        cached = cache.get(boundary)
        if cached is not None and cached[0] == identity:
            return cached[1]
        _building.active = True
        try:
            return _rebuild(boundary, identity, cached, scoped=scoped)
        finally:
            _building.active = False


def _rebuild(boundary, identity, cached, *, scoped=None) -> KnownCredentialRedactor:
    cache = scoped.cached if scoped is not None else _cached
    failing = scoped.failing if scoped is not None else _failing
    previous = cached[1] if cached is not None else _EMPTY
    try:
        labelled = [*_vault_values(), *_server_config_values(_server_config_path())]
    except Exception as exc:
        if scoped is not None:
            from lib.model_routing.domain import ModelRoutingError
            raise ModelRoutingError(
                'local credential recognition is unavailable',
                kind='model_route_unavailable',
            ) from exc
        logger.error('[CredentialRedaction] known-credential set reload failed: %s',
                     type(exc).__name__)
        cache[boundary] = (identity, previous)
        return previous
    if boundary is not None:
        try:
            values = (_model_routing_values(boundary, repository=scoped.repository)
                      if scoped is not None else _model_routing_values(boundary))
            labelled.extend(values)
        except Exception as exc:
            if scoped is not None:
                from lib.model_routing.domain import ModelRoutingError
                raise ModelRoutingError(
                    'request credential recognition is unavailable',
                    kind='model_route_unavailable',
                ) from exc
            if boundary not in failing:
                failing.add(boundary)
                logger.error('[CredentialRedaction] model-routing keys of owner %s unavailable: %s',
                             boundary.owner_user_id, type(exc).__name__)
            return previous or KnownCredentialRedactor.build(labelled)
        failing.discard(boundary)
    redactor = KnownCredentialRedactor.build(labelled)
    cache[boundary] = (identity, redactor)
    return redactor


def redact_value(value: Any, *, owner_user_id: int | None = None) -> Any:
    return known_credential_redactor(owner_user_id=owner_user_id).redact_value(value)

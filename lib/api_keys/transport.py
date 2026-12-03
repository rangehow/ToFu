"""Select a bearer candidate from supplied HTTP or WebSocket transport values (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Literal

from lib.server_boot._tail_bridge import call as _tail_call

SESSION_COOKIE = 'tofu_session'
TOKEN_PREFIXES = ('tofu_live_', 'tofu_admin_')


@dataclass(frozen=True, slots=True)
class CredentialCandidate:
    token: str = field(repr=False)
    source: Literal['header', 'x-api-key', 'cookie', 'query', 'none']


def select_credential(
    headers: Mapping[str, str] | None, cookies: Mapping[str, str] | None, query: Mapping[str, str] | None = None,
) -> CredentialCandidate:
    res = _tail_call('api_keys.select_credential', {
        'authorization': (headers.get('Authorization') or '') if headers is not None else '',
        'x_api_key': (headers.get('x-api-key') or '') if headers is not None else '',
        'cookie': (cookies.get(SESSION_COOKIE) or '') if cookies is not None else '',
        'query': (query.get('token') or '') if query is not None else '',
    }, sanitize=True, strict=False)
    return CredentialCandidate(str(res['token']), res['source'])

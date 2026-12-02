"""Provider-reported prompt counts backed by pure-Rust LRU cache."""

from __future__ import annotations

from array import array
from typing import Optional

from lib.log import get_logger
from lib.tool_results import _rust_bridge
from runtime_guards import resolve_resource_budget

from .tiktoken_counter import RequestLedger

logger = get_logger(__name__)

_IDENTITY_BYTES = 32
_MAX_MODEL_CHARS = 160
_USAGE_CACHE_CAPACITY = resolve_resource_budget(
    'TOFU_USAGE_CACHE_CAPACITY', maximum=8192)


class ProviderCount:
    """One provider-reported prompt count and the ledger of that request."""

    __slots__ = ('model', 'provider_tokens', 'local_tokens', 'encoding',
                 'identities', 'entry_tokens', 'opaque_replay_tokens',
                 '_index')

    def __init__(self, *, model: str, provider_tokens: int,
                 ledger: RequestLedger, opaque_replay_tokens: int) -> None:
        self.model = model
        self.provider_tokens = provider_tokens
        self.local_tokens = ledger.total
        self.encoding = ledger.encoding
        self.identities = b''.join(identity for identity, _ in ledger.entries)
        self.entry_tokens = array('Q', (tokens for _, tokens in ledger.entries))
        self.opaque_replay_tokens = opaque_replay_tokens
        self._index: dict[bytes, tuple[int, int]] | None = None

    @classmethod
    def _from_rust(cls, raw: dict) -> 'ProviderCount':
        obj = cls.__new__(cls)
        obj.model = str(raw['model'])
        obj.provider_tokens = int(raw['provider_tokens'])
        obj.local_tokens = int(raw['local_tokens'])
        obj.encoding = str(raw['encoding'])
        entries = raw.get('entries') or ()
        obj.identities = b''.join(bytes.fromhex(h) for h, _ in entries)
        obj.entry_tokens = array('Q', (int(t) for _, t in entries))
        obj.opaque_replay_tokens = int(raw.get('opaque_replay_tokens') or 0)
        obj._index = None
        return obj

    def index(self) -> dict[bytes, tuple[int, int]]:
        index = self._index
        if index is None:
            index = {}
            identities = self.identities
            for position, tokens in enumerate(self.entry_tokens):
                start = position * _IDENTITY_BYTES
                identity = identities[start:start + _IDENTITY_BYTES]
                occurrences, _ = index.get(identity, (0, tokens))
                index[identity] = (occurrences + 1, tokens)
            self._index = index
        return index


def record_provider_count(owner_key: str, *, model: str, provider_tokens: int,
                          ledger: Optional[RequestLedger],
                          opaque_replay_tokens: int = 0) -> None:
    if (not owner_key or not model or len(str(model)) > _MAX_MODEL_CHARS
            or not isinstance(ledger, RequestLedger)
            or type(provider_tokens) is not int or provider_tokens <= 0):
        return
    _rust_bridge.call(
        'tc_usage_record',
        {
            'owner_key': str(owner_key),
            'model': str(model),
            'provider_tokens': provider_tokens,
            'local_tokens': ledger.total,
            'encoding': ledger.encoding,
            'entries': [[identity.hex(), int(tokens)] for identity, tokens in ledger.entries],
            'opaque_replay_tokens': max(0, int(opaque_replay_tokens or 0)),
            'capacity': max(1, int(_USAGE_CACHE_CAPACITY)),
        },
    )


def provider_count(owner_key: str, model: str) -> Optional[ProviderCount]:
    if not owner_key or not model:
        return None
    raw = _rust_bridge.call(
        'tc_usage_get',
        {'owner_key': str(owner_key), 'model': str(model)},
    )
    return ProviderCount._from_rust(raw) if isinstance(raw, dict) else None


def invalidate(owner_key: str) -> None:
    if owner_key:
        _rust_bridge.call('tc_usage_invalidate', {'owner_key': str(owner_key)})


def clear_usage_cache() -> int:
    return int(_rust_bridge.call('tc_usage_clear'))


def usage_cache_snapshot() -> dict[str, int | float]:
    return dict(
        _rust_bridge.call('tc_usage_snapshot', {'capacity': _USAGE_CACHE_CAPACITY})
    )


def _reset_usage_cache_for_tests() -> None:
    _rust_bridge.call('tc_usage_reset')


__all__ = [
    'ProviderCount',
    'clear_usage_cache',
    'invalidate',
    'provider_count',
    'record_provider_count',
    'usage_cache_snapshot',
]

"""Read request-local quotes from the storage usage projection (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.cost import _enc

_POPULATION_KEYS = ('inputTokens', 'outputTokens', 'totalInputTokens',
                    'cacheReadTokens', 'cacheWriteTokens')
_COMPONENT_KEYS = ('inputCostCny', 'outputCostCny', 'cacheReadCostCny', 'cacheWriteCostCny')


def receipt_identity(row: Any) -> tuple | None:
    if not isinstance(row, dict):
        return None
    res = _rust_call('quotes.receipt_identity', {'row': _enc(row)}, sanitize=True, strict=False)
    return tuple(res) if isinstance(res, list) else None


def usage_population(usage: Any, *, sparse: bool = False) -> dict | None:
    """Project known counters without borrowing a price or another request's tier."""
    if not isinstance(usage, dict) or not usage:
        return None
    return _rust_call(
        'quotes.usage_population',
        {'usage': _enc(usage), 'sparse': bool(sparse)},
        sanitize=True,
        strict=False,
    )


def merge_usage_observations(target: dict, usage: Any, conflicts: set, path: tuple = ()) -> None:
    """Join public numeric wire observations, preserving zero and wire keys."""
    res = _rust_call(
        'quotes.merge_usage_observations',
        {
            'target': _enc(target),
            'usage': _enc(usage) if isinstance(usage, dict) else {},
            'conflicts': [list(p) for p in conflicts],
            'path': list(path),
        },
        sanitize=True,
        strict=False,
    )
    target.clear()
    target.update(res['target'])
    conflicts.clear()
    for p in res['conflicts']:
        conflicts.add(tuple(p))


def has_complete_price(quote: Any) -> bool:
    if not isinstance(quote, dict):
        return False
    return bool(
        _rust_call('quotes.has_complete_price', {'quote': _enc(quote)}, sanitize=True, strict=False)
    )


class RequestEvidence:
    """Join receipt copies before aggregation; unknown is not a conflicting value."""

    def __init__(self) -> None:
        self._state: dict[str, Any] = {'records': {}, 'seen': []}

    def begin_fold(self) -> None:
        self._state['seen'] = []

    def observe(self, rounds: Any) -> None:
        self._state = _rust_call(
            'quotes.evidence_observe',
            {'state': self._state, 'rounds': [_enc(r) for r in (rounds or ())] },
            sanitize=True,
            strict=False,
        )

    def take(self, rounds: Any, *, exclude_anonymous_usage: bool = False):
        res = _rust_call(
            'quotes.evidence_take',
            {
                'state': self._state,
                'rounds': [_enc(r) for r in (rounds or ())],
                'exclude_anonymous_usage': bool(exclude_anonymous_usage),
            },
            sanitize=True,
            strict=False,
        )
        self._state = res['state']
        allocated = [(pair[0], pair[1]) for pair in res['allocated']]
        unknown_ids = [tuple(x) if isinstance(x, list) else x for x in res['unknown_ids']]
        return allocated, list(res['covered']), bool(res['partial']), unknown_ids


def component_amount(quote: dict) -> float:
    try:
        return float(
            _rust_call('quotes.component_amount', {'quote': _enc(quote)}, sanitize=True, strict=False)
        )
    except RustRpcError as exc:
        if exc.kind == 'KeyError':
            raise KeyError(exc.message) from None
        raise TypeError(exc.message) from None


def has_receipt_evidence(rounds: Any) -> bool:
    return bool(
        _rust_call(
            'quotes.has_receipt_evidence',
            {'rounds': [_enc(r) for r in (rounds or ())]},
            sanitize=True,
            strict=False,
        )
    )


def fold_stored_quotes(rounds: Any, *, usage: Any = None, model: str = '', provider: Any = None) -> dict | None:
    """One stored-quote display fold for live and durable output."""
    return _rust_call(
        'quotes.fold_stored_quotes',
        {
            'rounds': [_enc(r) for r in (rounds or ())],
            'usage': _enc(usage) if isinstance(usage, dict) else None,
            'model': str(model or ''),
            'provider': provider,
        },
        sanitize=True,
        strict=False,
    )

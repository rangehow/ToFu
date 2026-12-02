"""lib/cost.py — Per-message cost calculation (pure-Rust backed single cost engine)."""

from __future__ import annotations

import math
from typing import Any, Optional

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.conversation_sync.settled_rows import (
    SettledDict, memo_get, memo_put, run_memo_get, run_memo_put,
)
from lib.log import get_logger
from lib.pricing import (
    DEFAULT_USD_CNY_RATE, get_pricing_data, lookup_pricing, pricing_revision,
)

logger = get_logger(__name__)

_USAGE_KEY_ALIASES = {
    'input': ('prompt_tokens', 'input_tokens'),
    'output': ('completion_tokens', 'output_tokens'),
    'cache_write': ('cache_write_tokens', 'cache_creation_input_tokens'),
    'cache_read': ('cache_read_tokens', 'cache_read_input_tokens',
                   'cached_tokens', 'effectiveCachedTokens',
                   'prompt_cache_hit_tokens', 'cached_content_token_count'),
    'thinking': ('reasoning_tokens', 'thinking_tokens'),
}
_USAGE_NESTED_ALIASES = {
    'cache_read': (('prompt_tokens_details', 'cached_tokens'),),
    'thinking': (('completion_tokens_details', 'reasoning_tokens'),),
}
_ADDITIVE_USAGE_DETAILS = frozenset({
    'prompt_tokens_details', 'completion_tokens_details',
    'input_tokens_details', 'output_tokens_details', 'cache_creation',
})
RESPONSES_INPUT_USAGE_KEY = '_wire_responses_input_usage'
_ANTHROPIC_RESIDUAL_KEYS = ('cache_read_input_tokens', 'cache_creation_input_tokens')
_ANTHROPIC_CACHE_WRITE_1H_MUL = 2.0


def _enc(value: Any) -> Any:
    """Preserve non-finite floats and non-JSON objects as non-null sentinels."""
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value if -(1 << 63) <= value < (1 << 64) else '__overflow_int__'
    if isinstance(value, float):
        return value if math.isfinite(value) else '__nonfinite__'
    if isinstance(value, dict):
        return {str(k): _enc(v) for k, v in value.items() if isinstance(k, str)}
    if isinstance(value, (list, tuple)):
        return [_enc(v) for v in value]
    return '__opaque__'


def accumulate_usage_into(total: dict, usage: Optional[dict]) -> None:
    """Add public numeric counters and one level of billing detail, in place."""
    if not isinstance(usage, dict):
        return
    pub_total = {
        k: _enc(v) for k, v in total.items()
        if isinstance(k, str) and not k.startswith('_')
    }
    pub_usage = {
        k: _enc(v) for k, v in usage.items()
        if isinstance(k, str) and not k.startswith('_')
    }
    updated = _rust_call(
        'cost.accumulate_usage',
        {'total': pub_total, 'usage': pub_usage},
        sanitize=True,
        strict=False,
    )
    for k, v in updated.items():
        if k in usage or k in _ADDITIVE_USAGE_DETAILS:
            if k in _ADDITIVE_USAGE_DETAILS and isinstance(v, dict):
                prev = total.get(k)
                merged = dict(prev) if isinstance(prev, dict) else {}
                for dk, dv in v.items():
                    if isinstance(usage.get(k), dict) and dk in usage[k]:
                        merged[dk] = dv
                if merged:
                    total[k] = merged
            else:
                total[k] = v


_DEFAULT_USAGE_KEY_ALIASES = dict(_USAGE_KEY_ALIASES)
_DEFAULT_USAGE_NESTED_ALIASES = dict(_USAGE_NESTED_ALIASES)


def normalize_usage(usage: Optional[dict]) -> dict:
    """Read a usage dict's token counts under either vendor spelling."""
    payload: dict[str, Any] = {'usage': _enc(usage) if isinstance(usage, dict) else None}
    if _USAGE_KEY_ALIASES != _DEFAULT_USAGE_KEY_ALIASES:
        payload['key_aliases'] = {k: list(v) for k, v in _USAGE_KEY_ALIASES.items()}
    if _USAGE_NESTED_ALIASES != _DEFAULT_USAGE_NESTED_ALIASES:
        payload['nested_aliases'] = {
            k: [list(pair) for pair in v] for k, v in _USAGE_NESTED_ALIASES.items()
        }
    return dict(_rust_call('cost.normalize_usage', payload, sanitize=True, strict=False))


def responses_input_usage_evidence(response: dict | None) -> dict:
    """Project a terminal Responses response into exact counts and closed statuses."""
    return dict(
        _rust_call(
            'cost.responses_input_usage_evidence',
            {'response': None if response is None else _enc(response)},
            sanitize=True,
            strict=False,
        )
    )


def is_responses_usage(usage: Optional[dict]) -> bool:
    """Even a usage-less settled Responses route requires an exact receipt."""
    if not isinstance(usage, dict):
        return False
    return bool(
        _rust_call(
            'cost.is_responses_usage',
            {'usage': _enc(usage)},
            sanitize=True,
            strict=False,
        )
    )


def reported_responses_input_usage(usage: Optional[dict]) -> dict | None:
    """Read only a well-formed adapter receipt; aliases cannot restore provenance."""
    if not isinstance(usage, dict):
        return None
    return _rust_call(
        'cost.reported_responses_input_usage',
        {'usage': _enc(usage)},
        sanitize=True,
        strict=False,
    )


def observed_cache_read(usage: Optional[dict]) -> Optional[int]:
    """Return cache-read tokens only when a provider actually reported them."""
    if not isinstance(usage, dict):
        return None
    return _rust_call(
        'cost.observed_cache_read',
        {'usage': _enc(usage)},
        sanitize=True,
        strict=False,
    )


def canonicalize_usage_cache_keys(usage: Optional[dict]) -> Optional[dict]:
    """Stamp canonical cache_read_tokens/cache_write_tokens keys IN PLACE."""
    if not isinstance(usage, dict):
        return usage
    res = _rust_call(
        'cost.canonicalize_usage_cache_keys',
        {'usage': _enc(usage)},
        sanitize=True,
        strict=False,
    )
    if isinstance(res, dict):
        if res.get('cache_read_tokens') and not (
            usage.get('cache_read_tokens') or usage.get('cache_read_input_tokens')
        ):
            usage['cache_read_tokens'] = res['cache_read_tokens']
        if res.get('cache_write_tokens') and not (
            usage.get('cache_write_tokens') or usage.get('cache_creation_input_tokens')
        ):
            usage['cache_write_tokens'] = res['cache_write_tokens']
    return usage


def usage_cache_convention(usage: Optional[dict]) -> str:
    """Return 'openai' or 'anthropic' — how to read usage's input."""
    if not isinstance(usage, dict):
        return 'openai'
    return str(
        _rust_call(
            'cost.usage_cache_convention',
            {'usage': _enc(usage)},
            sanitize=True,
            strict=False,
        )
    )


def split_input_tokens(usage: Optional[dict]) -> tuple[int, int]:
    """Return (uncached_input_tokens, total_input_tokens) for usage."""
    unc, tot = _rust_call(
        'cost.split_input_tokens',
        {'usage': _enc(usage) if isinstance(usage, dict) else None},
        sanitize=True,
        strict=False,
    )
    return int(unc), int(tot)


def observed_usage_totals(usage: Optional[dict], *, require_valid_cache=False) -> tuple[int, bool]:
    """Reported total tokens and whether both provider counters are known."""
    if not isinstance(usage, dict):
        return 0, False
    tot, comp = _rust_call(
        'cost.observed_usage_totals',
        {'usage': _enc(usage), 'require_valid_cache': bool(require_valid_cache)},
        sanitize=True,
        strict=False,
    )
    return int(tot), bool(comp)


def validate_reported_usage_counters(usage: dict) -> None:
    """Require explicit input/output counters for exact evidence accounting."""
    if not isinstance(usage, dict):
        raise ValueError('provider usage must be an object')
    try:
        _rust_call(
            'cost.validate_reported_usage_counters',
            {'usage': _enc(usage)},
            sanitize=True,
            strict=False,
        )
    except RustRpcError as exc:
        raise ValueError(exc.message) from None


def billable_usage_evidence(usage: dict) -> dict:
    """Retain only canonical cost inputs, preserving absent/malformed counters."""
    return dict(
        _rust_call(
            'cost.billable_usage_evidence',
            {'usage': usage if isinstance(usage, dict) else {}},
            sanitize=True,
            strict=False,
        )
    )


def synthesize_usage(*, input_tokens: int = 0, output_tokens: int = 0,
                     cache_read_tokens: int = 0, cache_write_tokens: int = 0,
                     reasoning_tokens: int = 0) -> dict:
    """Build a usage dict from SCALARS, spelled so its convention survives."""
    return dict(
        _rust_call(
            'cost.synthesize_usage',
            {
                'input_tokens': int(input_tokens or 0),
                'output_tokens': int(output_tokens or 0),
                'cache_read_tokens': int(cache_read_tokens or 0),
                'cache_write_tokens': int(cache_write_tokens or 0),
                'reasoning_tokens': int(reasoning_tokens or 0),
            },
            sanitize=True,
            strict=False,
        )
    )


def merge_usage_totals(base: Optional[dict], extra: Optional[dict]) -> dict:
    """Add extra's token counts onto base, returning a NEW dict."""
    out = dict(base or {})
    accumulate_usage_into(out, extra)
    return out


def _legacy_preset_to_model(model_id: str) -> str:
    return model_id or ''


def _round(value: float, places: int = 4) -> float:
    factor = 10 ** places
    return round(value * factor) / factor


def _cache_write_1h_tokens(usage: dict, cache_write: int) -> int:
    return int(
        _rust_call(
            'cost.cache_write_1h_tokens',
            {'usage': _enc(usage) if isinstance(usage, dict) else None, 'cache_write': int(cache_write)},
            sanitize=True,
            strict=False,
        )
    )


def compute_cost(
    usage: Optional[dict],
    model_id: str = '',
    provider_id: Optional[str] = None,
    *,
    at: Optional[float] = None,
    pricing_override: Optional[dict] = None,
    pricing_data: Optional[dict] = None,
    unrounded_cny_components: bool = False,
) -> Optional[dict]:
    """Compute USD + CNY cost from a usage dict."""
    if not usage or not isinstance(usage, dict):
        return None
    model_id = _legacy_preset_to_model(model_id or '')
    enc_usage = _enc(usage)
    _, total_input = split_input_tokens(usage)
    if pricing_data is None:
        pricing_data = get_pricing_data()
    mp = pricing_override if pricing_override is not None else (lookup_pricing(
        model_id,
        provider_id,
        at=at,
        prompt_tokens=total_input,
    ) if model_id else None)
    is_claude_model = False
    if model_id and isinstance(usage.get('cache_creation'), dict):
        from lib.model_info import is_claude
        is_claude_model = bool(is_claude(model_id))
    return _rust_call(
        'cost.compute_cost',
        {
            'usage': enc_usage,
            'model_id': model_id,
            'provider_id': provider_id,
            'resolved_pricing': mp,
            'pricing_data': pricing_data,
            'is_claude': is_claude_model,
            'unrounded_cny_components': bool(unrounded_cny_components),
        },
        sanitize=True,
        strict=False,
    )


def compute_api_rounds_cost(
    api_rounds,
    *,
    fallback_model_id: str = '',
    fallback_provider_id: Optional[str] = None,
    use_frozen_costs: bool = False,
) -> Optional[dict]:
    """Sum an API-round ledger without flattening model/pricing identity."""
    rows = tuple(api_rounds or ())
    frozen = bool(use_frozen_costs)
    mode = (fallback_model_id, fallback_provider_id, frozen)
    memoizable = type(fallback_model_id) is str and (
        fallback_provider_id is None or type(fallback_provider_id) is str)
    start, run = run_memo_get(rows, _SETTLED_RUN_KEY) if memoizable else (0, None)
    pricing = None
    if run is not None and run.mode == mode and not frozen:
        pricing = _LedgerPricing()
    if run is None or run.mode != mode or not (frozen or run.priced_under(pricing)):
        start, run = 0, _SettledRunFold.empty(mode)
    models, providers, sources = set(run.models), set(run.providers), set(run.sources)
    validity = dict(run.validity)
    entries: list[tuple] = []
    run_end = None if memoizable else 0
    run_close = None
    for position in range(start, len(rows)):
        round_entry = rows[position]
        if run_end is None and type(round_entry) is not SettledDict:
            run_end, run_close = position, _run_close(entries, models, providers, sources, validity)
        if not isinstance(round_entry, dict):
            continue
        usage = round_entry.get('usage')
        if not frozen and (not isinstance(usage, dict) or not usage):
            continue
        model = str(round_entry.get('model') or fallback_model_id or '')
        provider = (round_entry.get('provider_id')
                    or round_entry.get('providerId')
                    or fallback_provider_id)
        if frozen:
            if 'cost' not in round_entry:
                raise ValueError('frozen cost aggregation requires every round snapshot')
            cost = round_entry.get('cost')
            if cost is not None and not isinstance(cost, dict):
                raise ValueError('frozen round cost must be a canonical mapping')
            terms = None
        else:
            if run_end is None and not (provider is None or type(provider) is str):
                run_end, run_close = position, _run_close(entries, models, providers, sources, validity)
            if pricing is None:
                pricing = _LedgerPricing()
            cost, terms = pricing.round_cost(round_entry, usage, model, provider)
            if run_end is None:
                validity[(model, provider)] = pricing.validity_by_route[(model, provider)]
        if not cost:
            continue
        entries.append((cost, terms))
        if model:
            models.add(model)
        if provider:
            providers.add(str(provider))
        if cost.get('pricingSource'):
            sources.add(str(cost['pricingSource']))
    if run_end is None:
        run_end, run_close = len(rows), _run_close(entries, models, providers, sources, validity)

    sums = _ColumnSums(run.sums, run.compensations)
    run_state = None
    for index, (cost, terms) in enumerate(entries):
        if run_close is not None and index == run_close[0]:
            run_state = sums.state()
        sums.add(terms if terms is not None else _aggregate_terms(cost))
    if run_end > start:
        if run_state is None:
            run_state = sums.state()
        closed, closed_models, closed_providers, closed_sources, closed_validity = run_close
        run_memo_put(rows, run_end, _SETTLED_RUN_KEY, _SettledRunFold(
            mode, closed_validity, run.count + closed, *run_state,
            closed_models, closed_providers, closed_sources))
    count = run.count + len(entries)
    if not count:
        return None
    totals = dict(zip(_AGGREGATE_KEYS, sums.totals()))
    return {
        'costUsd': _round(sum(totals[key] for key in _AGGREGATE_USD_KEYS)),
        'costCny': _round(sum(totals[key] for key in _AGGREGATE_CNY_KEYS)),
        'pricingSource': 'api_round_aggregate',
        'pricingSnapshot': {
            'kind': 'apiRoundAggregate',
            'rounds': count,
            'models': sorted(models),
            'providers': sorted(providers),
            'sources': sorted(sources),
        },
        **{key: int(totals[key]) for key in _AGGREGATE_TOKEN_KEYS},
        **{key: _round(totals[key], 9) for key in _AGGREGATE_USD_KEYS},
        **{key: _round(totals[key], 6) for key in _AGGREGATE_CNY_KEYS},
        'cacheSavingsUsd': _round(totals['cacheSavingsUsd'], 6),
        'cacheSavingsCny': _round(totals['cacheSavingsCny'], 6),
    }


_AGGREGATE_TOKEN_KEYS = (
    'inputTokens', 'outputTokens', 'totalInputTokens',
    'cacheWriteTokens', 'cacheReadTokens', 'thinkingTokens',
)
_AGGREGATE_USD_KEYS = (
    'inputCostUsd', 'outputCostUsd',
    'cacheWriteCostUsd', 'cacheReadCostUsd',
)
_AGGREGATE_CNY_KEYS = (
    'inputCostCny', 'outputCostCny',
    'cacheWriteCostCny', 'cacheReadCostCny',
)
_AGGREGATE_KEYS = (_AGGREGATE_TOKEN_KEYS + _AGGREGATE_USD_KEYS
                   + _AGGREGATE_CNY_KEYS + ('cacheSavingsUsd', 'cacheSavingsCny'))
_PRICING_DATA_FIELDS = ('usdToCny', 'inputPrice', 'outputPrice',
                        'cacheWriteMul', 'cacheReadMul')


def _aggregate_terms(cost: dict) -> tuple:
    return tuple(float(cost.get(key) or 0.0) for key in _AGGREGATE_KEYS)


class _ColumnSums:
    """Bit-identical CPython 3.12 Neumaier float column sums, resumable after any row."""

    __slots__ = ('sums', 'compensations')

    def __init__(self, sums=None, compensations=None):
        self.sums = None if sums is None else list(sums)
        self.compensations = None if compensations is None else list(compensations)

    def add(self, values) -> None:
        sums = self.sums
        if sums is None:
            self.sums = [0 + value for value in values]
            self.compensations = [0.0] * len(values)
            return
        compensations = self.compensations
        for index, value in enumerate(values):
            total = sums[index]
            step = total + value
            if abs(total) >= abs(value):
                compensations[index] += (total - step) + value
            else:
                compensations[index] += (value - step) + total
            sums[index] = step

    def state(self) -> tuple:
        if self.sums is None:
            return None, None
        return tuple(self.sums), tuple(self.compensations)

    def totals(self) -> list:
        return [total + compensation
                if compensation and math.isfinite(compensation) else total
                for total, compensation in zip(self.sums, self.compensations)]


_SETTLED_RUN_KEY = ('api-rounds-settled-run-fold',)


class _SettledRunFold:
    __slots__ = ('mode', 'validity', 'count', 'sums', 'compensations',
                 'models', 'providers', 'sources')

    def __init__(self, mode, validity, count, sums, compensations,
                 models, providers, sources):
        self.mode = mode
        self.validity = validity
        self.count = count
        self.sums = sums
        self.compensations = compensations
        self.models = models
        self.providers = providers
        self.sources = sources

    @classmethod
    def empty(cls, mode) -> '_SettledRunFold':
        return cls(mode, (), 0, None, None, frozenset(), frozenset(), frozenset())

    def priced_under(self, pricing: '_LedgerPricing') -> bool:
        return all(pricing._validity(model, provider) == validity
                   for (model, provider), validity in self.validity)


def _run_close(entries, models, providers, sources, validity) -> tuple:
    return (len(entries), frozenset(models), frozenset(providers), frozenset(sources),
            tuple(validity.items()))


class _LedgerPricing:
    def __init__(self):
        self.revision = pricing_revision()
        self.data = get_pricing_data()
        self.data_key = tuple(
            repr(self.data.get(field)) for field in _PRICING_DATA_FIELDS)
        self.validity_by_route: dict = {}

    def _validity(self, model: str, provider) -> tuple:
        route = (model, provider)
        validity = self.validity_by_route.get(route)
        if validity is None:
            resolved = lookup_pricing(model, provider) if model else None
            validity = (self.revision, self.data_key,
                        repr((resolved or {}).get('peakMul')))
            self.validity_by_route[route] = validity
        return validity

    def round_cost(self, round_entry, usage, model: str, provider):
        if type(round_entry) is not SettledDict or not (
                provider is None or type(provider) is str):
            return compute_cost(usage, model_id=model, provider_id=provider,
                                pricing_data=self.data), None
        key = ('api-round-cost', model, provider)
        validity = self._validity(model, provider)
        cached = memo_get(round_entry, key)
        if cached is not None and cached[0] == validity:
            return cached[1], cached[2]
        cost = compute_cost(usage, model_id=model, provider_id=provider,
                            pricing_data=self.data)
        terms = _aggregate_terms(cost) if cost else None
        memo_put(round_entry, key, (validity, cost, terms))
        return cost, terms


__all__ = ['compute_cost', 'compute_api_rounds_cost',
           'observed_usage_totals',
           'normalize_usage', 'canonicalize_usage_cache_keys', 'observed_cache_read',
           'split_input_tokens', 'usage_cache_convention', 'synthesize_usage',
           'merge_usage_totals']

"""Fold today's Turn quotes and reprice the observed token mix at catalog rates."""

from lib.cost import compute_cost
from lib.pricing import MODEL_PRICING, QWEN_PRICING_CNY, get_pricing_data, normalize_pricing

_COMPONENT_KEYS = ('inputCostCny', 'outputCostCny', 'cacheReadCostCny', 'cacheWriteCostCny')


def _call(op, payload):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


class DayTokenCosts:
    """Accumulate disjoint token counts even when their recorded price is zero."""

    def __init__(self):
        self.buckets = {k: {'tokens': 0, 'cost_cny': 0.0} for k in ('input', 'output', 'cache_read', 'cache_write')}
        self.cache_write_1h = 0
        self.partial = False
        self.used_fallback_rates = False

    def _state(self):
        return {'buckets': self.buckets, 'cache_write_1h': self.cache_write_1h,
                'partial': self.partial, 'used_fallback_rates': self.used_fallback_rates}

    def _apply_state(self, state):
        self.buckets, self.cache_write_1h = state['buckets'], state['cache_write_1h']
        self.partial, self.used_fallback_rates = bool(state['partial']), bool(state['used_fallback_rates'])

    def add(self, quote):
        return self.add_population(quote, quote) if quote else (0.0, 0)

    def add_population(self, population, quote=None):
        res = _call('daily_report_token_costs_add_population', {
            'state': self._state(), 'population': population, 'quote': quote,
        })
        self._apply_state(res['state'])
        return res['amount_cny'], res['token_count']

    def finish(self, date):
        plan = _call('daily_report_token_costs_reprice_plan', {
            'state': self._state(),
            'model_pricing_keys': list(MODEL_PRICING.keys()),
            'qwen_pricing_keys': list(QWEN_PRICING_CNY.keys()),
        })
        model_quotes, usage = [], plan['usage']
        if usage is not None:
            pricing_data = get_pricing_data()
            for model_id in plan['model_ids']:
                rate = normalize_pricing(model_id, MODEL_PRICING.get(model_id))
                if rate.get('contextTiers'):
                    rate.update(rate['contextTiers'][0])
                if 'input' not in rate or 'output' not in rate:
                    continue
                quote = compute_cost(usage, model_id, pricing_override=rate,
                                     pricing_data=pricing_data, unrounded_cny_components=True)
                model_quotes.append({'id': model_id, 'name': rate.get('name') or model_id,
                                     'quote': {k: quote[k] for k in _COMPONENT_KEYS}})
        return _call('daily_report_token_costs_finish', {
            'state': self._state(), 'date': date.isoformat(), 'model_quotes': model_quotes,
        })

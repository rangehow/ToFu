"""Pricing — lazy Rust-backed static model pricing tables and dated-pin folding."""

from __future__ import annotations

from pathlib import Path
import threading
from types import MappingProxyType

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from lib.pricing._revision import RevisionedTable

logger = get_logger(__name__)

# Authoritative static tables live in packages/tofu-core-utils/src/pricing/tables.rs.
# Promo note for 'claude-sonnet-5': promo $2/$10 ended 2026-08-31; standard $3.0/$15.0 applies.
# RETIRED 2026-07-24: 'deepseek-chat' and 'deepseek-reasoner' removed; successors start at 'deepseek-v4-pro':

DEFAULT_USD_CNY_RATE = 7.24
DEFAULT_USD_DISPLAY_RATES = MappingProxyType({'USD': 1.0, 'CNY': DEFAULT_USD_CNY_RATE, 'JPY': 159.0, 'KRW': 1385.0})
_OPENAI_CONTRACT_PATH = Path(__file__).resolve().parent.parent / 'model_info' / 'data' / 'openai.json'
_tables_init_lock = threading.Lock()


def _ensure_tables() -> tuple[RevisionedTable, RevisionedTable]:
    g = globals()
    if 'MODEL_PRICING' in g and 'QWEN_PRICING_CNY' in g:
        return g['MODEL_PRICING'], g['QWEN_PRICING_CNY']
    with _tables_init_lock:
        if 'MODEL_PRICING' not in g or 'QWEN_PRICING_CNY' not in g:
            data = _bridge.call('pr_static_tables', {'openai_contract_path': str(_OPENAI_CONTRACT_PATH)})
            models = {}
            for mid, row in data['model_pricing'].items():
                peak = row.get('peak')
                if isinstance(peak, dict) and isinstance(peak.get('windows'), list):
                    peak['windows'] = [tuple(w) for w in peak['windows']]
                models[mid] = row
            qwen = {
                mid: {**row, 'input': [(int(t), float(p)) for t, p in row['input']],
                      'output': [(int(t), float(p)) for t, p in row['output']]}
                for mid, row in data['qwen_pricing_cny'].items()
            }
            g.setdefault('MODEL_PRICING', RevisionedTable(models))
            g.setdefault('QWEN_PRICING_CNY', RevisionedTable(qwen))
    return g['MODEL_PRICING'], g['QWEN_PRICING_CNY']


def __getattr__(name: str):
    if name in ('MODEL_PRICING', 'QWEN_PRICING_CNY'):
        _ensure_tables()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def __dir__() -> list[str]:
    return sorted(set(globals()) | {'MODEL_PRICING', 'QWEN_PRICING_CNY'})


def pricing_for_model(model_id):
    """Return the MODEL_PRICING row for *model_id*, or ``None``."""
    models = _ensure_tables()[0]
    if not isinstance(model_id, str):
        return models.get(model_id)
    for key in _bridge.call('pr_model_lookup_keys', {'model_id': model_id}):
        row = models.get(key)
        if row is not None:
            return row
    return None

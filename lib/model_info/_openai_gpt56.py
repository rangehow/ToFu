"""Verified GPT-5.6 public-API contract shared by backend consumers (pure-Rust backed)."""

from __future__ import annotations

from pathlib import Path
from typing import Any

from lib.tool_results import _rust_bridge as _bridge

_CONTRACT_PATH = Path(__file__).with_name('data') / 'openai.json'


def _load_contract() -> tuple[dict[str, Any], dict[str, Any]]:
    res = _bridge.call('mi_load_gpt56_contract', {'path': str(_CONTRACT_PATH)})
    return res['template'], res['contract']


OPENAI_TEMPLATE, GPT56_CONTRACT = _load_contract()
GPT56_MODEL_IDS = frozenset(GPT56_CONTRACT['models'])
GPT56_ALIAS_TARGET = str(GPT56_CONTRACT['alias']['gpt-5.6'])
GPT56_REASONING_EFFORTS = tuple(GPT56_CONTRACT['reasoning_efforts'])
GPT56_DEFAULT_REASONING_EFFORT = str(GPT56_CONTRACT['default_reasoning_effort'])
GPT56_CONTEXT_WINDOW = int(GPT56_CONTRACT['context_window'])
GPT56_MAX_OUTPUT_TOKENS = int(GPT56_CONTRACT['max_output_tokens'])
GPT56_LONG_CONTEXT_THRESHOLD = int(GPT56_CONTRACT['long_context_threshold'])
GPT56_CACHE_WRITE_MUL = float(GPT56_CONTRACT['cache_write_mul'])
GPT56_CACHE_READ_MUL = float(GPT56_CONTRACT['cache_read_mul'])


def is_official_gpt56_model(model: str) -> bool:
    return str(model or '').strip().lower() in GPT56_MODEL_IDS


def normalize_gpt56_reasoning_effort(value: Any) -> str:
    return str(
        _bridge.call(
            'mi_gpt56_normalize_effort',
            {'value': str(value) if value is not None else None},
        )
    )


def gpt56_pricing_rows() -> dict[str, dict[str, Any]]:
    return dict(_bridge.call('mi_gpt56_pricing_rows', {'contract': GPT56_CONTRACT}))


def gpt56_slot_configs() -> dict[str, dict[str, Any]]:
    rows = _bridge.call(
        'mi_gpt56_slot_configs',
        {'template': OPENAI_TEMPLATE, 'contract': GPT56_CONTRACT},
    )
    return {
        model_id: {**spec, 'caps': set(spec['caps'])}
        for model_id, spec in rows.items()
    }


__all__ = [
    'OPENAI_TEMPLATE', 'GPT56_CONTRACT', 'GPT56_MODEL_IDS',
    'GPT56_ALIAS_TARGET', 'GPT56_REASONING_EFFORTS',
    'GPT56_DEFAULT_REASONING_EFFORT', 'GPT56_CONTEXT_WINDOW',
    'GPT56_MAX_OUTPUT_TOKENS', 'GPT56_LONG_CONTEXT_THRESHOLD',
    'GPT56_CACHE_WRITE_MUL', 'GPT56_CACHE_READ_MUL',
    'is_official_gpt56_model', 'normalize_gpt56_reasoning_effort',
    'gpt56_pricing_rows', 'gpt56_slot_configs',
]

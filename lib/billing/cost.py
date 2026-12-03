"""Convert canonical dynamic request prices to integer wallet charges (Rust-backed)."""

from __future__ import annotations

from lib.billing import _rust_bridge
from lib.billing.cost_types import CostBreakdown
from lib.billing.pricing import get_default_margin
from lib.cost import compute_cost

MICRO_PER_USD = MICRO_PER_CREDIT = 1_000_000


def compute_request_cost(model: str, *, input_tokens: int = 0, output_tokens: int = 0, cache_read_tokens: int = 0, cache_write_tokens: int = 0, reasoning_tokens: int = 0, provider_id: str | None = None, margin: float = -1.0, raw_usage: dict | None = None) -> CostBreakdown:
    if margin < 0:
        margin = get_default_margin()
    from lib.cost import synthesize_usage
    usage = dict(raw_usage) if isinstance(raw_usage, dict) else synthesize_usage(input_tokens=input_tokens, output_tokens=output_tokens, cache_read_tokens=cache_read_tokens, cache_write_tokens=cache_write_tokens, reasoning_tokens=reasoning_tokens)
    cc = compute_cost(usage, model_id=model or '', provider_id=provider_id)
    res = _rust_bridge.call('bill_cost_breakdown', {'model': model or '', 'margin': float(margin), 'cc': cc}, sanitize=True, strict=False)
    return CostBreakdown(int(res['micro']), int(res['base_micro']), int(res['margin_micro']), str(res['matched_model']), dict(res['components']), dict(res['snapshot']))


def estimate_request_cost(model: str, *, prompt_tokens: int, max_completion_tokens: int = 1024, headroom: float = 1.5) -> int:
    b = compute_request_cost(model, input_tokens=prompt_tokens, output_tokens=max_completion_tokens)
    return int(_rust_bridge.call('bill_cost_estimate', {'micro': b.micro, 'headroom': float(headroom)}))


def micro_to_credits(micro: int) -> float:
    return float(_rust_bridge.call('bill_cost_display', {'kind': 'micro_to_credits', 'micro': micro}))


def credits_to_micro(credits: float) -> int:
    return int(_rust_bridge.call('bill_cost_display', {'kind': 'credits_to_micro', 'credits': float(credits)}))


def format_credits(micro: int, *, precision: int = 4) -> str:
    return str(_rust_bridge.call('bill_cost_display', {'kind': 'format_credits', 'micro': micro, 'precision': int(precision)}))


__all__ = ['CostBreakdown', 'MICRO_PER_CREDIT', 'compute_request_cost', 'estimate_request_cost', 'micro_to_credits', 'credits_to_micro', 'format_credits']

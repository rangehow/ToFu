"""Read-only paired research-quality comparison (Rust-backed); never launches paid work."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

METRICS = ('supported_claim_precision', 'counterevidence_recall',
           'useful_hypothesis_rate', 'reproduction_success_rate')
MAX_PAIRS = 100
MATCHED_IDENTITIES = ('task_digest', 'corpus_digest', 'model', 'budget_digest')
EFFICIENCY_FORMAT = 'tofu.research-efficiency/v1'
EFFICIENCY_METRICS = ('wall_seconds', 'human_active_seconds', 'human_interventions')


def system_digest_valid(value):
    return isinstance(value, str) and len(value) == 64 and all(char in '0123456789abcdef' for char in value)


def compare_quality(pairs: list[dict]) -> dict:
    """Validate complete matched pairs; invalid pairs stay visible, never imputed."""
    if not isinstance(pairs, list):
        raise ValueError('quality comparison requires at most 100 pairs')
    return _rb.call('research_compare_quality', {'pairs': pairs}, sanitize=True)

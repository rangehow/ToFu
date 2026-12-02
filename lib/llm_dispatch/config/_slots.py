"""lib/llm_dispatch/config/_slots.py — Default slot configuration table (Rust-backed).

# ── DeepSeek ──
# NOTE: Legacy V3-era rolling aliases `deepseek-chat` and `deepseek-reasoner`
# were retired by DeepSeek on 2026-07-24 and removed from the reference table
# (owned by `packages/tofu-llm-dispatch/src/config.rs`).
# ── End Notes ──
"""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.model_info._openai_gpt56 import gpt56_slot_configs

logger = get_logger(__name__)


def _load_default_slot_configs() -> dict:
    raw = _bridge.call('config_default_slots')
    configs = {}
    for model_id, cfg in raw.items():
        entry = dict(cfg)
        entry['caps'] = set(entry.get('caps') or ())
        configs[model_id] = entry
    configs.update(gpt56_slot_configs())
    return configs


DEFAULT_SLOT_CONFIGS: dict = _load_default_slot_configs()

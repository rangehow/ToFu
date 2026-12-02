# HOT_PATH — functions in this module are called per-request.
"""lib/model_info/_max_output.py — Per-model max output token limits (pure-Rust backed)."""

from __future__ import annotations

from functools import lru_cache

from lib.log import get_logger
from lib.model_info._family import (
    is_claude,
    is_deepseek,
    is_doubao,
    is_ernie,
    is_gemini,
    is_glm,
    is_gpt,
    is_kimi,
    is_longcat,
    is_minimax,
    is_muse_ember,
    is_muse_spark,
    is_qwen,
)
from lib.model_info._openai_gpt56 import GPT56_CONTRACT  # ensure contract loaded
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)
_ = GPT56_CONTRACT


@lru_cache(maxsize=2048)
def _max_output_for(family: str, model: str) -> int:
    return int(_bridge.call('mi_max_output', {'family': family, 'model': model}))


def _qwen_max_output(model: str) -> int:
    return _max_output_for('qwen', str(model))


def _minimax_max_output(model: str) -> int:
    return _max_output_for('minimax', str(model))


def _ernie_max_output(model: str) -> int:
    return _max_output_for('ernie', str(model))


def _deepseek_max_output(model: str) -> int:
    return _max_output_for('deepseek', str(model))


def _kimi_max_output(model: str) -> int:
    return _max_output_for('kimi', str(model))


def _gpt_max_output(model: str) -> int:
    return _max_output_for('gpt', str(model))


_MODEL_MAX_OUTPUT = {
    'longcat': (is_longcat, 65536),
    'qwen': (is_qwen, _qwen_max_output),
    'gemini': (is_gemini, 65536),
    'minimax': (is_minimax, _minimax_max_output),
    'kimi': (is_kimi, _kimi_max_output),
    'doubao': (is_doubao, 16384),
    'ernie': (is_ernie, _ernie_max_output),
    'gpt': (is_gpt, _gpt_max_output),
    'glm': (is_glm, 131072),
    'deepseek': (is_deepseek, _deepseek_max_output),
    'muse_spark': (is_muse_spark, 943718),
    'muse_ember': (is_muse_ember, 524288),
    'claude': (is_claude, 128000),
}

_DEFAULT_UNKNOWN_MAX_OUTPUT = 16384

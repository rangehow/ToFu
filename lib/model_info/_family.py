# HOT_PATH — functions in this module are called per-request.
"""lib/model_info/_family.py — Model family detection predicates (pure-Rust backed)."""

from __future__ import annotations

from functools import lru_cache

from lib.log import get_logger
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)


@lru_cache(maxsize=16384)
def _probe(kind: str, model: str) -> bool:
    return bool(_bridge.call('mi_family_probe', {'kind': kind, 'model': model}))


def is_claude(model: str) -> bool:
    return _probe('claude', str(model))


@lru_cache(maxsize=2048)
def claude_line_version(model: str, line: str) -> tuple[int, int] | None:
    res = _bridge.call('mi_claude_line_version', {'model': str(model), 'line': str(line)})
    return (int(res[0]), int(res[1])) if isinstance(res, list) and len(res) == 2 else None


def is_claude_opus_47(model: str) -> bool:
    return _probe('claude_opus_47', str(model))


def is_longcat(model: str) -> bool:
    return _probe('longcat', str(model))


def is_qwen(model: str) -> bool:
    return _probe('qwen', str(model))


def is_gemini(model: str) -> bool:
    return _probe('gemini', str(model))


def is_minimax(model: str) -> bool:
    return _probe('minimax', str(model))


def is_doubao(model: str) -> bool:
    return _probe('doubao', str(model))


def is_glm(model: str) -> bool:
    return _probe('glm', str(model))


@lru_cache(maxsize=2048)
def glm_line_version(model: str) -> tuple[int, int] | None:
    res = _bridge.call('mi_glm_line_version', {'model': str(model)})
    return (int(res[0]), int(res[1])) if isinstance(res, list) and len(res) == 2 else None


def is_glm53(model: str) -> bool:
    return _probe('glm53', str(model))


def is_kimi(model: str) -> bool:
    return _probe('kimi', str(model))


def is_kimi_k3(model: str) -> bool:
    return _probe('kimi_k3', str(model))


def is_kimi_k27_code(model: str) -> bool:
    return _probe('kimi_k27_code', str(model))


def is_ernie(model: str) -> bool:
    return _probe('ernie', str(model))


def is_gpt(model: str) -> bool:
    return _probe('gpt', str(model))


def is_gpt5(model: str) -> bool:
    return _probe('gpt5', str(model))


def is_gpt_56(model: str) -> bool:
    return _probe('gpt_56', str(model))


def is_deepseek(model: str) -> bool:
    return _probe('deepseek', str(model))


@lru_cache(maxsize=2048)
def deepseek_line_version(model: str) -> tuple[int, int] | None:
    res = _bridge.call('mi_deepseek_line_version', {'model': str(model)})
    return (int(res[0]), int(res[1])) if isinstance(res, list) and len(res) == 2 else None


def is_muse_spark(model: str) -> bool:
    return _probe('muse_spark', str(model))


def is_muse_ember(model: str) -> bool:
    return _probe('muse_ember', str(model))


def is_grok(model: str) -> bool:
    return _probe('grok', str(model))

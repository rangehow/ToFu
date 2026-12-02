"""Tier 2 Hugging Face ``AutoTokenizer`` backend (repo resolution in pure Rust)."""

from __future__ import annotations

import os
import threading
from typing import Any, Optional

from lib.log import get_logger
from lib.tool_results import _rust_bridge

from .base import (
    TokenCounter,
    count_images,
    iter_message_texts,
    _IMAGE_TOKENS_DEFAULT,
    _STRUCTURAL_OVERHEAD_TOKENS,
)

logger = get_logger(__name__)

_AUTOFETCH = os.environ.get('TOFU_TOKEN_COUNTER_HF_AUTOFETCH', '0').strip() in ('1', 'true', 'yes')
_lock = threading.Lock()
_tokenizers: dict[str, Any] = {}
_available: Optional[bool] = None


def _resolve_repo(model: str) -> Optional[str]:
    return _rust_bridge.call('tc_hf_resolve_repo', {'model': model or ''})


def _get_tokenizer(model: str):
    global _available
    if _available is False:
        return None
    repo = _resolve_repo(model)
    if not repo:
        return None
    with _lock:
        if repo in _tokenizers:
            return _tokenizers[repo]
        local_only = not _AUTOFETCH
        try:
            from transformers import AutoTokenizer  # type: ignore
        except ImportError:
            logger.info('[TokenCounter] transformers not installed — HF backend unavailable')
            _available = False
            return None
        except Exception as e:
            logger.warning('[TokenCounter] transformers import failed: %s', e)
            _available = False
            return None
        try:
            tok = AutoTokenizer.from_pretrained(
                repo, trust_remote_code=False, local_files_only=local_only,
            )
            _tokenizers[repo] = tok
            _available = True
            logger.info('[TokenCounter] HF tokenizer loaded: %s (local_only=%s)',
                        repo, local_only)
            return tok
        except Exception as e:
            if local_only:
                logger.debug('[TokenCounter] HF tokenizer %s not cached locally: %s', repo, e)
            else:
                logger.warning('[TokenCounter] HF tokenizer %s load failed: %s', repo, e)
            return None


class HuggingFaceCounter(TokenCounter):
    """Exact offline count via HF tokenizer."""

    name = 'huggingface'
    confidence = 'exact'
    needs_network = False

    def supports(self, model: str) -> bool:
        return _available is not False and _resolve_repo(model) is not None

    def count(self, messages: list, *, model: str,
              system: Any = None, tools: Any = None,
              **kwargs) -> Optional[int]:
        tok = _get_tokenizer(model)
        if tok is None:
            return None
        try:
            total = sum(
                len(tok.encode(txt, add_special_tokens=False))
                for txt in iter_message_texts(messages, system, tools)
            )
            total += 4 * (len(messages) if messages else 0)
            total += count_images(messages) * _IMAGE_TOKENS_DEFAULT
            total += _STRUCTURAL_OVERHEAD_TOKENS
            return total
        except Exception as e:
            logger.warning('[TokenCounter] HF count failed: %s', e)
            return None


__all__ = ['HuggingFaceCounter']

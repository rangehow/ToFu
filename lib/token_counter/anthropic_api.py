"""Tier 3 Anthropic ``count_tokens`` backend (URL & body shaping in pure Rust)."""

from __future__ import annotations

from typing import Any, Optional

from lib.log import get_logger
from lib.http_transport.client import http_post
from lib.tool_results import _rust_bridge

from .base import TokenCounter
from .config import API_TIMEOUT

logger = get_logger(__name__)


def _resolve_anthropic_count_url(base_url: str) -> Optional[str]:
    return _rust_bridge.call('tc_anthropic_count_url', {'base_url': base_url or ''})


def _build_anthropic_count_body(messages, *, model, system=None, tools=None) -> dict:
    return dict(
        _rust_bridge.call(
            'tc_anthropic_count_body',
            {
                'messages': list(messages or ()),
                'model': model,
                'system': system,
                'tools': tools,
            },
            sanitize=True,
        )
    )


class AnthropicAPICounter(TokenCounter):
    """Exact upstream count for Claude models."""

    name = 'anthropic_api'
    confidence = 'exact'
    needs_network = True

    def supports(self, model: str) -> bool:
        m = (model or '').lower()
        return 'claude' in m or 'anthropic' in m

    def count(self, messages: list, *, model: str,
              system: Any = None, tools: Any = None,
              api_base_url: Optional[str] = None,
              api_key: Optional[str] = None,
              **kwargs) -> Optional[int]:
        if not api_base_url or not api_key:
            return None
        url = _resolve_anthropic_count_url(api_base_url)
        if not url:
            return None
        try:
            import requests  # noqa: F401
            from lib.proxy import proxies_for as _proxies_for  # noqa: F401
        except ImportError as e:
            logger.warning('[TokenCounter] requests / lib.proxy import failed: %s', e)
            return None
        body = _build_anthropic_count_body(messages, model=model, system=system, tools=tools)
        headers = {
            'Authorization': f'Bearer {api_key}',
            'anthropic-version': '2023-06-01',
            'Content-Type': 'application/json',
        }
        try:
            r = http_post(url, json=body, headers=headers,
                          timeout=(10, API_TIMEOUT), verify=True)
            if r.status_code != 200:
                logger.warning('[TokenCounter] Anthropic count_tokens HTTP %d: %.200s',
                               r.status_code, r.text)
                return None
            data = r.json()
            n = data.get('input_tokens')
            if isinstance(n, int) and n >= 0:
                return n
            logger.warning('[TokenCounter] Anthropic response missing input_tokens: %r', data)
            return None
        except Exception as e:
            logger.warning('[TokenCounter] Anthropic count_tokens exception: %s', e)
            return None


__all__ = ['AnthropicAPICounter']

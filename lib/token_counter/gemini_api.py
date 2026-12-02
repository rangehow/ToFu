"""Tier 3 Gemini ``countTokens`` backend (URL & body shaping in pure Rust)."""

from __future__ import annotations

from typing import Any, Optional

from lib.log import get_logger
from lib.http_transport.client import http_post
from lib.tool_results import _rust_bridge

from .base import TokenCounter
from .config import API_TIMEOUT

logger = get_logger(__name__)


def _resolve_gemini_count_url(base_url: str, model: str) -> Optional[str]:
    return _rust_bridge.call(
        'tc_gemini_count_url',
        {'base_url': base_url or '', 'model': model or ''},
    )


def _build_gemini_count_body(messages, *, system=None) -> dict:
    return dict(
        _rust_bridge.call(
            'tc_gemini_count_body',
            {'messages': list(messages or ()), 'system': system},
            sanitize=True,
        )
    )


class GeminiAPICounter(TokenCounter):
    """Exact upstream count for Gemini models (native endpoint only)."""

    name = 'gemini_api'
    confidence = 'exact'
    needs_network = True

    def supports(self, model: str) -> bool:
        return 'gemini' in (model or '').lower()

    def count(self, messages: list, *, model: str,
              system: Any = None, tools: Any = None,
              api_base_url: Optional[str] = None,
              api_key: Optional[str] = None,
              **kwargs) -> Optional[int]:
        if not api_base_url or not api_key:
            return None
        url = _resolve_gemini_count_url(api_base_url, model)
        if not url:
            return None
        try:
            import requests  # noqa: F401
            from lib.proxy import proxies_for as _proxies_for  # noqa: F401
        except ImportError as e:
            logger.warning('[TokenCounter] requests / lib.proxy import failed: %s', e)
            return None
        body = _build_gemini_count_body(messages, system=system)
        sep = '&' if '?' in url else '?'
        url_with_key = f'{url}{sep}key={api_key}'
        headers = {
            'Authorization': f'Bearer {api_key}',
            'Content-Type': 'application/json',
        }
        try:
            r = http_post(url_with_key, json=body, headers=headers,
                          timeout=(10, API_TIMEOUT), verify=True)
            if r.status_code != 200:
                logger.warning('[TokenCounter] Gemini countTokens HTTP %d: %.200s',
                               r.status_code, r.text)
                return None
            data = r.json()
            n = data.get('totalTokens') or data.get('total_tokens')
            if isinstance(n, int) and n >= 0:
                return n
            logger.warning('[TokenCounter] Gemini response missing totalTokens: %r', data)
            return None
        except Exception as e:
            logger.warning('[TokenCounter] Gemini countTokens exception: %s', e)
            return None


__all__ = ['GeminiAPICounter']

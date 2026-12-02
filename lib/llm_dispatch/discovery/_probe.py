"""lib/llm_dispatch/discovery/_probe.py — Full one-shot provider probe (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger, log_context
from lib.proxy import register_no_proxy_url as _register_no_proxy_url

from ._balance import _probe_balance_url
from ._brand import _detect_brand
from ._discover import discover_models
from ._thinking import _detect_thinking_format
from ._url import is_local_endpoint, normalize_base_url

logger = get_logger(__name__)


def probe_provider(base_url: str, api_key: str,
                   models_path: str = '', *,
                   force_local: bool = False) -> dict:
    """One-shot provider probe: discover models, detect brand, find balance URL."""
    base_url = normalize_base_url(base_url)
    logger.info('[Probe] Starting probe for %s', base_url)
    with log_context('probe_provider', logger=logger):
        brand, name = _detect_brand(base_url)
        is_local = force_local or brand == 'local' or is_local_endpoint(base_url)
        if is_local:
            _register_no_proxy_url(base_url)
        if force_local and brand != 'local':
            brand = 'local'
            name = 'Local %s' % name if not name.lower().startswith('local') else name
        logger.info('[Probe] Brand detected: %s (%s) from %s', brand, name, base_url)

        models, effective_base = discover_models(
            base_url, api_key, models_path=models_path, return_effective=True)
        if effective_base != base_url:
            logger.info('[Probe] base_url %s → %s (/v1 fallback)', base_url, effective_base)
            base_url = effective_base
        if not models:
            return {
                'ok': False,
                'error': '在 %s 未发现任何模型。请检查 API 地址和密钥是否正确。' % base_url,
                'brand': brand,
                'name': name,
                'base_url': base_url,
                'is_local': is_local,
            }

        logger.info('[Probe] Discovered %d models', len(models))
        thinking_format = _detect_thinking_format(models, brand)
        logger.info('[Probe] Thinking format suggestion: %s', thinking_format or '(auto-detect)')
        balance_url = '' if is_local else _probe_balance_url(base_url, api_key)
        summary = _bridge.call('discovery_summarize_probe', {'models': models})
        logger.info('[Probe] Complete: %d models, balance=%s, brand=%s',
                    len(models), bool(balance_url), brand)
        return {
            'ok': True,
            'brand': brand,
            'name': name,
            'base_url': base_url,
            'is_local': is_local,
            'models': models,
            'balance_url': balance_url,
            'thinking_format': thinking_format,
            'summary': summary,
        }

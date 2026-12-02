"""Project the anonymous HTTP route into one isolated browser context (Rust-backed)."""

import requests

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config


def _browser_proxy_options(value):
    """Use Playwright's separate authentication fields without leaking userinfo."""
    if not isinstance(value, str):
        raise ValueError('Unsupported browser proxy configuration')
    return _rb.call('readers', {'action': 'browser_proxy_options', 'value': value})


def anonymous_browser_proxy(url):
    """Reuse the first eligible HTTP route, including its learned preference."""
    from tofu_search.search.proxy_mode import proxy_mode_manager

    config = get_config()
    if config.browser_proxy_resolver is not None:
        selected = config.browser_proxy_resolver(url)
    else:
        _host_key, plan = proxy_mode_manager.fetch_attempt_plan(url, config)
        _mode, proxies = plan[0]
        selected = requests.utils.get_environ_proxies(url) if proxies is None else proxies
    proxy = requests.utils.select_proxy(url, selected)
    return _browser_proxy_options(proxy) if proxy else None

"""Rendering-admission signals from the extraction owner's sanitized DOM.

``needs_rendering`` delegates directly to Rust ``readability.rs``.
"""

from __future__ import annotations

import re

from tofu_search._rust_bridge import bridge as _rb

PRIMARY_SELECTORS = ('main', '[role="main"]', 'article')
_ROOT_IDS = frozenset({'root', 'app', '__next', '__nuxt', 'main-app', 'react-root', 'vue-app'})
_JS_REQUIRED = (
    'enable javascript', 'requires javascript', 'javascript is required',
    'javascript is disabled', 'need javascript', 'activate javascript',
    'turn on javascript', '启用 javascript', '需要启用 javascript',
    '请启用 javascript', '开启 javascript',
)
_LOADING = re.compile(r'(?:loading|please wait|正在加载|加载中|载入中)[\s.!…。]*', re.I)


def javascript_notice(soup):
    return any(any(term in node.get_text(' ', strip=True).lower() for term in _JS_REQUIRED)
               for node in soup.find_all('noscript')
               if not any(parent.name in {'template', 'script'} for parent in node.parents))


def rendering_signals(soup, *, requires_javascript=False):
    roots = [node for node in soup.find_all(lambda node: (
        node.get('id') in _ROOT_IDS or node.has_attr('data-reactroot')
        or node.has_attr('ng-app') or node.has_attr('ng-version')))
        if not any(p.name == 'template' for p in node.parents)]
    regions = []
    for selector in PRIMARY_SELECTORS:
        regions = [node for node in soup.select(selector)
                   if not any(p.name == 'template' for p in node.parents)]
        if regions:
            break
    primary_text = ' '.join(node.get_text(' ', strip=True) for node in regions).strip()
    return {
        'application_root': bool(roots),
        'primary_region': bool(regions),
        'readable_primary': bool(primary_text and not _LOADING.fullmatch(primary_text)),
        'requires_javascript': bool(requires_javascript),
    }


def empty_application_main(signals):
    return bool(signals and signals.get('application_root') and signals.get('primary_region')
                and not signals.get('readable_primary'))


def needs_rendering(html_length, extracted_text, signals):
    return bool(_rb.call('extract-html', {
        'action': 'needs_rendering',
        'html_length': int(html_length or 0),
        'extracted_text': extracted_text or '',
        'signals': signals if isinstance(signals, dict) else {},
    }))

"""Select a literal HTML fragment via Rust ``readability.rs``."""

from __future__ import annotations

from tofu_search._rust_bridge import bridge as _rb


def fragment_identifier(url):
    """Decode a conventional element identifier once, without normalization."""
    if not url or '#' not in str(url):
        return None
    return _rb.call('extract-html', {'action': 'fragment_identifier', 'url': str(url)})


def select_fragment_html(soup, identifier):
    """Return a scoped document, or None when the original page must remain."""
    if not identifier:
        return None
    html = soup if isinstance(soup, str) else str(soup)
    out = _rb.call('extract-html', {
        'action': 'select_fragment',
        'html': html,
        'identifier': str(identifier),
    })
    return out.get('html')

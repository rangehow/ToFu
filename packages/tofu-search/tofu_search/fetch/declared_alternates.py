"""Publisher-declared text representations of a received HTML document (Rust-backed)."""

from tofu_search._rust_bridge import bridge as _rb

TEXT_ALTERNATE_TYPES = frozenset({'text/markdown', 'text/x-markdown', 'text/plain'})


def is_text_alternate_type(media_type):
    return bool(_rb.call('readers', {
        'action': 'is_text_alternate_type',
        'media_type': str(media_type or ''),
    }))


def declared_text_alternate(document_url, headers, html):
    """Return the first same-origin text alternate the response declares, or None."""
    link_header = ''
    if headers is not None:
        link_header = headers.get('Link') or ''
        if not link_header:
            for k, v in headers.items():
                if str(k).lower() == 'link' and v:
                    link_header = str(v)
                    break
    return _rb.call('readers', {
        'action': 'declared_text_alternate',
        'document_url': document_url or '',
        'link_header': link_header,
        'html': html or '',
    })

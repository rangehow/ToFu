"""Restore received React/Fizz boundary completions via Rust ``readability.rs``."""

from __future__ import annotations

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.fetch.utils import _get_bs4 as _get_bs4


def restore_completed_streams(html):
    """Return ordinary HTML unchanged; move only uniquely declared completions."""
    if not html or '$RC' not in html or '<template' not in html or 'hidden' not in html:
        return html
    restored = _rb.call('extract-html', {'action': 'restore_streams', 'html': html})
    return html if restored == html else restored

"""Shared inert Markdown body rendering for artifact preview and PDF export."""

from lib.error_envelope._rust_bridge import call as _call


def render_markdown_html(content: str) -> str:
    try:
        from markdown_it import MarkdownIt
    except ImportError:
        return _call('art_markdown_fallback_html', {'content': content or ''})
    return MarkdownIt('commonmark', {
        'breaks': True, 'html': False, 'linkify': True, 'typographer': False,
    }).render(content or '')

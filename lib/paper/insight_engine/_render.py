"""Rendering — a grounded insight dict → a Markdown section (Rust-backed single path)."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)


def render_insight_markdown(insight, ui_lang='en'):
    """Render a grounded insight dict to a Markdown section."""
    if not isinstance(insight, dict):
        return ''
    return _rust_call(
        'render_insight_markdown',
        {'insight': sanitize_json(insight), 'ui_lang': ui_lang or 'en'},
    )

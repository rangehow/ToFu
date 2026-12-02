"""Place extracted figures into report Markdown deterministically — Rust-backed single path."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)


def inject_images_into_report(report_md, images, lang='en', appendix=True,
                              allow_images=True):
    """Auto-insert extracted figures/tables into the report markdown."""
    if not report_md:
        return report_md
    return _rust_call(
        'inject_images_into_report',
        {
            'report_md': report_md,
            'images': sanitize_json(list(images) if images else []),
            'lang': lang or 'en',
            'appendix': bool(appendix),
            'allow_images': bool(allow_images),
        },
    )

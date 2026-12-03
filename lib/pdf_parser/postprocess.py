"""lib/pdf_parser/postprocess.py — Text post-processing for PDF extraction (pure-Rust)."""

from lib.billing import _rust_bridge

__all__ = ['strip_manuscript_line_numbers', 'cleanup_markdown']


def strip_manuscript_line_numbers(text: str) -> str:
    """Remove line numbers commonly found in review/manuscript PDFs."""
    return _rust_bridge.call('pdf_strip_manuscript_line_numbers', {'text': text})


def cleanup_markdown(md_text: str) -> str:
    """Light cleanup of pymupdf4llm output quirks."""
    return _rust_bridge.call('pdf_cleanup_markdown', {'md_text': md_text})

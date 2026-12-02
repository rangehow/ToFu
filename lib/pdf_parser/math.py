"""lib/pdf_parser/math.py — Math formula detection and wrapping (pure-Rust engine)."""

from lib.billing import _rust_bridge

__all__ = ['postprocess_math_blocks']


def postprocess_math_blocks(md_text: str) -> str:
    """Wrap standalone formula lines AND multi-line formula blocks with $$ fences."""
    return _rust_bridge.call('pdf_postprocess_math_blocks', {'md_text': md_text})

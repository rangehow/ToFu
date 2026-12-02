"""Bounded native PPTX package QA, independent of Office installation (single-path pure Rust)."""

from __future__ import annotations

import os

from lib.slides._rust_bridge import call as _rust_call


def inspect_pptx_package(path: str, *, expected_pages: int | None = None) -> dict:
    """Return a finite verdict; malformed or incomplete packages cannot pass."""
    return dict(_rust_call('slides_pptx_qa_inspect', {
        'path': os.fspath(path),
        'expected_pages': expected_pages,
    }))

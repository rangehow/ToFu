"""Read-only verification of the generated standalone browser dependency graph."""
from __future__ import annotations

from pathlib import Path

from lib.http_transport.generated_frontend_vendor import KATEX_STATIC_SHA256
from lib.runtime._rust_bridge import call as _rust_call


def vendor_asset_mismatches(root: Path) -> list[str]:
    """Report every missing, unreadable or altered declared asset via Rust."""
    return list(_rust_call('http_transport.verify_vendor_assets', {
        'root': str(root),
        'expected': dict(KATEX_STATIC_SHA256),
    })['mismatches'])

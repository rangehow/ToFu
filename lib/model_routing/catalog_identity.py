"""Bind exact discovered catalog identities without inventing probe evidence.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc


def inherit_discovered_metadata(rows, models):
    """Fill absent listing facts from unique public Models, retaining overrides."""
    return list(
        _rust_call(
            "inherit_discovered_metadata",
            {"rows": list(rows), "models": list(models)},
        )
    )


def reconcile_catalog_identities(
    document: dict, *, access_id: str | None = None
) -> int:
    res = _rust_call(
        "reconcile_catalog_identities",
        {"document": document, "access_id": access_id},
    )
    _sync_doc(document, res["document"])
    return int(res["count"])

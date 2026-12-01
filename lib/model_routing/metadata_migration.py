"""One-way metadata provenance repair for pre-inheritance routing aggregates.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from collections import defaultdict

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc

from .display_names import price_names_digest
from .domain import _extra_thinking_formats
from .model_defaults import current_model_defaults


def _historical_csync_contexts(document: dict) -> dict[str, int]:
    """Compute legacy context_profile windows only for csync-offering-* rows."""
    csync_offerings = [
        o
        for o in document.get("offerings", ())
        if isinstance(o, dict)
        and "inherited_model_fields" not in o
        and o.get("identity_state") == "confirmed"
        and str(o.get("offering_id") or "").startswith("csync-offering-")
    ]
    if not csync_offerings:
        return {}
    from lib.model_info import context_profile

    providers = {
        a["provider_access_id"]: a["provider_id"]
        for a in document.get("provider_accesses", ())
    }
    wires_by_offering: dict[str, set[str]] = defaultdict(set)
    for dep in document.get("deployments", ()):
        wires_by_offering[dep["offering_id"]].add(dep["wire_model_id"])
    result: dict[str, int] = {}
    for offering in csync_offerings:
        oid = offering["offering_id"]
        wires = wires_by_offering.get(oid) or set()
        if len(wires) == 1:
            wire = next(iter(wires))
            pid = providers.get(offering["provider_access_id"], "")
            result[oid] = int(context_profile(wire, pid).get("window") or 32768)
    return result


def reconcile_offering_metadata(
    document, *, provider_templates=(), legacy_receipt=None
):
    defaults = current_model_defaults()
    res = _rust_call(
        "reconcile_offering_metadata",
        {
            "document": document,
            "provider_templates": list(provider_templates),
            "legacy_receipt": legacy_receipt,
            "historical_contexts": _historical_csync_contexts(document),
            "price_names_digest": price_names_digest(),
            **defaults.defaults_payload(),
            "extra_thinking_formats": _extra_thinking_formats(),
        },
    )
    _sync_doc(document, res["document"])
    return list(res["repairs"])


def cutover_generated_model_contexts(document, receipt):
    """Model identities whose current context the first legacy cutover generated."""
    defaults = current_model_defaults()
    pairs = _rust_call(
        "cutover_generated_model_contexts",
        {
            "document": document,
            "receipt": receipt,
            "price_names_digest": price_names_digest(),
            **defaults.defaults_payload(),
            "extra_thinking_formats": _extra_thinking_formats(),
        },
    )
    return {(p[0], p[1]) for p in pairs}


def reconcile_generated_model_context(document, *, generated, official_directory):
    """Replace a proven cutover-default Model context with the developer fact."""
    if not generated:
        return []
    res = _rust_call(
        "reconcile_generated_model_context",
        {
            "document": document,
            "generated": [[c, m] for c, m in sorted(generated)],
            "official_directory": list(official_directory),
        },
    )
    _sync_doc(document, res["document"])
    return list(res["repairs"])

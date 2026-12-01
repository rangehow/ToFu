"""Import missing catalog identities without rewriting owner Model settings.

Single-path pure-Rust authority via ``_rust_bridge`` for catalog entity merging.
"""

from __future__ import annotations

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc

from .domain import public_projection


def defer_incomplete_discovered_models(incoming, *, existing_models):
    """Keep unverified new supplier identities pending outside the Model registry."""
    from .registration import registration_missing_fields

    known = {(r["creator_id"], r["model_id"]) for r in existing_models}
    deferred = {
        (r["creator_id"], r["model_id"])
        for r in public_projection(incoming)["models"]
        if (r["creator_id"], r["model_id"]) not in known
        and registration_missing_fields(r)
    }
    if not deferred:
        return
    incoming["models"] = [
        r
        for r in incoming["models"]
        if (r["creator_id"], r["model_id"]) not in deferred
    ]
    pending_ids = set()
    for offering in incoming["offerings"]:
        ref = offering.get("model") or {}
        if (ref.get("creator_id"), ref.get("model_id")) in deferred:
            offering.update(
                identity_state="pending_identity", pending_model_id=ref["model_id"]
            )
            offering.pop("model")
            pending_ids.add(offering["offering_id"])
    for deployment in incoming["deployments"]:
        if deployment["offering_id"] in pending_ids:
            deployment["identity_confidence"] = "pending"
    for credential in incoming["credentials"]:
        auth = credential["authorization"]
        auth["models"] = [
            r
            for r in auth["models"]
            if (r["creator_id"], r["model_id"]) not in deferred
        ]


def merge_missing_catalog_entities(document, incoming):
    updated = _rust_call(
        "merge_missing_catalog_entities",
        {"document": document, "incoming": incoming},
    )
    _sync_doc(document, updated)

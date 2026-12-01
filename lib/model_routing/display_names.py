"""Model display-name policy: human-readable names derived from the wire id.

Single-path pure-Rust authority via ``lib.model_routing._rust_bridge``.
Uses absolute imports so isolated snapshot tests that copy this file keep working.
"""

from __future__ import annotations

import re

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import daemon_generation as _daemon_generation

_WORD_SEPARATORS = re.compile(r"[\s._/\-]+")

_price_names_by_spelling: dict[str, str] | None = None
_price_names_digest_cache: tuple[int, str] | None = None


def _spelling_key(value: str) -> str:
    return _WORD_SEPARATORS.sub("", value.casefold())


def _price_names() -> dict[str, str]:
    """Maintained price-card names indexed by spelling key, built once."""
    global _price_names_by_spelling
    if _price_names_by_spelling is None:
        from lib.pricing import MODEL_PRICING

        index: dict[str, str] = {}
        for wire_id, row in MODEL_PRICING.items():
            name = row.get("name") if isinstance(row, dict) else None
            if isinstance(name, str) and name.strip():
                index.setdefault(_spelling_key(str(wire_id)), name)
        _price_names_by_spelling = index
    return _price_names_by_spelling


def price_names_digest() -> str:
    """Register the maintained price-name map in the Rust daemon and return its digest."""
    global _price_names_digest_cache
    gen = _daemon_generation()
    if _price_names_digest_cache is not None and _price_names_digest_cache[0] == gen:
        return _price_names_digest_cache[1]
    res = _rust_call("register_price_names", {"price_names": _price_names()})
    digest = str(res["digest"])
    _price_names_digest_cache = (_daemon_generation(), digest)
    return digest


def price_card_name(model_id: str) -> str | None:
    """The maintained price-card name for this wire, if any."""
    return _price_names().get(_spelling_key(model_id))


def canonical_display_name(value: object) -> str:
    """The one spelling of *value* this policy publishes (idempotent)."""
    if not isinstance(value, str):
        return ""
    return str(_rust_call("canonical_display_name", {"value": value}))


def resolve_display_name(model_id: str, declared: object = None) -> str:
    """The display name to publish for *model_id* (never a bare wire id)."""
    return str(
        _rust_call(
            "resolve_display_name",
            {
                "model_id": str(model_id),
                "declared": declared if isinstance(declared, str) else None,
                "price": price_card_name(str(model_id)),
            },
        )
    )


def is_derived_display_name(name: object, model_id: str) -> bool:
    """Whether a stored name is catalog-derived, so a repair may replace it."""
    if not isinstance(name, str):
        return True
    return bool(
        _rust_call(
            "is_derived_display_name",
            {
                "name": name,
                "model_id": str(model_id),
                "price": price_card_name(str(model_id)),
            },
        )
    )


def display_name_issues(name: object, model_id: str) -> list[str]:
    """Violations of the published display-name rule; [] when conforming."""
    if not isinstance(name, str):
        return ["display_name.empty"]
    return list(
        _rust_call(
            "display_name_issues",
            {"name": name, "model_id": str(model_id)},
        )
    )


def audit_models(models, prices=None) -> list[dict]:
    """One audit row per Model: resolved name, source, price, violations."""
    if prices is None:
        from lib.pricing import MODEL_PRICING

        prices = MODEL_PRICING
    return list(
        _rust_call(
            "audit_models",
            {
                "models": list(models),
                "prices": dict(prices),
                "price_names_digest": price_names_digest(),
            },
        )
    )


def duplicate_display_names(models) -> list[dict]:
    """Distinct Models of one Creator sharing a display name."""
    return list(_rust_call("duplicate_display_names", {"models": list(models)}))


def wire_identity_conflicts(document: dict) -> list[dict]:
    """One provider-scoped wire bound to more than one Model identity."""
    return list(_rust_call("wire_identity_conflicts", {"document": document}))


__all__ = [
    "audit_models",
    "canonical_display_name",
    "display_name_issues",
    "duplicate_display_names",
    "is_derived_display_name",
    "price_card_name",
    "price_names_digest",
    "resolve_display_name",
    "wire_identity_conflicts",
]

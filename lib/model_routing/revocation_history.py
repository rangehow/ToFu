"""Record owner-authored grant edits (pure-Rust authority via ``_rust_bridge``)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.model_routing._rust_bridge import call as _rust_call
from lib.model_routing._rust_bridge import sync_document_in_place as _sync_doc


def preserve_seen_history(previous: Mapping[str, Any], candidate: dict[str, Any]) -> None:
    """Do not accept client history; cancel reservations no longer reachable."""
    _sync_doc(candidate, _rust_call("preserve_seen_history", {"previous": dict(previous), "candidate": candidate}))


def record_explicit_revocations(previous: Mapping[str, Any], candidate: dict[str, Any]) -> None:
    """Derive history from normalized owner replacements, never client history."""
    _sync_doc(candidate, _rust_call("record_explicit_revocations", {"previous": dict(previous), "candidate": candidate}))

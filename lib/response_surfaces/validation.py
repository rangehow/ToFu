"""Semantic admission for composable response surfaces (Rust-backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call


def validate_surface_semantics(payload):
    _tail_call('response_surfaces.validate_semantics', {'payload': payload}, sanitize=True, strict=False)

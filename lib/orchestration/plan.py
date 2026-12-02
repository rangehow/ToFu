"""Dry-run compiler for validated orchestration definitions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def compile_plan(definition: dict) -> dict:
    """Describe execution order without running agents."""
    return _rust_call('graph.compile_plan', {'definition': definition})


__all__ = ['compile_plan']

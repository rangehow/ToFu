"""Prompt and catalogue policy for orchestration graph composition (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def composer_catalogue() -> tuple[str, str]:
    """Project canonical role/control contracts into prompt catalogue text."""
    res = _rust_call('specs.composer_catalogue', {})
    return res['roles'], res['controls']


def build_composer_messages(
    requirement: str,
    current: dict | None,
    history: list[dict] | None,
) -> list[dict]:
    """Build the bounded conversation supplied to the composition model."""
    return _rust_call('specs.build_composer_messages', {
        'requirement': requirement,
        'current': current,
        'history': history,
    })


__all__ = ['build_composer_messages', 'composer_catalogue']

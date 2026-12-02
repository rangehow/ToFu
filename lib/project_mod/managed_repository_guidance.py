"""Default AGENTS.md for a folder Tofu has just prepared as a managed repository.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""
from __future__ import annotations

from lib.project_mod import _rust_bridge


def render_default_guidance(folder_name: str, versioned: list[str], shared: dict[str, str],
                            environments: list[str]) -> str:
    """Render guidance from observed facts; nothing about the project's purpose is guessed."""
    safe_folder = folder_name.encode('utf-8', 'surrogateescape').decode('utf-8', 'replace')
    safe_versioned = [p.encode('utf-8', 'surrogateescape').decode('utf-8', 'replace') for p in versioned]
    safe_shared = {
        k.encode('utf-8', 'surrogateescape').decode('utf-8', 'replace'): v
        for k, v in shared.items()
    }
    return _rust_bridge.call('render_default_guidance', {
        'folder_name': safe_folder,
        'versioned': safe_versioned,
        'shared': safe_shared,
        'environments': list(environments),
    })

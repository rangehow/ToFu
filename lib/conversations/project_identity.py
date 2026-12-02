"""Canonical project identity and push-channel routing.

Single-path Rust implementation via ``tofu-turn-lifecycle-cli``.
"""

from __future__ import annotations

from lib.conversations import _rust_bridge as _rb


def normalize_project_path(project_path: str) -> str:
    """Strip trailing separators exactly as the browser project key does."""
    if not project_path:
        return ''
    return _rb.invoke('text', 'normalize_project_path', project_path=str(project_path))


def project_channel_key(project_path: str) -> str:
    """Return the path-free 16-character routing key for project push."""
    if not project_path:
        return ''
    return _rb.invoke('text', 'project_channel_key', project_path=str(project_path))


__all__ = ['normalize_project_path', 'project_channel_key']

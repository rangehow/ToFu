"""lib/artifacts — Renderable chat artifacts (Markdown / HTML / SVG / Rich / File)."""

from __future__ import annotations

from lib.artifacts.core import (
    ArtifactNotFoundError, ArtifactSizeError, create_artifact, delete_artifact,
    detect_format, get_artifact, get_artifact_meta, is_renderable_path,
    list_artifacts, list_pinned_or_recent, list_versions, public_meta, set_pinned,
)
from lib.artifacts.events import emit_artifact_event
from lib.artifacts.scanner import scan_message

__all__ = [
    'ArtifactNotFoundError', 'ArtifactSizeError', 'create_artifact', 'delete_artifact',
    'detect_format', 'emit_artifact_event', 'get_artifact', 'get_artifact_meta',
    'is_renderable_path', 'list_artifacts', 'list_pinned_or_recent', 'list_versions',
    'public_meta', 'scan_message', 'set_pinned',
]

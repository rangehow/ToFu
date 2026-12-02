# HOT_PATH
"""Source-image resolution + prior image-gen history extraction.

Base submodule of the ``executor_image`` package. Owns the shared
``_APP_ROOT`` constant and the ``_images_dir()`` authority (both consumed by
the sibling ``_svg`` / ``_save`` submodules), so it must stay dependency-free
of the other package submodules to keep the import graph acyclic.
"""

from __future__ import annotations

import os

from lib.log import get_logger

logger = get_logger(__name__)

# ── Shared constant: application root ──
_APP_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))


def _images_dir() -> str:
    """Absolute path to the uploads/images dir under the resolved runtime base.

    User-generated images are USER STATE referenced from the DB by
    ``/api/images/`` URLs, so they must co-locate with the DB via
    ``runtime_paths.uploads_root()`` — not the code tree. Byte-identical to
    ``<repo>/uploads/images`` in the default in-tree layout; falls back to it
    if runtime_paths is somehow unavailable.
    """
    try:
        from lib.runtime.runtime_paths import uploads_root
        return os.path.join(uploads_root(), 'images')
    except Exception as e:  # pragma: no cover — defensive
        logger.debug('[Tool:generate_image] uploads_root() unavailable, using in-tree: %s', e)
        return os.path.join(_APP_ROOT, 'uploads', 'images')


def _resolve_source_image(image_ref: str) -> dict | None:
    """Resolve an image reference (URL or local path) to ``{image_b64, mime_type}``.

    Thin wrapper over the centralized :func:`lib.attachments.resolve_attachment`
    (which owns the disk/DB/URL/data-URI resolution for every uploaded-file
    kind). Kept as the image-gen edit path's entry point — it narrows the
    resolver's richer result to the ``{image_b64, mime_type}`` shape this path
    has always returned.

    Handles:
    - Local ``/api/images/xxx.png`` paths → read from disk
    - Remote ``https://...`` URLs → download
    - ``data:image/...;base64,...`` data URIs → extract

    Returns:
        dict ``{image_b64, mime_type}`` on success, None on failure.
    """
    if not image_ref:
        return None
    from lib.attachments import resolve_attachment
    resolved = resolve_attachment(image_ref)
    if not resolved or resolved.get('kind') != 'image':
        return None
    return {'image_b64': resolved['image_b64'], 'mime_type': resolved['mime_type']}


def _extract_image_gen_history(task, messages=None):
    """Extract prior image generation history for multi-turn editing."""
    from lib.tasks_pkg import _core_rust_bridge as _core_bridge
    return _core_bridge.call(
        'runtime_and_workspace.extract_image_gen_history',
        {
            'messages': list(messages) if messages else [],
            'tool_rounds': list(task.get('toolRounds') or []),
        },
        sanitize=True,
    )

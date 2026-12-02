# HOT_PATH
"""Project image projection and optional write-artifact presentation.

Entry points: prepare_project_image_result, maybe_promote_write_to_artifact.
Image projection is pure presentation; artifact promotion uses existing guarded
project reads and the artifact service. Neither function settles a tool round
or admits file execution. The project handler owns their order and settlement.
"""
from __future__ import annotations

import os

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _screenshot_to_descriptor(img, filename=''):
    if not isinstance(img, dict):
        return {'uri': '', 'format': '', 'filename': filename}
    return {
        'uri': img.get('dataUrl', '') or '',
        'format': img.get('format', 'png'),
        'filename': filename,
    }


def prepare_project_image_result(fn_name, fn_args, tool_content, *,
                                 svg_renders, response_assets):
    """Return image content/metadata, or None for ordinary text results."""
    if not isinstance(tool_content, dict) or not (
        tool_content.get('__batch_images__') or tool_content.get('__screenshot__')
    ):
        return None
    res = _rust_bridge.call(
        'handlers.prepare_project_image_result',
        {
            'fn_name': str(fn_name or ''),
            'fn_args': fn_args if isinstance(fn_args, dict) else {},
            'tool_content': tool_content,
            'svg_renders': list(svg_renders or ()),
            'response_assets': response_assets,
        },
        sanitize=True,
    )
    if res is None:
        return None
    return res['toolContent'], res['meta']


def maybe_promote_write_to_artifact(task, fn_name, fn_args, project_path, meta):
    """Detect renderable writes (md/html/svg) and persist + emit artifact event.

    Mutates ``meta`` in place to attach ``artifactId`` so the chat-side
    tool round can render an "Open in panel" chip.

    This is best-effort: any failure (DB unavailable, read race, oversize)
    logs and degrades to "no artifact, just the normal tool round".
    """
    if fn_name not in ('write_file', 'edit_file', 'apply_diff', 'apply_diffs', 'insert_content', 'insert_contents'):
        return
    rel_path = (fn_args.get('path') or '').strip()
    if not rel_path:
        return

    # Feature-flag gate — read live from lib at call time so a hot
    # config reload disables / re-enables without a restart.
    try:
        import lib as _lib_mod
        if not getattr(_lib_mod, 'ARTIFACTS_ENABLED', True):
            return
    except Exception as e:
        logger.debug('[Artifacts] feature flag check failed (non-fatal): %s', e)

    try:
        from lib.artifacts import (
            ArtifactSizeError,
            create_artifact,
            detect_format,
            emit_artifact_event,
            is_renderable_path,
        )
    except Exception as e:  # pragma: no cover — defensive import guard
        logger.debug('[Artifacts] subsystem unavailable: %s', e)
        return

    if not is_renderable_path(rel_path):
        return

    fmt = detect_format(rel_path)
    if fmt is None:
        return

    if fmt == 'markdown':
        return

    try:
        from lib.project_mod.write_tools import _resolve_write_path
        target = _resolve_write_path(project_path, rel_path)
    except Exception as e:
        logger.debug('[Artifacts] cannot resolve write path %s: %s', rel_path, e)
        return

    try:
        from lib.artifacts.response_files import read_project_file
        from lib.project_mod.tool_admission import Cancellation
        # The write-path authority already validated this exact target. Reuse
        # the no-follow snapshot reader; its parent is a derived verified root.
        raw = read_project_file(target, [os.path.dirname(target)],
                                cancelled=Cancellation(task).is_set)
        content = raw.decode('utf-8', errors='replace')
        size = len(raw)
    except (OSError, ValueError, RuntimeError) as error:
        logger.warning('[Artifacts] read-back failed: %s', error)
        return

    conv_id = task.get('convId') or ''
    if not conv_id:
        logger.debug('[Artifacts] task without convId, skipping')
        return

    msg_id = task.get('_assistantMsgId') or task.get('msgId') or ''
    title = os.path.basename(rel_path) or rel_path
    src_ref = {'path': rel_path, 'tool': fn_name}

    try:
        artifact_meta = create_artifact(
            conv_id=conv_id,
            content=content,
            format=fmt,
            source='write_file',
            source_ref=src_ref,
            task_id=task.get('id', ''),
            msg_id=msg_id,
            title=title,
        )
    except ArtifactSizeError as e:
        logger.info('[Artifacts] write_file size cap rejection: %s', e)
        return
    except Exception as e:
        logger.warning('[Artifacts] create_artifact failed for %s: %s',
                       rel_path, e, exc_info=True)
        return

    try:
        emit_artifact_event(task, artifact_meta)
    except Exception as e:
        logger.warning('[Artifacts] emit_artifact_event failed for id=%s: %s',
                       artifact_meta.get('id', '?')[:8], e, exc_info=True)

    # Annotate the chat-side meta so the tool round can render the chip.
    meta['artifactId']     = artifact_meta['id']
    meta['artifactFormat'] = artifact_meta['format']
    meta['artifactTitle']  = artifact_meta['title']
    meta['artifactSize']   = artifact_meta['size_bytes']
    logger.debug(
        '[Artifacts] promoted write_file path=%s id=%s fmt=%s size=%d',
        rel_path, artifact_meta['id'][:8], artifact_meta['format'], size,
    )

"""In-app page preview for published PowerPoint attachments."""

from __future__ import annotations

import base64
import os
import tempfile

from lib.error_envelope._rust_bridge import call as _call, register_error_type

PPTX_MIME = 'application/vnd.openxmlformats-officedocument.presentationml.presentation'


class PreviewUnsupported(ValueError):
    """The attachment has no page preview (not a .pptx)."""


class PreviewRenderError(RuntimeError):
    """Rendering failed for an owned, supported attachment."""


class PreviewPageNotFound(LookupError):
    """The caller's page index names no page of the presentation."""


for _cls in (PreviewUnsupported, PreviewRenderError, PreviewPageNotFound):
    register_error_type(_cls.__name__, lambda _r, msg, c=_cls: c(msg))


def _owned_presentation(artifact_id, user_id):
    from lib.artifacts.response_files import load_file
    data, info = load_file(artifact_id, user_id=user_id)
    _call('art_preview_check_mime', {'mime': info.get('mime', '')})
    return data, info


def _with_file(data, fn):
    with tempfile.TemporaryDirectory(prefix='artifact-preview-') as work:
        path = os.path.join(work, 'deck.pptx')
        with open(path, 'wb') as handle:
            handle.write(data)
        return fn(path, work)


def preview_pages(artifact_id, *, user_id) -> dict:
    data, info = _owned_presentation(artifact_id, user_id)
    from lib.slides.api import pptx_geometry
    try:
        geometry = _with_file(data, lambda path, _work: pptx_geometry(path))
    except Exception as exc:
        raise PreviewRenderError('Presentation could not be read') from exc
    return _call('art_preview_pages_manifest', {'artifact_id': artifact_id, 'sha256': info['sha256'], 'geometry': geometry})


def preview_page(artifact_id, index, *, user_id) -> dict:
    data, _info = _owned_presentation(artifact_id, user_id)
    _call('art_preview_check_index', {'index': index}, sanitize=True)
    from lib.slides.api import pptx_geometry, render_pptx_page

    def render(path, work):
        geometry = pptx_geometry(path)
        _call('art_preview_check_index', {'index': index, 'page_count': geometry['pageCount']})
        png_path = os.path.join(work, 'page.png')
        page = render_pptx_page(path, index, png_path)
        with open(png_path, 'rb') as handle:
            return geometry, page, handle.read()

    try:
        geometry, page, png = _with_file(data, render)
    except PreviewPageNotFound:
        raise
    except Exception as exc:
        raise PreviewRenderError('Presentation page could not be rendered') from exc
    return _call('art_preview_page_payload', {
        'index': index, 'page_count': geometry['pageCount'], 'width': page['width'],
        'height': page['height'], 'png_b64': base64.b64encode(png).decode('ascii'), 'links': page['links'],
    })

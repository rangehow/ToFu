"""Upload keeps source bytes unless a downscale is actually required.

Owner report: screenshots looked soft in chat. The upload path re-encoded
every image above 1600 px even when its long side was already within the
2048 px cap, and converted opaque PNG screenshots to JPEG q90. These tests
pin the boundary: no downscale -> exact source bytes; downscale -> one
encode that preserves PNG losslessness and JPEG quantization.
"""

from __future__ import annotations

import base64
import io

import pytest
from werkzeug.datastructures import FileStorage

pytestmark = pytest.mark.unit

# Public boundary published by /api/server-config (routes/upload.py
# MAX_UPLOAD_LONG_SIDE_PX), not a new test-only threshold.
MAX_LONG_SIDE = 2048


def _encode(image, fmt, **kwargs):
    buf = io.BytesIO()
    image.save(buf, format=fmt, **kwargs)
    return buf.getvalue()


def _text_screenshot(width=1713, height=1419):
    Image = pytest.importorskip('PIL.Image')
    ImageDraw = pytest.importorskip('PIL.ImageDraw')
    image = Image.new('RGB', (width, height), 'white')
    draw = ImageDraw.Draw(image)
    for y in range(40, height, 36):
        draw.line([(32, y), (width - 32, y)], fill='black', width=2)
    return image


@pytest.mark.parametrize('fmt,extension', [('PNG', '.png'), ('JPEG', '.jpg')])
def test_image_within_long_side_cap_keeps_exact_source_bytes(fmt, extension):
    import routes.upload as upload

    raw = _encode(_text_screenshot(), fmt,
                  **({'quality': 90, 'progressive': True} if fmt == 'JPEG' else {}))
    out, out_extension, info = upload._shrink_upload_image(raw, fmt.lower())

    assert out is raw
    assert out_extension == extension
    assert info['shrunk'] is False
    assert info['reason'].startswith('within_max_dimension')


def test_route_persists_within_cap_jpeg_byte_identical(flask_client, monkeypatch, tmp_path):
    import routes.upload as upload

    monkeypatch.setattr(upload, 'UPLOAD_DIR', str(tmp_path))
    raw = _encode(_text_screenshot(), 'JPEG', quality=90, progressive=True)
    response = flask_client.post('/api/images/upload', json={
        'base64': base64.b64encode(raw).decode('ascii'),
        'mediaType': 'image/jpeg',
    })
    assert response.status_code == 200
    saved = (tmp_path / response.get_json()['filename']).read_bytes()
    assert saved == raw


def test_route_persists_within_cap_multipart_byte_identical(flask_client, monkeypatch, tmp_path):
    import routes.upload as upload

    monkeypatch.setattr(upload, 'UPLOAD_DIR', str(tmp_path))
    raw = _encode(_text_screenshot(), 'PNG')
    response = flask_client.post('/api/images/upload', form={}, files={'file': FileStorage(
        stream=io.BytesIO(raw), filename='screenshot.png', content_type='image/png')})
    assert response.status_code == 200
    saved = (tmp_path / response.get_json()['filename']).read_bytes()
    assert saved == raw


def test_oversized_png_screenshot_stays_lossless_png():
    import routes.upload as upload
    Image = pytest.importorskip('PIL.Image')

    raw = _encode(_text_screenshot(3000, 2000), 'PNG')
    out, extension, info = upload._shrink_upload_image(raw, 'png')

    assert out[:8] == b'\x89PNG\r\n\x1a\n'
    assert extension == '.png'
    assert info['shrunk'] is True and info['to_fmt'] == 'png'
    with Image.open(io.BytesIO(out)) as saved:
        assert saved.format == 'PNG'
        assert saved.size == (MAX_LONG_SIDE, 1365)


def test_oversized_jpeg_keeps_source_quantization_and_sampling():
    import routes.upload as upload
    Image = pytest.importorskip('PIL.Image')

    raw = _encode(Image.new('RGB', (3000, 2000), (210, 40, 60)), 'JPEG',
                  quality=95, subsampling=0, progressive=True)
    with Image.open(io.BytesIO(raw)) as source:
        source_qtables = source.quantization
        source_layer = source.layer

    out, extension, info = upload._shrink_upload_image(raw, 'jpeg')

    assert extension == '.jpg' and info['shrunk'] is True
    with Image.open(io.BytesIO(out)) as saved:
        assert saved.size == (MAX_LONG_SIDE, 1365)
        assert saved.quantization == source_qtables
        assert saved.layer == source_layer


def test_downscale_encodes_once_and_passthrough_encodes_zero(monkeypatch):
    import routes.upload as upload
    Image = pytest.importorskip('PIL.Image')

    small = _encode(_text_screenshot(), 'PNG')
    large = _encode(_text_screenshot(3000, 2000), 'PNG')

    calls = []
    original_save = Image.Image.save

    def counting_save(image, fp, *args, **kwargs):
        calls.append(kwargs.get('format') or (args[0] if args else None))
        return original_save(image, fp, *args, **kwargs)

    monkeypatch.setattr(Image.Image, 'save', counting_save)
    upload._shrink_upload_image(small, 'png')
    assert calls == []

    upload._shrink_upload_image(large, 'png')
    assert len(calls) == 1

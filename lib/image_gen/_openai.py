"""lib/image_gen/_openai.py — FRIDAY OpenAI-native image generate and edit."""

import time

from lib.http_transport.client import http_post
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._errors import _IMAGE_GEN_BASE_DEFAULT, _HttpError, _RateLimitError, _download_image

logger = get_logger(__name__)


def _generate_openai(
    prompt: str,
    model: str,
    api_key: str,
    aspect_ratio: str,
    resolution: str,
    timeout: int,
    friday_base: str = '',
    extra_headers: dict | None = None,
) -> dict:
    req = _tail_call('image_gen.build_openai_generate_request', {
        'prompt': prompt, 'model': model, 'api_key': api_key,
        'aspect_ratio': aspect_ratio, 'resolution': resolution,
        'friday_base': friday_base, 'default_base': _IMAGE_GEN_BASE_DEFAULT,
        'extra_headers': extra_headers,
    })
    t0 = time.time()
    resp = http_post(req['url'], headers=req['headers'], json=req['body'], timeout=timeout)
    elapsed = time.time() - t0
    if resp.status_code == 429:
        raise _RateLimitError(f'429 from OpenAI image API after {elapsed:.1f}s')
    if resp.status_code != 200:
        raise _HttpError(resp.status_code, resp.text[:300], elapsed)

    parsed = _tail_call('image_gen.parse_openai_response', {
        'data': resp.json(), 'is_edit': False,
    })
    if parsed['status'] in ('empty', 'no_image'):
        return {'ok': False, 'error': parsed['error']}
    image_b64 = parsed.get('image_b64', '')
    image_url = parsed.get('image_url', '')
    mime_type = parsed.get('mime_type', 'image/png')
    if parsed['status'] == 'need_download':
        image_b64, mime_type = _download_image(image_url)
    if image_b64:
        logger.info('[ImageGen] ✅ OpenAI generated image: model=%s %.1fs b64=%d chars',
                    model, elapsed, len(image_b64))
        return {
            'ok': True, 'image_b64': image_b64, 'image_url': image_url,
            'mime_type': mime_type, 'text': parsed.get('text', ''),
        }
    return {'ok': False, 'error': 'No image data in OpenAI response'}


def _edit_openai(
    prompt: str,
    model: str,
    api_key: str,
    aspect_ratio: str,
    resolution: str,
    timeout: int,
    source_images: list[dict],
    friday_base: str = '',
    extra_headers: dict | None = None,
) -> dict:
    req = _tail_call('image_gen.build_openai_edit_request', {
        'prompt': prompt, 'model': model, 'api_key': api_key,
        'aspect_ratio': aspect_ratio, 'resolution': resolution,
        'source_images': source_images or [],
        'friday_base': friday_base, 'default_base': _IMAGE_GEN_BASE_DEFAULT,
        'extra_headers': extra_headers,
    })
    if not req.get('ok'):
        return {'ok': False, 'error': req['error']}

    t0 = time.time()
    resp = http_post(req['url'], headers=req['headers'], json=req['body'], timeout=timeout)
    elapsed = time.time() - t0
    if resp.status_code == 429:
        raise _RateLimitError(f'429 from OpenAI image edit API after {elapsed:.1f}s')
    if resp.status_code != 200:
        raise _HttpError(resp.status_code, resp.text[:300], elapsed)

    parsed = _tail_call('image_gen.parse_openai_response', {
        'data': resp.json(), 'is_edit': True,
    })
    if parsed['status'] == 'empty':
        return {'ok': False, 'error': parsed['error']}
    image_b64 = parsed.get('image_b64', '')
    image_url = parsed.get('image_url', '')
    mime_type = parsed.get('mime_type', 'image/png')
    if parsed['status'] == 'need_download':
        image_b64, mime_type = _download_image(image_url)
    if image_b64:
        logger.info('[ImageGen] ✅ OpenAI edited image: model=%s %.1fs b64=%d chars n_src=%d',
                    model, elapsed, len(image_b64), req['n_src'])
        return {
            'ok': True, 'image_b64': image_b64, 'image_url': image_url,
            'mime_type': mime_type, 'text': parsed.get('text', ''),
        }
    return {'ok': False, 'error': 'No image data in OpenAI edit response'}

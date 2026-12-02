"""lib/image_gen/_chat.py — OpenAI-compatible chat-completions image generation."""

import time

from lib.http_transport.client import http_post
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._errors import _IMAGE_GEN_BASE_DEFAULT, _HttpError, _RateLimitError

logger = get_logger(__name__)


def _build_multiturn_contents(
    prompt: str,
    history: list[dict] | None = None,
    source_images: list[dict] | None = None,
) -> list:
    return _tail_call('image_gen.build_multiturn_contents', {
        'prompt': prompt, 'history': history, 'source_images': source_images,
    })


def _generate_chat_completions(
    prompt: str,
    model: str,
    api_key: str,
    aspect_ratio: str,
    resolution: str,
    timeout: int,
    history: list[dict] | None = None,
    source_images: list[dict] | None = None,
    api_base: str = '',
    extra_headers: dict | None = None,
) -> dict:
    req = _tail_call('image_gen.build_chat_request', {
        'prompt': prompt, 'model': model, 'api_key': api_key,
        'history': history, 'source_images': source_images,
        'api_base': api_base, 'default_base': _IMAGE_GEN_BASE_DEFAULT,
        'extra_headers': extra_headers,
    })
    t0 = time.time()
    resp = http_post(req['url'], headers=req['headers'], json=req['body'], timeout=timeout)
    elapsed = time.time() - t0
    if resp.status_code == 429:
        raise _RateLimitError(f'429 from chat completions after {elapsed:.1f}s')
    if resp.status_code != 200:
        raise _HttpError(resp.status_code, resp.text[:500], elapsed)

    parsed = _tail_call('image_gen.parse_chat_response', {'data': resp.json()})
    if parsed.get('ok'):
        logger.info('[ImageGen] ✅ Chat completions generated image: model=%s %.1fs b64=%d chars',
                    model, elapsed, len(parsed['image_b64']))
    else:
        logger.warning('[ImageGen] No image from chat completions model=%s: %s',
                       model, parsed.get('error', ''))
    return parsed

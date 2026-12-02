"""lib/image_gen/_gemini.py — FRIDAY Gemini async image API (submit + poll)."""

import time

from lib.http_transport.client import http_get, http_post
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._errors import _IMAGE_GEN_BASE_DEFAULT, _HttpError, _RateLimitError, _download_image
from ._slots import _POLL_INTERVAL, _POLL_MAX_WAIT

logger = get_logger(__name__)


def _generate_gemini(
    prompt: str,
    model: str,
    api_key: str,
    aspect_ratio: str,
    resolution: str,
    timeout: int,
    history: list[dict] | None = None,
    source_images: list[dict] | None = None,
    friday_base: str = '',
    extra_headers: dict | None = None,
) -> dict:
    req = _tail_call('image_gen.build_gemini_request', {
        'prompt': prompt, 'model': model, 'api_key': api_key,
        'aspect_ratio': aspect_ratio, 'resolution': resolution,
        'history': history, 'source_images': source_images,
        'friday_base': friday_base, 'default_base': _IMAGE_GEN_BASE_DEFAULT,
        'extra_headers': extra_headers,
    })
    t0 = time.time()
    resp = http_post(req['submit_url'], headers=req['headers'], json=req['body'], timeout=timeout)
    submit_elapsed = time.time() - t0
    if resp.status_code == 429:
        raise _RateLimitError(f'429 from Gemini submit after {submit_elapsed:.1f}s')
    if resp.status_code != 200:
        raise _HttpError(resp.status_code, resp.text[:300], submit_elapsed)

    submitted = _tail_call('image_gen.parse_gemini_submit', {
        'raw_text': resp.text, 'base': req['base'],
    })
    if not submitted.get('ok'):
        return {'ok': False, 'error': submitted['error']}
    task_id, poll_url = submitted['task_id'], submitted['poll_url']
    logger.info('[ImageGen] Gemini task submitted: task_id=%s model=%s (%.1fs)',
                task_id, model, submit_elapsed)

    poll_start = time.time()
    result_data = None
    fail_msg = None
    while time.time() - poll_start < _POLL_MAX_WAIT:
        time.sleep(_POLL_INTERVAL)
        try:
            poll_resp = http_get(poll_url, headers=req['headers'], timeout=30)
            if poll_resp.status_code != 200:
                logger.warning('[ImageGen] Poll HTTP %d for task=%s', poll_resp.status_code, task_id)
                continue
            polled = _tail_call('image_gen.parse_gemini_poll', {'poll_data': poll_resp.json()})
            if polled['state'] == 'done':
                result_data = polled['data']
                break
            if polled['state'] == 'failed':
                fail_msg = polled['fail_msg']
                logger.error('[ImageGen] Task %s failed (status=-1): %s', task_id, fail_msg)
                break
        except Exception as poll_e:
            logger.warning('[ImageGen] Poll error for task=%s: %s', task_id, poll_e)

    total_elapsed = time.time() - t0
    if result_data is None:
        return {'ok': False, 'error': fail_msg or f'Timed out after {_POLL_MAX_WAIT}s waiting for task {task_id}'}

    extracted = _tail_call('image_gen.extract_gemini_result', {'result_data': result_data})
    if extracted['status'] == 'error':
        logger.warning('[ImageGen] No image from task=%s model=%s: %s',
                       task_id, model, extracted['result']['error'])
        return extracted['result']

    image_b64 = extracted.get('image_b64', '')
    image_url = extracted.get('image_url', '')
    mime_type = extracted.get('mime_type', 'image/png')
    if extracted['status'] == 'need_download':
        image_b64, mime_type = _download_image(image_url, mime_type)
    if image_b64 or image_url:
        logger.info('[ImageGen] ✅ Gemini generated image: model=%s task=%s %.1fs b64=%d',
                    model, task_id, total_elapsed, len(image_b64 or ''))
        return {
            'ok': True, 'image_b64': image_b64 or '', 'image_url': image_url or '',
            'mime_type': mime_type, 'text': extracted.get('text', ''),
        }
    return {'ok': False, 'error': 'No image in response (unknown reason)', 'text': extracted.get('text', '')}

"""lib/production/t2v_media.py — text-to-video clip resolution (Rust-backed)."""

from __future__ import annotations

import os
import time

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['t2v_configured', 'resolve_t2v_clip', 'T2V_MAX_CLIP_BYTES']

T2V_MAX_CLIP_BYTES = 48 * 1024 * 1024
_MAX_TASK_RESPONSE_BYTES = 2 * 1024 * 1024


def t2v_configured() -> bool:
    return bool(os.environ.get('TOFU_T2V_BASE_URL')
                and os.environ.get('TOFU_T2V_API_KEY')
                and os.environ.get('TOFU_T2V_MODEL'))


def _decode_bounded(response) -> tuple[int, str]:
    raw = response.content or b''
    text = raw.decode('utf-8', 'replace') if len(raw) <= _MAX_TASK_RESPONSE_BYTES else ''
    return len(raw), text


def resolve_t2v_clip(query: str, *, kind: str = 'video', abort_check=None) -> dict:
    api_key = os.environ.get('TOFU_T2V_API_KEY') or ''
    env = {
        'TOFU_T2V_BASE_URL': os.environ.get('TOFU_T2V_BASE_URL'),
        'TOFU_T2V_API_KEY': bool(api_key),
        'TOFU_T2V_MODEL': os.environ.get('TOFU_T2V_MODEL'),
        **{k: os.environ.get(k) for k in (
            'TOFU_T2V_DURATION_S', 'TOFU_T2V_TIMEOUT_S', 'TOFU_T2V_POLL_S')},
    }
    cfg = _rust_call('production.t2v_media.prepare_request',
                     {'query': query, 'kind': kind, 'env': env}, sanitize=True)
    if not cfg['ok']:
        return cfg
    try:
        from lib.http_transport.client import http_get, http_post
        headers = {'Authorization': f'Bearer {api_key}', 'Content-Type': 'application/json'}
        submit = http_post(cfg['submit_url'], headers=headers, timeout=60, json=cfg['submit_body'])
        submit.raise_for_status()
        slen, stext = _decode_bounded(submit)
        sub = _rust_call('production.t2v_media.parse_submit',
                         {'raw_len': slen, 'raw_text': stext, 'base': cfg['base']})
        logger.info('[T2VMedia] clip task %s (%ds) for %.60s',
                    sub['task_id'], cfg['duration_s'], cfg['query'])

        deadline = time.monotonic() + cfg['timeout_s']
        video_url = ''
        while time.monotonic() < deadline:
            if abort_check is not None and abort_check():
                return {'ok': False, 'reason': 'aborted while polling'}
            time.sleep(cfg['poll_s'])
            poll = http_get(sub['poll_url'], headers=headers, timeout=30)
            poll.raise_for_status()
            plen, ptext = _decode_bounded(poll)
            st = _rust_call('production.t2v_media.parse_poll',
                            {'raw_len': plen, 'raw_text': ptext})
            if st['done']:
                video_url = st['video_url']
                break
        else:
            return {'ok': False, 'reason': f"t2v task did not finish in {int(cfg['timeout_s'])}s"}
        if not video_url:
            raise ValueError('t2v task finished without a video url')

        download = http_get(video_url, headers={}, timeout=120, stream=True)
        download.raise_for_status()
        data = download.content
        meta = _rust_call('production.t2v_media.validate_download', {
            'content_type': download.headers.get('content-type') or '',
            'byte_len': len(data), 'model': cfg['model'],
            'query': cfg['query'], 'duration_s': cfg['duration_s'],
        }, sanitize=True)
        logger.info('[T2VMedia] clip ready: %d bytes for %.60s', len(data), cfg['query'])
        meta['data'] = data
        return meta
    except Exception as exc:
        logger.warning('[T2VMedia] clip generation failed: %s', exc)
        return {'ok': False, 'reason': str(exc)[:300]}

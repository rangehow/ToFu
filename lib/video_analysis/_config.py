"""lib/video_analysis/_config.py — frame tunables and owned scratch lifecycle."""

from __future__ import annotations

import base64
import os
import shutil
import tempfile
import time

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

VIDEO_EXTS: frozenset[str] = frozenset({'.mp4', '.m4v', '.mov', '.webm', '.mkv', '.avi'})
AUDIO_EXTS: frozenset[str] = frozenset({
    '.mp3', '.m4a', '.aac', '.wav', '.ogg', '.oga', '.opus', '.flac', '.weba',
})
FRAME_LONG_SIDE_PX = 1568
FRAME_JPEG_Q = 4
RECORD_TTL_S = 7 * 86400
SCRATCH_RECLAIM_SCAN_CAP = 512


def sniff_video_container(head: bytes) -> str | None:
    return _rust_call('va_sniff_video_container', {'head_b64': base64.b64encode(head[:32]).decode('ascii')})


def sniff_audio_container(head: bytes) -> str | None:
    return _rust_call('va_sniff_audio_container', {'head_b64': base64.b64encode(head[:32]).decode('ascii')})


def video_analysis_enabled() -> bool:
    return bool(_rust_call('va_parse_bool_flag', {'raw': os.environ.get('TOFU_VIDEO_ANALYSIS', '1'), 'default': True}))


def video_scratch_ttl_s() -> float:
    res = _rust_call('va_parse_scratch_ttl', {'raw': os.environ.get('TOFU_VIDEO_SCRATCH_TTL_S', '')})
    if res['bad']:
        logger.debug('[Video] bad TOFU_VIDEO_SCRATCH_TTL_S; using default')
    return float(res['value'])


def mark_scratch_owner(path: str) -> None:
    from lib.process_owner import process_owner
    _rust_call('va_write_scratch_owner', {'path': path, 'owner': process_owner()})


def _scratch_owner_allows_reclaim(path: str) -> bool:
    from lib.process_owner import owner_state
    res = _rust_call('va_read_scratch_owner', {'path': path})
    return True if res['state'] == 'missing' else (res['state'] == 'present' and owner_state(res['owner']) == 'dead')


def reclaim_stale_scratch(path: str, *, now_s: float | None = None) -> int:
    from lib.process_owner import owner_state
    res = _rust_call('va_scan_stale_scratch', {
        'path': path, 'now_s': float(time.time() if now_s is None else now_s),
        'ttl_s': video_scratch_ttl_s(), 'scan_cap': SCRATCH_RECLAIM_SCAN_CAP,
    })
    if res['scan_error']:
        logger.warning('[Video] scratch reclaim scan failed: %s', res['scan_error'])
    for err in res['probe_errors']:
        logger.debug('[Video] stale scratch probe failed: %s', err)
    removed = int(res['removed'])
    for item in res['needs_owner_check']:
        if owner_state(item['owner']) == 'dead':
            shutil.rmtree(item['path'], ignore_errors=True)
            removed += 1
    if removed:
        logger.info('[Video] reclaimed %d stale scratch directories', removed)
    return removed


def frame_target_for_duration(duration_s: float, source_fps: float = 0.0) -> int:
    return int(_rust_call('va_frame_target_for_duration', {'duration_s': float(duration_s), 'source_fps': float(source_fps)}))


def scene_score_threshold() -> float:
    raw = os.environ.get('TOFU_VIDEO_SCENE_THRESHOLD', '')
    res = _rust_call('va_parse_scene_threshold', {'raw': raw})
    if res['bad']:
        logger.debug('[Video] bad TOFU_VIDEO_SCENE_THRESHOLD %r; using default', raw.strip())
    return float(res['value'])


def scratch_root() -> str:
    path = _rust_call('va_resolve_scratch_root', {'override': os.environ.get('TOFU_VIDEO_SCRATCH', ''), 'default_base': tempfile.gettempdir()})
    reclaim_stale_scratch(path)
    return path

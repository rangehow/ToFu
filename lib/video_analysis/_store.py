"""lib/video_analysis/_store.py — the video-processing registry."""

from __future__ import annotations

import os
import time

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.identity import require_user_id
from lib.json_store import read_json, update_json_atomic, write_json_atomic
from lib.log import get_logger
from lib.process_owner import owner_state, process_owner
from lib.runtime.runtime_paths import data_root
from lib.video_analysis._config import RECORD_TTL_S

logger = get_logger(__name__)
PHASES = ('probe', 'frames', 'storyboard', 'audio', 'done')


def _registry_path() -> str:
    return os.path.join(data_root(), 'video_analysis.json')


def _now() -> float:
    return time.time()


def create_record(video_id: str, *, name: str, size_bytes: int, user_id: int) -> dict:
    owner_user_id = require_user_id(user_id, context='video record')
    holder: dict = {}

    def _mutate(reg):
        plan = _rust_call('va_store_create_record_plan', {
            'registry': reg, 'video_id': video_id, 'name': name, 'size_bytes': size_bytes,
            'user_id': owner_user_id, 'now': _now(), 'ttl_s': RECORD_TTL_S, 'process_owner': process_owner(),
        }, sanitize=True)
        if plan['pruned']:
            logger.info('[VideoStore] pruned %d expired record(s)', plan['pruned'])
        holder['record'] = plan['record']
        return plan['registry']

    update_json_atomic(_registry_path(), _mutate, default={})
    logger.info('[VideoStore] created record %s (%s, %d bytes)', video_id, name, size_bytes)
    return holder['record']


def get_record(video_id: str, *, user_id: int) -> dict | None:
    owner_user_id = require_user_id(user_id, context='video record lookup')
    try:
        reg = read_json(_registry_path(), default={})
    except Exception as e:
        logger.warning('[VideoStore] read failed: %s', e)
        return None
    res = _rust_call('va_store_lookup_record', {'registry': reg, 'video_id': video_id, 'user_id': owner_user_id}, sanitize=True)
    rec = res['record']
    if rec is None:
        return None
    if res['check_owner'] and owner_state(res['process_owner']) == 'dead':
        logger.warning('[VideoStore] %s owner exited — settled as failed', video_id)
        fail_record(video_id, 'processing interrupted (server restarted)')
        return dict(rec, status='failed', error='processing interrupted (server restarted)')
    return rec


def _asset_owner_manifest_path(filename: str) -> str:
    from lib.video_analysis._pipeline import videos_dir
    return os.path.join(videos_dir(), f'{filename}.owner.json')


def register_video_asset(filename: str, *, video_id: str, user_id: int) -> None:
    owner_user_id = require_user_id(user_id, context='video asset')
    from lib.video_analysis._pipeline import videos_dir
    plan = _rust_call('va_store_build_asset_manifest', {
        'filename': filename, 'video_id': str(video_id), 'user_id': owner_user_id,
        'videos_dir': videos_dir(), 'now': _now(),
    })
    write_json_atomic(plan['path'], plan['manifest'])


def resolve_owned_video_asset(filename: str, *, user_id: int) -> str:
    owner_user_id = require_user_id(user_id, context='video asset lookup')
    from lib.video_analysis._pipeline import videos_dir
    return _rust_call('va_store_resolve_owned_asset', {'filename': filename, 'user_id': owner_user_id, 'videos_dir': videos_dir()})


def update_record(video_id: str, **fields) -> None:
    try:
        update_json_atomic(
            _registry_path(),
            lambda reg: _rust_call('va_store_merge_record', {'registry': reg, 'video_id': video_id, 'fields': fields, 'now': _now()}, sanitize=True),
            default={},
        )
    except Exception as e:
        logger.error('[VideoStore] update %s failed: %s', video_id, e, exc_info=True)


def set_phase(video_id: str, phase: str) -> None:
    update_record(video_id, phase=phase)


def fail_record(video_id: str, error: str) -> None:
    logger.warning('[VideoStore] %s failed: %s', video_id, error)
    update_record(video_id, status='failed', error=error)


def complete_record(video_id: str, **payload) -> None:
    update_record(video_id, status='ready', phase='done', **payload)

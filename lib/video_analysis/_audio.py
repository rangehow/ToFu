"""lib/video_analysis/_audio.py — audio track → transcript via the STT chain."""

from __future__ import annotations

import subprocess

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment

logger = get_logger(__name__)


def _res(outcome: str, **kwargs) -> dict:
    return _rust_call('va_audio_build_result', {'outcome': outcome, **kwargs})


def _extract_audio(video_path: str, scratch_dir: str, duration_s: float) -> tuple[bytes, str] | None:
    from lib.motion_video._env import ensure_ffmpeg
    ffmpeg = ensure_ffmpeg(install=True)
    if not ffmpeg:
        logger.warning('[VideoAudio] ffmpeg unavailable — cannot extract audio')
        return None
    plan = _rust_call('va_audio_extract_plan', {'ffmpeg': ffmpeg, 'video_path': video_path, 'scratch_dir': scratch_dir, 'duration_s': float(duration_s)})
    for attempt in plan['attempts']:
        ext, out = attempt['ext'], attempt['out']
        try:
            proc = subprocess.run(work_process_argv(attempt['cmd']), capture_output=True, text=True, timeout=plan['timeout'], env=inherited_child_environment())
        except Exception as e:
            logger.warning('[VideoAudio] audio extract (%s) error: %s', ext, e)
            continue
        if proc.returncode != 0:
            logger.warning('[VideoAudio] audio extract (%s) rc=%s: %.300s', ext, proc.returncode, proc.stderr or '')
            continue
        try:
            with open(out, 'rb') as f:
                data = f.read()
        except Exception as e:
            logger.warning('[VideoAudio] audio read failed (%s): %s', out, e)
            continue
        if data:
            logger.info('[VideoAudio] extracted %d bytes (%s, mono 16kHz)', len(data), ext)
            return data, ext
    return None


def transcribe_track(video_path: str, scratch_dir: str, duration_s: float, *,
                     owner_user_id: int | None = None, tenant_id: str | None = None) -> dict:
    from lib import transcription as stt
    owner_kw = {} if owner_user_id is None else {'owner_user_id': owner_user_id, 'tenant_id': tenant_id}
    try:
        available = stt.transcription_available(**owner_kw)
    except Exception as e:
        logger.warning('[VideoAudio] transcription availability check failed: %s', e)
        from lib.model_routing import ModelRoutingError
        return _res('avail_error', reason=str(e) if isinstance(e, ModelRoutingError) else type(e).__name__)
    if not available:
        logger.info('[VideoAudio] no transcription slot configured — skipping')
        return _res('not_available')
    extracted = _extract_audio(video_path, scratch_dir, duration_s)
    if not extracted:
        return _res('extract_failed')
    audio_bytes, ext = extracted
    try:
        result = stt.transcribe(audio_bytes, f'track.{ext}', None, **owner_kw)
    except stt.TranscriptionError as e:
        logger.warning('[VideoAudio] transcription failed: %s (status=%s)', e.detail, e.status)
        return _res('stt_error', status_code=e.status, detail=e.detail)
    except Exception as e:
        logger.error('[VideoAudio] transcription unexpected error: %s', e, exc_info=True)
        return _res('unexpected')
    logger.info('[VideoAudio] transcript: %d chars via %s', len(result.text), result.model)
    return _res('ok', text=result.text, model=result.model)

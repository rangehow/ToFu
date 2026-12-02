"""lib/video_analysis/_pipeline.py — upload-time video processing orchestrator."""

from __future__ import annotations

from collections.abc import Callable
import os
import shutil
import threading

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.runtime.runtime_paths import uploads_root
from lib.video_analysis import _store
from lib.video_analysis._audio import transcribe_track
from lib.video_analysis._frames import extract_frames

logger = get_logger(__name__)


class ProcessingReservation:
    """One upload/analysis ownership token, transferable once to its worker."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._route_owns_work = True

    def release(self) -> None:
        with self._lock:
            self._route_owns_work = False

    def handoff(self) -> Callable[[], None]:
        with self._lock:
            if not self._route_owns_work:
                raise RuntimeError('video processing reservation is not active')
            self._route_owns_work = False
        return lambda: None


def reserve_processing_slot() -> ProcessingReservation:
    return ProcessingReservation()


def videos_dir() -> str:
    return _rust_call('va_videos_dir', {'uploads_root': uploads_root()})


def start_processing(video_id: str, scratch_path: str, original_name: str, *,
                     user_id: int, reservation: ProcessingReservation | None = None) -> bool:
    release_slot = (reservation or reserve_processing_slot()).handoff()
    try:
        threading.Thread(
            target=_process_guarded, args=(video_id, scratch_path, original_name, user_id, release_slot),
            name=f'video-analysis-{video_id[-8:]}', daemon=True,
        ).start()
    except BaseException:
        release_slot()
        raise
    logger.info('[VideoPipeline] %s started for %s', video_id, original_name)
    return True


def _process_guarded(video_id: str, scratch_path: str, original_name: str, user_id: int,
                     release_slot: Callable[[], None] | None = None) -> None:
    try:
        _process(video_id, scratch_path, original_name, user_id=user_id)
    except Exception as e:
        logger.error('[VideoPipeline] %s crashed: %s', video_id, e, exc_info=True)
        try:
            from lib.media_attachments import mark_failed
            mark_failed(video_id, f'internal error: {e}', user_id=user_id)
        except Exception as metadata_error:
            logger.warning('[VideoPipeline] durable failure update failed: %s', metadata_error)
        _store.fail_record(video_id, f'internal error: {e}')
    finally:
        scratch_dir = os.path.dirname(scratch_path)
        try:
            shutil.rmtree(scratch_dir, ignore_errors=True)
        except Exception as e:
            logger.warning('[VideoPipeline] scratch cleanup failed (%s): %s', scratch_dir, e)
        if release_slot is not None:
            release_slot()


def _process(video_id: str, scratch_path: str, original_name: str, *, user_id: int) -> None:
    from lib.media_attachments import complete_video, mark_failed, set_phase
    from lib.motion_video._gates import probe_video

    def phase(value: str) -> None:
        _store.set_phase(video_id, value)
        set_phase(video_id, value, user_id=user_id)

    def fail(message: str) -> None:
        mark_failed(video_id, message, user_id=user_id)
        _store.fail_record(video_id, message)

    phase('probe')
    probe = probe_video(scratch_path)
    vp = _rust_call('va_pipeline_validate_probe', {'probe': probe}, sanitize=True)
    if not vp['ok']:
        fail(vp['error'])
        return
    duration_s, scratch_dir = float(vp['duration_s']), os.path.dirname(scratch_path)
    phase('frames')
    frames = extract_frames(scratch_path, duration_s, scratch_dir, source_fps=float(vp['source_fps']))
    if not frames:
        fail('frame extraction produced no frames')
        return
    _store.update_record(video_id, frame_count=len(frames))
    phase('storyboard')
    from lib.video_analysis._caption import storyboard_for_frames
    sb = storyboard_for_frames(frames, name=original_name, duration_s=duration_s, owner_user_id=user_id)
    phase('audio')
    tr = transcribe_track(scratch_path, scratch_dir, duration_s, owner_user_id=user_id) if vp['has_audio'] else {'text': '', 'status': 'no_audio', 'model': ''}
    attachment = complete_video(
        video_id, frames=frames, transcript=tr['text'], transcript_status=tr['status'],
        transcript_model=tr['model'], storyboard=sb['text'], storyboard_status=sb['status'],
        storyboard_model=sb['model'], probe={**probe, 'filename': original_name}, user_id=user_id,
    )
    if attachment is None:
        fail('attachment disappeared during processing')
        return
    proj = _rust_call('va_pipeline_project_completion', {'attachment': attachment}, sanitize=True)
    _store.complete_record(video_id, attachment=attachment, **proj['record_projection'])
    logger.info('[VideoPipeline] %s ready: %.1fs %sx%s, %d frames (~%dB each), transcript=%s(%d chars)',
                video_id, duration_s, probe.get('width'), probe.get('height'),
                len(frames), int(proj['avg_frame_bytes']), tr['status'], len(tr['text']))

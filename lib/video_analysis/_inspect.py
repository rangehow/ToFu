"""lib/video_analysis/_inspect.py — on-demand, read-only video/audio inspection."""

from __future__ import annotations

import mimetypes
import os
import shutil

from lib.error_envelope._rust_bridge import call as _rust_call, register_error_type, sanitize_json
from lib.log import get_logger

logger = get_logger(__name__)


class VideoInspectError(Exception):
    """A typed inspection failure with a stable code and a recovery action."""

    def __init__(self, code: str, message: str, next_action: str, *, retryable: bool = False) -> None:
        super().__init__(message)
        self.code, self.message, self.next_action, self.retryable = code, message, next_action, retryable


register_error_type(
    'VideoInspectError',
    lambda resp, msg: VideoInspectError(
        str(resp.get('code') or 'video_inspect_error'), msg,
        str(resp.get('next_action') or ''), retryable=bool(resp.get('retryable', False)),
    ),
)


def _win_arg(value):
    return None if value is None else {'v': sanitize_json(value, nonjson_as_null=False), 'repr': repr(value)}


def inspect_video_file(path: str, *, start=None, end=None, owner_user_id: int | None = None,
                       model: str = '', source_name: str = '') -> dict | str:
    import lib.video_analysis as va
    from lib.process_owner import process_owner
    from lib.video_analysis._frames import _ffmpeg, _run, _thin_frames

    pre = _rust_call('va_inspect_preflight', {
        'enabled': va.video_analysis_enabled(), 'path': path, 'source_name': source_name,
        'start': _win_arg(start), 'end': _win_arg(end),
    })
    name, ffmpeg = pre['name'], _ffmpeg()
    staged = _rust_call('va_inspect_stage', {
        'ffmpeg': ffmpeg, 'path': path, 'name': name, 'ext': pre['ext'],
        'scratch_root': va.scratch_root() if ffmpeg else '',
        'owner': process_owner() if ffmpeg else None,
    })
    scratch_dir, local_copy = staged['scratch_dir'], staged['local_copy']
    try:
        from lib.motion_video._gates import probe_video
        probe = probe_video(local_copy, allow_audio_only=True)
        plan = _rust_call('va_inspect_plan_window', {
            'name': name, 'probe': probe, 'start_s': pre['start_s'], 'end_s': pre['end_s'],
            'ffmpeg': ffmpeg, 'local_copy': local_copy, 'scratch_dir': scratch_dir,
            'guessed_mime': mimetypes.guess_type(name)[0] or '',
        }, sanitize=True)
        decode_path = local_copy
        if plan['cut']:
            try:
                _run(plan['cut']['cmd'], timeout=plan['cut']['timeout'], what='window cut')
            except RuntimeError as error:
                raise VideoInspectError('video_unreadable', f'The requested window could not be decoded: {error}', plan['cut']['next_action']) from error
            decode_path = plan['cut']['segment']
        budget = None
        if model and not plan['audio_only']:
            from lib.model_info import video_frame_budget
            budget = video_frame_budget(model)
        chosen: list[dict] = []
        extracted_count = 0
        if not plan['audio_only'] and budget != 0:
            frames_dir = os.path.join(scratch_dir, 'frames')
            os.makedirs(frames_dir)
            frames: list[dict] = []
            try:
                frames = va.extract_frames(decode_path, plan['window_duration'], frames_dir, source_fps=float(plan['source_fps']))
            except RuntimeError as error:
                _rust_call('va_inspect_check_frames', {'name': name, 'error': str(error), 'frame_count': 0})
            _rust_call('va_inspect_check_frames', {'name': name, 'error': None, 'frame_count': len(frames)})
            extracted_count, chosen = len(frames), frames
            if model:
                avg = int(_rust_call('va_storyboard_avg_bytes', {'frames': frames}, sanitize=True))
                from lib.model_info import video_frame_budget
                chosen = _thin_frames(frames, video_frame_budget(model, avg_frame_bytes=avg))
        track = va.transcribe_track(decode_path, scratch_dir, plan['window_duration'], owner_user_id=owner_user_id) if plan['has_audio'] else None
        rendered = _rust_call('va_inspect_render_result', {
            'name': name, 'header_lines': plan['header_lines'], 'audio_only': plan['audio_only'],
            'model': model, 'budget': budget, 'chosen': chosen, 'extracted_count': extracted_count,
            'duration': plan['duration'], 'width': plan['width'], 'height': plan['height'],
            'window_start': plan['window_start'], 'window_end': plan['window_end'],
            'has_audio': plan['has_audio'], 'track': track,
        }, sanitize=True)
        if not rendered['is_batch']:
            return rendered['text']
        result = rendered['payload']
        result['__batch_images__'] = dict(enumerate(rendered['images_list']))
        logger.info('[VideoInspect] %s: %.1fs %sx%s window=%.2f-%.2f frames=%d/%d transcript=%s',
                    name, plan['duration'], plan['width'], plan['height'], plan['window_start'],
                    plan['window_end'], len(chosen), extracted_count, rendered['transcript_status'])
        return result
    finally:
        shutil.rmtree(scratch_dir, ignore_errors=True)

"""lib/video_analysis/_frames.py — video → timestamped JPEG frames."""

from __future__ import annotations

import os
import subprocess

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment
from lib.video_analysis._config import FRAME_LONG_SIDE_PX, frame_target_for_duration, scene_score_threshold

logger = get_logger(__name__)
_SCALE_FILTER = f'scale=min({FRAME_LONG_SIDE_PX}\\,iw):min({FRAME_LONG_SIDE_PX}\\,ih):force_original_aspect_ratio=decrease:force_divisible_by=2'


def _ffmpeg() -> str:
    from lib.motion_video._env import ensure_ffmpeg
    return ensure_ffmpeg(install=True)


def _run(cmd: list[str], timeout: float, what: str) -> subprocess.CompletedProcess:
    logger.debug('[VideoFrames] %s: %s', what, ' '.join(cmd[:6]) + ' …')
    try:
        proc = subprocess.run(work_process_argv(cmd), capture_output=True, text=True,
                              timeout=timeout, env=inherited_child_environment())
    except subprocess.TimeoutExpired as e:
        raise RuntimeError(f'{what} timed out after {timeout:.0f}s') from e
    if proc.returncode != 0:
        raise RuntimeError(f'{what} failed rc={proc.returncode}: {(proc.stderr or "")[:400]}')
    return proc


def _scene_cut_times(ffmpeg: str, video_path: str, duration_s: float) -> list[float]:
    thr = scene_score_threshold()
    if thr <= 0:
        return []
    plan = _rust_call('va_build_scene_scan_cmd', {'ffmpeg': ffmpeg, 'video_path': video_path, 'duration_s': float(duration_s), 'threshold': thr})
    try:
        proc = _run(plan['cmd'], timeout=plan['timeout'], what='scene scan')
    except RuntimeError as e:
        logger.warning('[VideoFrames] scene scan failed, uniform-only: %s', e)
        return []
    times = _rust_call('va_parse_scene_cuts', {'stderr': proc.stderr or ''})
    logger.info('[VideoFrames] scene scan: %d cut(s) (thr=%.2f)', len(times), thr)
    return times


def _extract_uniform(ffmpeg: str, video_path: str, duration_s: float, count: int, out_dir: str) -> list[dict]:
    plan = _rust_call('va_build_uniform_extract_cmd', {'ffmpeg': ffmpeg, 'video_path': video_path, 'duration_s': float(duration_s), 'count': int(count), 'out_dir': out_dir})
    _run(plan['cmd'], timeout=plan['timeout'], what='uniform extraction')
    return _rust_call('va_collect_uniform_frames', {'out_dir': out_dir, 'duration_s': float(duration_s)})


def _extract_single(ffmpeg: str, video_path: str, t: float, out_dir: str, tag: str) -> dict | None:
    plan = _rust_call('va_build_single_frame_cmd', {'ffmpeg': ffmpeg, 'video_path': video_path, 't': float(t), 'out_dir': out_dir, 'tag': tag})
    try:
        _run(plan['cmd'], timeout=plan['timeout'], what=plan['what'])
    except RuntimeError as e:
        logger.warning('[VideoFrames] scene frame @%.1fs skipped: %s', t, e)
        return None
    return {'path': plan['out_path'], 't': plan['t_rounded']} if os.path.isfile(plan['out_path']) else None


def _fmt_video_ts(seconds: float) -> str:
    return _rust_call('va_fmt_video_ts', {'seconds': float(seconds)})


def _thin_frames(frames: list, n: int) -> list:
    plan = _rust_call('va_thin_indices', {'total': len(frames), 'limit': int(n)})
    return frames if plan['passthrough'] else [frames[i] for i in plan['indices']]


def _merge_scene_extras(uniform_ts: list[float], cut_times: list[float]) -> list[float]:
    return _rust_call('va_merge_scene_extras', {'uniform_ts': [float(x) for x in uniform_ts], 'cut_times': [float(x) for x in cut_times]})


def extract_frames(video_path: str, duration_s: float, scratch_dir: str, *, source_fps: float = 0.0) -> list[dict]:
    uniform_count = frame_target_for_duration(duration_s, source_fps)
    ffmpeg = _ffmpeg()
    if not ffmpeg:
        raise RuntimeError('ffmpeg unavailable (imageio-ffmpeg install failed)')
    frames = _extract_uniform(ffmpeg, video_path, duration_s, uniform_count, scratch_dir)
    logger.info('[VideoFrames] uniform layer: %d/%d frames (duration=%.1fs)', len(frames), uniform_count, duration_s)
    if scene_score_threshold() > 0:
        picked = _merge_scene_extras([f['t'] for f in frames], _scene_cut_times(ffmpeg, video_path, duration_s))
        for i, t in enumerate(picked):
            one = _extract_single(ffmpeg, video_path, t, scratch_dir, f'{i:03d}')
            if one is None:
                raise RuntimeError(f'Scene evidence extraction failed at {t:.2f}s')
            frames.append(one)
        if picked:
            logger.info('[VideoFrames] scene layer: +%d frame(s)', len(picked))
    frames.sort(key=lambda f: f['t'])
    return frames


def persist_frames(frames: list[dict], images_dir: str) -> list[dict]:
    res = _rust_call('va_persist_frames', {'frames': frames, 'images_dir': images_dir})
    for warn in res['warnings']:
        logger.warning('[VideoFrames] frame read failed (%s): %s', warn['path'], warn['error'])
    for err in res['errors']:
        logger.error('[VideoFrames] frame persist failed (%s): %s', err['dest'], err['error'])
    out = res['persisted']
    logger.info('[VideoFrames] persisted %d/%d frames to %s', len(out), len(frames), images_dir)
    return out

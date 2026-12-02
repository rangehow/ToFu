"""lib/motion_video/_gates.py — Zero-LLM validation gates (Rust-backed; thin ffprobe/ffmpeg I/O)."""

from __future__ import annotations

import os
import subprocess

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['check_storyboard', 'check_composition_html', 'probe_video',
           'verify_spec', 'check_scene_budget', 'check_text_fidelity',
           'visible_text', 'NARRATION_CHARS_PER_SECOND']

NARRATION_CHARS_PER_SECOND = 4.2


def check_scene_budget(scenes, *, width: int = 1080, height: int = 1440,
                       max_scene_s: float = 15.0,
                       chars_per_second: float = NARRATION_CHARS_PER_SECOND,
                       narration: bool = True) -> list[str]:
    """Reject storyboards whose text does not fit its frame or its time."""
    return list(_rust_call('motion_gates_check_scene_budget', {
        'scenes': scenes,
        'width': int(width),
        'height': int(height),
        'max_scene_s': float(max_scene_s),
        'chars_per_second': float(chars_per_second),
        'narration': bool(narration),
    }))


def _num(v) -> float | None:
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def check_storyboard(scenes, span: tuple[float, float],
                     tol: float = 0.1) -> list[str]:
    """Validate a scenes.json list against the SRT span."""
    span_start, span_end = span
    return list(_rust_call('motion_gates_check_storyboard', {
        'scenes': scenes,
        'span': [float(span_start), float(span_end)],
        'tol': float(tol),
    }))


def check_composition_html(html: str) -> list[str]:
    """Statically validate one HyperFrames composition HTML string."""
    return list(_rust_call('motion_gates_check_composition_html', {'html': html or ''}))


def visible_text(html: str) -> list[str]:
    """The text strings a VIEWER would read, in document order."""
    return list(_rust_call('motion_gates_visible_text', {'html': html or ''}))


def check_text_fidelity(html: str, scene: dict) -> list[str]:
    """Reject a composition whose on-frame text CORRUPTS its source beat."""
    return list(_rust_call('motion_gates_check_text_fidelity', {
        'html': html or '',
        'scene': scene if isinstance(scene, dict) else {},
    }))


def _probe_with_ffprobe(ffprobe: str, path: str, *,
                        allow_audio_only: bool = False) -> dict | None:
    try:
        out = subprocess.run(
            [ffprobe, '-v', 'error',
             '-show_entries',
             'stream=codec_type,codec_name,width,height,r_frame_rate,duration'
             ':stream_disposition=attached_pic:format=duration',
             '-of', 'json', path],
            capture_output=True, text=True, timeout=60)
    except Exception as e:
        logger.warning('[MotionVideo] ffprobe failed for %s: %s', path, e)
        return None
    if out.returncode != 0:
        logger.warning('[MotionVideo] ffprobe rc=%s for %s: %.300s',
                       out.returncode, path, out.stderr)
        return None
    return _rust_call('motion_gates_parse_ffprobe_json', {
        'stdout': out.stdout or '',
        'allow_audio_only': bool(allow_audio_only),
    })


def _probe_with_ffmpeg(ffmpeg: str, path: str, *,
                       allow_audio_only: bool = False) -> dict | None:
    """Fallback probe parsing ``ffmpeg -i`` stderr (ffprobe absent)."""
    try:
        out = subprocess.run([ffmpeg, '-hide_banner', '-i', path],
                             capture_output=True, text=True, timeout=60)
    except Exception as e:
        logger.warning('[MotionVideo] ffmpeg -i failed for %s: %s', path, e)
        return None
    return _rust_call('motion_gates_parse_ffmpeg_probe_output', {
        'blob': (out.stderr or '') + (out.stdout or ''),
        'allow_audio_only': bool(allow_audio_only),
    })


def probe_video(path: str, *, ffprobe: str = '', ffmpeg: str = '',
                allow_audio_only: bool = False) -> dict | None:
    """Probe a media file -> ``{codec,width,height,fps,duration,has_audio}``."""
    if not os.path.isfile(path):
        logger.warning('[MotionVideo] probe_video: not a file: %s', path)
        return None
    if not ffprobe or not ffmpeg:
        from lib.motion_video._env import ffmpeg_bin, ffprobe_bin
        ffprobe = ffprobe or ffprobe_bin()
        ffmpeg = ffmpeg or ffmpeg_bin()
    if ffprobe:
        info = _probe_with_ffprobe(ffprobe, path, allow_audio_only=allow_audio_only)
        if info is not None:
            return info
    if ffmpeg:
        return _probe_with_ffmpeg(ffmpeg, path, allow_audio_only=allow_audio_only)
    logger.warning('[MotionVideo] probe_video: neither ffprobe nor ffmpeg available')
    return None


def verify_spec(probe: dict, *, width: int, height: int, fps: float,
                duration: float, tol: float = 0.15,
                require_silent: bool = True) -> list[str]:
    """Verify a :func:`probe_video` result against the expected scene spec."""
    return list(_rust_call('motion_gates_verify_spec', {
        'probe': probe if isinstance(probe, dict) else {},
        'width': int(width),
        'height': int(height),
        'fps': float(fps),
        'duration': float(duration),
        'tol': float(tol),
        'require_silent': bool(require_silent),
    }))

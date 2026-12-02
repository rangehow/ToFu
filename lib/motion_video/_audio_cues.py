"""Licensed, deterministic BGM/SFX timeline and FFmpeg mix contract (Rust-backed)."""

from __future__ import annotations

import json
import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'AUDIO_CONTRACT_VERSION', 'normalise_audio_plan', 'load_audio_plan',
    'audio_plan_errors', 'mix_audio_timeline', 'audio_plan_summary',
    'audio_plan_template', 'write_audio_attribution',
]

AUDIO_CONTRACT_VERSION = 'motion-audio-v1'


def _beat_grid(raw) -> dict:
    return dict(_rust_call('motion_audio_cues_beat_grid', {'raw': raw}))


def _beat_alignment(beat: dict, scenes: list[dict], *, mode: str,
                    fps: float = 30.0) -> dict:
    return dict(_rust_call('motion_audio_cues_beat_alignment', {
        'beat': beat if isinstance(beat, dict) else {},
        'scenes': list(scenes or []),
        'mode': str(mode or 'audit'),
        'fps': float(fps),
    }))


def normalise_audio_plan(plan: dict, scenes: list[dict], *, base_dir: str,
                         stage_dir: str, program_duration: float) -> dict:
    """Validate, resolve and stage one audio plan."""
    return dict(_rust_call('motion_audio_cues_normalise_plan', {
        'plan': plan,
        'scenes': list(scenes or []),
        'base_dir': str(base_dir or ''),
        'stage_dir': str(stage_dir or ''),
        'program_duration': float(program_duration),
    }))


def load_audio_plan(task: dict, scenes: list[dict], workdir: str,
                    program_duration: float) -> dict | None:
    """Load inline/path input and stage a normalized plan into the job."""
    inline = task.get('audio_plan')
    plan_path = str(task.get('audio_plan_path') or '').strip()
    if not inline and not plan_path:
        return None
    if plan_path:
        with open(plan_path, encoding='utf-8') as handle:
            raw = json.load(handle)
        base_dir = os.path.dirname(os.path.abspath(plan_path))
    else:
        raw = inline
        base_dir = str(task.get('audio_base_dir') or '').strip()
        if not base_dir:
            scenes_path = str(task.get('scenes_path') or '').strip()
            base_dir = (os.path.dirname(os.path.abspath(scenes_path))
                        if scenes_path else workdir)
    return normalise_audio_plan(
        raw, scenes, base_dir=base_dir,
        stage_dir=os.path.join(workdir, 'audio', 'assets'),
        program_duration=program_duration)


def audio_plan_errors(plan: dict | None) -> list[str]:
    return list(_rust_call('motion_audio_cues_plan_errors', {'plan': plan}))


def audio_plan_summary(plan: dict | None) -> dict:
    return dict(_rust_call('motion_audio_cues_plan_summary', {'plan': plan}))


def audio_plan_template() -> dict:
    """Return a copyable public example without pretending assets exist."""
    return dict(_rust_call('motion_audio_cues_plan_template', {}))


def write_audio_attribution(plan: dict, path: str) -> str:
    """Write the human-deliverable license/source manifest."""
    from lib.json_store import write_text_atomic

    text = str(_rust_call('motion_audio_cues_format_attribution', {
        'plan': plan if isinstance(plan, dict) else {},
    }))
    write_text_atomic(path, text)
    return path


def _mix_args(ffmpeg: str, video_path: str, narration_path: str,
              plan: dict, output: str) -> tuple[list[str], str]:
    """Build the deterministic filter graph; split for contract tests."""
    res = _rust_call('motion_audio_cues_mix_args', {
        'ffmpeg': str(ffmpeg or ''),
        'video_path': str(video_path or ''),
        'narration_path': str(narration_path or ''),
        'plan': plan if isinstance(plan, dict) else {},
        'output': str(output or ''),
    })
    return list(res['args']), str(res['filter_complex'])


def mix_audio_timeline(video_path: str, narration_path: str, plan: dict,
                       output: str, *, timeout: int = 900,
                       abort_event=None) -> dict:
    """Mix narration/BGM/SFX against program time and mux atomically."""
    from lib.motion_video._env import ffmpeg_bin
    from lib.motion_video._gates import probe_video
    from lib.motion_video._render import _run_cli

    if not os.path.isfile(video_path):
        return {'ok': False, 'category': 'io',
                'detail': f'missing video file: {video_path}'}
    if narration_path and not os.path.isfile(narration_path):
        return {'ok': False, 'category': 'io',
                'detail': f'missing narration file: {narration_path}'}
    errors = audio_plan_errors(plan)
    if errors:
        return {'ok': False, 'category': 'contract',
                'detail': ' | '.join(errors)}
    ffmpeg = ffmpeg_bin()
    if not ffmpeg:
        return {'ok': False, 'category': 'env_missing',
                'detail': 'ffmpeg not found (run motion_video_env_check)'}
    from lib.json_store import temporary_output_path
    with temporary_output_path(output, suffix='.tmp.mp4') as tmp_out:
        try:
            args, _graph = _mix_args(
                ffmpeg, video_path, narration_path, plan, tmp_out)
        except ValueError as exc:
            logger.debug('[MotionVideo] invalid audio mix contract: %s', exc)
            return {'ok': False, 'category': 'contract', 'detail': str(exc)}
        res = _run_cli(args,
                       cwd=os.path.dirname(os.path.abspath(output)) or '.',
                       timeout=timeout, abort_event=abort_event)
        if res['category'] or res['rc'] != 0:
            return {'ok': False, 'category': res['category'] or 'unknown',
                    'detail': res['err'][-1500:]}
        if not os.path.isfile(tmp_out) or os.path.getsize(tmp_out) == 0:
            return {'ok': False, 'category': 'io',
                    'detail': 'ffmpeg produced no mixed output'}
        probe = probe_video(tmp_out)
        if not probe or not probe.get('has_audio'):
            return {'ok': False, 'category': 'io',
                    'detail': 'mixed output has no audio track'}
        drift = abs(float(probe.get('duration') or 0)
                    - float(plan['program_duration_s']))
        if drift > 0.5:
            return {'ok': False, 'category': 'io',
                    'detail': f'mixed duration drifted {drift:.3f}s'}
        os.replace(tmp_out, output)
    return {
        'ok': True, 'output': output,
        'duration': round(float(probe.get('duration') or 0), 3),
        'elapsed': round(res['elapsed'], 2),
        'audio': audio_plan_summary(plan),
    }

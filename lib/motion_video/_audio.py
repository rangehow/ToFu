"""lib/motion_video/_audio.py — TTS narration + audio/video mux (Rust-backed contracts/chunking/planning; thin TTS/FFmpeg I/O)."""

from __future__ import annotations

import hashlib
import math
import os
import threading

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['NarrationAborted', 'synthesize_scene_narrations',
           'concat_narrations', 'mux_audio_video']

_DEFAULT_TAIL_PAD = 0.35
_SCENE_PAUSE_MS = 0
_CHUNK_PAUSE_MS = 150
_CHUNK_RETRIES = 2
_MAX_NARRATION_SCENES = 16
_MAX_NARRATION_CHUNKS = 64
_MAX_SCENE_DURATION_S = 60.0
_MAX_SCENE_AUDIO_BYTES = 32 * 1024 * 1024
_MAX_NARRATION_DISK_BYTES = 192 * 1024 * 1024
_MAX_SCENE_ID_CHARS = 128
_NARRATION_MANIFEST_VERSION = 2


class NarrationAborted(Exception):
    """Raised when the task's abort_event fires mid-synthesis."""


class _NarrationBudgetExceeded(Exception):
    """Raised when provider output exceeds a declared narration boundary."""


def _json_safe_num(val):
    if isinstance(val, float) and not math.isfinite(val):
        return str(val)
    return val


def _manifest_request_contract(*, voice, speed, alignment: str,
                               tail_pad: float) -> dict:
    """Canonical inputs that decide whether persisted narration is reusable."""
    return dict(_rust_call('motion_audio_manifest_request_contract', {
        'voice': voice,
        'speed': _json_safe_num(speed),
        'alignment': str(alignment),
        'tail_pad': _json_safe_num(tail_pad),
    }))


def _scene_text_sha256(text) -> str:
    """Hash the exact normalised text sent to TTS (never persist the text)."""
    return str(_rust_call('motion_audio_scene_text_sha256', {
        'text': '' if text is None else str(text),
    }))


def _chunk_text(text: str, max_chars: int) -> list[str]:
    """Split narration text on sentence boundaries, <= ``max_chars`` per chunk."""
    return list(_rust_call('motion_audio_chunk_text', {
        'text': str(text or ''),
        'max_chars': int(max_chars),
    }))


def _atomic_write(path: str, data: bytes) -> None:
    from lib.json_store import write_bytes_atomic
    write_bytes_atomic(path, data)


def _synth_chunk_with_retry(chunk: str, *, voice, fmt, speed,
                            abort_event=None, synthesize_fn=None) -> bytes:
    import lib.tts as _tts
    synthesize_fn = synthesize_fn or _tts.synthesize
    last: Exception | None = None
    for attempt in range(1, _CHUNK_RETRIES + 1):
        if abort_event is not None and abort_event.is_set():
            raise NarrationAborted('aborted before TTS chunk attempt')
        try:
            res = synthesize_fn(chunk, voice=voice, fmt=fmt, speed=speed)
            return res.audio_bytes
        except Exception as e:
            if abort_event is not None and abort_event.is_set():
                raise NarrationAborted(
                    'aborted during TTS chunk attempt') from e
            last = e
            logger.warning('[MotionVideo] TTS chunk attempt %d/%d failed: %s',
                           attempt, _CHUNK_RETRIES, e)
    raise last if last else RuntimeError('TTS chunk failed')


def synthesize_scene_narrations(
        scenes: list[dict], out_dir: str, *, voice: str | None = None,
        speed: float | None = None, alignment: str = 'loose',
        tail_pad: float = _DEFAULT_TAIL_PAD, abort_event=None,
        on_scene_done=None, max_workers: int | None = None,
        owner_user_id: int | None = None,
        tenant_id: str | None = None,
        _synthesize_fn=None) -> dict:
    """Synthesize per-scene narration WAVs + the alignment manifest."""
    import lib.tts as _tts

    if alignment not in ('loose', 'strict'):
        return {'ok': False, 'degraded': False,
                'detail': f'invalid alignment {alignment!r} (loose|strict)'}
    if not scenes:
        return {'ok': False, 'degraded': False, 'detail': 'no scenes'}
    if len(scenes) > _MAX_NARRATION_SCENES:
        return {'ok': False, 'degraded': False,
                'detail': f'{len(scenes)} narration scenes exceed the '
                          f'{_MAX_NARRATION_SCENES}-scene limit'}
    try:
        request_contract = _manifest_request_contract(
            voice=voice, speed=speed, alignment=alignment,
            tail_pad=tail_pad)
    except ValueError as exc:
        return {'ok': False, 'degraded': False, 'detail': str(exc)}
    speed = request_contract['speed']
    tail_pad = request_contract['tail_pad']

    if owner_user_id is None and not _tts.tts_available():
        logger.warning('[MotionVideo] no TTS slot configured — narration degraded')
        return {'ok': False, 'degraded': True,
                'detail': 'no tts-capable slot configured (Settings → providers); '
                          'delivering the silent video path instead'}

    if abort_event is not None and abort_event.is_set():
        first_id = str((scenes[0] if isinstance(scenes[0], dict) else {}).get('id', '?'))
        raise NarrationAborted('aborted before scene ' + first_id)

    os.makedirs(out_dir, exist_ok=True)
    max_chars = _tts.max_input_chars()

    safe_scenes = []
    for sc in scenes:
        if isinstance(sc, dict):
            cleaned = dict(sc)
            for k in ('start', 'end'):
                if k in cleaned:
                    cleaned[k] = _json_safe_num(cleaned[k])
            safe_scenes.append(cleaned)
        else:
            safe_scenes.append({})

    plan_res = _rust_call('motion_audio_plan_scenes', {
        'scenes': safe_scenes,
        'max_chars': int(max_chars),
    })
    if not plan_res.get('ok'):
        return {
            'ok': False,
            'degraded': bool(plan_res.get('degraded', False)),
            'detail': str(plan_res.get('detail') or 'narration plan failed'),
        }

    results: list[dict] = list(plan_res.get('entries') or [])
    silent_entries: list[tuple[int, dict]] = []
    for idx in plan_res.get('silent_indexes') or []:
        entry = results[int(idx)]
        logger.info('[MotionVideo] scene %s has no text — silence only', entry['scene_id'])
        silent_entries.append((int(idx), entry))
    voiced_plans = [
        (int(vp['scene_index']), str(vp['scene_id']), float(vp['srt_dur']),
         results[int(vp['scene_index'])], list(vp['chunks']))
        for vp in (plan_res.get('voiced_plans') or [])
    ]
    completed_count = 0

    def _scene_settled(scene_id: str) -> None:
        nonlocal completed_count
        completed_count += 1
        if on_scene_done is None:
            return
        try:
            on_scene_done(completed_count, len(scenes), scene_id)
        except Exception as e:
            logger.debug('[MotionVideo] on_scene_done sink failed: %s', e)

    if max_workers is None:
        from runtime_guards import resolve_resource_budget
        idle_reuse_hint = resolve_resource_budget(
            'TOFU_PRODUCTION_TTS_FANOUT', maximum=8)
    else:
        try:
            requested_workers = int(max_workers)
        except (TypeError, ValueError, OverflowError) as exc:
            raise ValueError('max_workers must be a positive integer') from exc
        if requested_workers < 1:
            raise ValueError('max_workers must be a positive integer')
        idle_reuse_hint = min(8, requested_workers)

    if owner_user_id is not None:
        try:
            with _tts.synthesis_session(owner_user_id, tenant_id) as session:
                return synthesize_scene_narrations(
                    scenes,
                    out_dir,
                    voice=voice,
                    speed=speed,
                    alignment=alignment,
                    tail_pad=tail_pad,
                    abort_event=abort_event,
                    on_scene_done=on_scene_done,
                    max_workers=idle_reuse_hint,
                    _synthesize_fn=session.synthesize,
                )
        except _tts.TTSError as exc:
            if exc.status != 503:
                raise
            logger.warning('[MotionVideo] owner has no TTS route — narration '
                           'degraded: %s', exc.detail)
            return {
                'ok': False,
                'degraded': True,
                'detail': 'no owner-authorized tts route configured; '
                          'delivering the silent video path instead',
            }

    artifact_lock = threading.Lock()
    written_paths: set[str] = set()
    reserved_audio_bytes = 0

    def _reserve_audio_bytes(size: int) -> None:
        nonlocal reserved_audio_bytes
        with artifact_lock:
            projected = reserved_audio_bytes + size
            if projected > _MAX_NARRATION_DISK_BYTES:
                raise _NarrationBudgetExceeded(
                    f'narration WAVs retain {projected} bytes; limit is '
                    f'{_MAX_NARRATION_DISK_BYTES}')
            reserved_audio_bytes = projected

    def _record_written(path: str) -> None:
        with artifact_lock:
            written_paths.add(path)

    def _remove_written() -> None:
        with artifact_lock:
            paths = tuple(written_paths)
            written_paths.clear()
        for path in paths:
            try:
                os.unlink(path)
            except FileNotFoundError:
                continue
            except OSError as exc:
                logger.debug('[MotionVideo] narration cleanup failed for %s: %s',
                             path, exc)

    def _render_voiced_scene(plan):
        scene_index, scene_id, srt_dur, entry, chunks = plan
        parts: list[bytes] = []
        retained_bytes = 0
        for chunk_index, chunk in enumerate(chunks):
            if abort_event is not None and abort_event.is_set():
                raise NarrationAborted(f'aborted in scene {scene_id} '
                                       f'chunk {chunk_index + 1}/{len(chunks)}')
            synthesize_kwargs = {
                'voice': voice,
                'fmt': 'wav',
                'speed': speed,
                'abort_event': abort_event,
            }
            if _synthesize_fn is not None:
                synthesize_kwargs['synthesize_fn'] = _synthesize_fn
            blob = _synth_chunk_with_retry(chunk, **synthesize_kwargs)
            retained_bytes += len(blob)
            if retained_bytes > _MAX_SCENE_AUDIO_BYTES:
                raise _NarrationBudgetExceeded(
                    f'scene {scene_id} retains {retained_bytes} audio bytes; '
                    f'limit is {_MAX_SCENE_AUDIO_BYTES}')
            parts.append(blob)
        wav = parts[0] if len(parts) == 1 else _tts.concat_wavs(
            parts, pause_ms=[_CHUNK_PAUSE_MS] * len(parts))
        audio_dur = _tts.wav_duration(wav)
        entry['audio_duration'] = round(audio_dur, 3)
        ch, sw, rate, _frames = _tts.wav_params(wav)
        params = (ch, sw, rate)

        if alignment == 'loose':
            target = max(srt_dur, audio_dur + tail_pad)
        else:
            target = srt_dur
            if audio_dur > srt_dur:
                entry['overflow'] = round(audio_dur - srt_dur, 3)
                logger.warning('[MotionVideo] scene %s narration overflows '
                               'SRT span by %.2fs (strict mode)', scene_id,
                               entry['overflow'])
        if target > _MAX_SCENE_DURATION_S:
            raise _NarrationBudgetExceeded(
                f'scene {scene_id} target {target:.3f}s exceeds '
                f'{_MAX_SCENE_DURATION_S:.0f}s')
        if audio_dur < target:
            wav = _tts.concat_wavs(
                [wav, _tts.silence_wav_bytes(target - audio_dur,
                                             channels=ch, sampwidth=sw,
                                             framerate=rate)],
                pause_ms=[0, 0])
        if len(wav) > _MAX_SCENE_AUDIO_BYTES:
            raise _NarrationBudgetExceeded(
                f'scene {scene_id} WAV is {len(wav)} bytes; limit is '
                f'{_MAX_SCENE_AUDIO_BYTES}')
        entry['target_duration'] = round(target, 3)
        wav_path = os.path.join(out_dir, f'{scene_id}.wav')
        _reserve_audio_bytes(len(wav))
        _atomic_write(wav_path, wav)
        _record_written(wav_path)
        entry['wav'] = wav_path
        entry['wav_bytes'] = len(wav)
        entry['wav_sha256'] = hashlib.sha256(wav).hexdigest()
        logger.info('[MotionVideo] scene %s narration: %.2fs audio → target %.2fs',
                    scene_id, audio_dur, entry['target_duration'])
        return scene_index, entry, params

    rendered = {}
    try:
        from lib.production.concurrency import owned_results
        failure = None

        def stopped():
            return failure is not None or bool(abort_event is not None and abort_event.is_set())

        with owned_results(voiced_plans, _render_voiced_scene, name='motion-narration-tts',
                           idle_reuse_hint=idle_reuse_hint, should_stop=stopped) as outcomes:
            for plan, future in outcomes:
                try:
                    outcome = future.result()
                except Exception as exc:
                    logger.debug('[MotionAudio] scene future failed index=%d: %s',
                                 plan[0], type(exc).__name__)
                    failure = failure or exc
                else:
                    rendered[outcome[0]] = outcome
                    _scene_settled(outcome[1]['scene_id'])
            if abort_event is not None and abort_event.is_set():
                failure = NarrationAborted('aborted during narration batch')
        if failure is not None:
            raise failure
    except _NarrationBudgetExceeded as exc:
        _remove_written()
        return {'ok': False, 'degraded': True, 'detail': str(exc)}
    except BaseException:
        _remove_written()
        raise

    ordered_voiced = [rendered[index] for index in sorted(rendered)]
    ref_params = ordered_voiced[0][2] if ordered_voiced else None
    if ref_params is not None:
        mismatches = [entry['scene_id'] for _index, entry, params
                      in ordered_voiced if params != ref_params]
        if mismatches:
            _remove_written()
            return {'ok': False, 'degraded': True,
                    'detail': 'TTS WAV parameter mismatch in scene(s): '
                              + ', '.join(mismatches)}

    for _scene_index, entry in silent_entries:
        dur = entry['target_duration']
        if dur <= 0:
            _scene_settled(entry['scene_id'])
            continue
        kwargs = (dict(zip(('channels', 'sampwidth', 'framerate'), ref_params))
                  if ref_params else {})
        wav_path = os.path.join(out_dir, f"{entry['scene_id']}.wav")
        try:
            wav = _tts.silence_wav_bytes(dur, **kwargs)
            if len(wav) > _MAX_SCENE_AUDIO_BYTES:
                raise _NarrationBudgetExceeded(
                    'silent narration WAV exceeds the bounded scene audio '
                    'budget')
            _reserve_audio_bytes(len(wav))
            _atomic_write(wav_path, wav)
            _record_written(wav_path)
        except _NarrationBudgetExceeded as exc:
            _remove_written()
            return {'ok': False, 'degraded': True, 'detail': str(exc)}
        except BaseException:
            _remove_written()
            raise
        entry['wav'] = wav_path
        entry['wav_bytes'] = len(wav)
        entry['wav_sha256'] = hashlib.sha256(wav).hexdigest()
        entry['audio_duration'] = round(dur, 3)
        _scene_settled(entry['scene_id'])

    overflow_total = round(sum(e['overflow'] for e in results), 3)
    return {'ok': True, 'degraded': False,
            'manifest_version': _NARRATION_MANIFEST_VERSION,
            'request': request_contract, 'alignment': alignment,
            'overflow_total': overflow_total, 'scenes': results}


def concat_narrations(wavs: list[str], out_path: str, *,
                      pause_ms: int = _SCENE_PAUSE_MS) -> dict:
    """Concatenate scene narration WAVs into one program-aligned track."""
    import lib.tts as _tts

    if not wavs:
        return {'ok': False, 'detail': 'no narration wavs'}
    parts: list[bytes] = []
    for p in wavs:
        try:
            with open(p, 'rb') as f:
                parts.append(f.read())
        except OSError as e:
            logger.debug('concat narrations: unreadable (%s)', e)
            return {'ok': False, 'detail': f'cannot read {p}: {e}'}
    merged = parts[0] if len(parts) == 1 else _tts.concat_wavs(
        parts, pause_ms=[pause_ms] * len(parts))
    _atomic_write(out_path, merged)
    duration = _tts.wav_duration(merged)
    logger.info('[MotionVideo] narration track: %s (%.2fs, %d scene(s))',
                out_path, duration, len(parts))
    return {'ok': True, 'output': out_path, 'duration': round(duration, 3)}


def mux_audio_video(video_path: str, audio_path: str, output: str, *,
                    loudnorm: bool = True, timeout: int = 900,
                    abort_event=None) -> dict:
    """Mux the silent final MP4 with the narration track -> deliverable MP4."""
    from lib.motion_video._env import ffmpeg_bin
    from lib.motion_video._gates import probe_video
    from lib.motion_video._render import _run_cli

    for p, label in ((video_path, 'video'), (audio_path, 'audio')):
        if not os.path.isfile(p):
            return {'ok': False, 'category': 'io',
                    'detail': f'missing {label} file: {p}'}
    ffmpeg = ffmpeg_bin()
    if not ffmpeg:
        return {'ok': False, 'category': 'env_missing',
                'detail': 'ffmpeg not found (run motion_video_env_check)'}

    from lib.json_store import temporary_output_path
    with temporary_output_path(output, suffix='.tmp.mp4') as tmp_out:
        args = [ffmpeg, '-y', '-i', video_path, '-i', audio_path,
                '-map', '0:v:0', '-map', '1:a:0', '-c:v', 'copy']
        if loudnorm:
            args += ['-af', 'loudnorm=I=-16:TP=-1.5:LRA=11']
        args += ['-c:a', 'aac', '-b:a', '128k', '-movflags', '+faststart',
                 tmp_out]
        logger.info('[MotionVideo] mux %s + %s → %s (loudnorm=%s)',
                    video_path, audio_path, output, loudnorm)
        res = _run_cli(args,
                       cwd=os.path.dirname(os.path.abspath(output)) or '.',
                       timeout=timeout, abort_event=abort_event)
        if res['category'] or res['rc'] != 0:
            return {'ok': False, 'category': res['category'] or 'unknown',
                    'detail': res['err'][-1500:]}
        if not os.path.isfile(tmp_out) or os.path.getsize(tmp_out) == 0:
            return {'ok': False, 'category': 'io',
                    'detail': 'ffmpeg produced no output'}

        v_probe = probe_video(video_path)
        f_probe = probe_video(tmp_out)
        if f_probe is None:
            return {'ok': False, 'category': 'io',
                    'detail': 'post-mux probe failed'}
        if not f_probe.get('has_audio'):
            return {'ok': False, 'category': 'io',
                    'detail': 'muxed MP4 has no audio track'}
        if v_probe:
            dv = abs(float(f_probe.get('duration') or 0)
                     - float(v_probe.get('duration') or 0))
            if dv > 0.5:
                return {'ok': False, 'category': 'io',
                        'detail': f'muxed duration drifted {dv:.3f}s from the video'}
        os.replace(tmp_out, output)
    logger.info('[MotionVideo] mux done: %s', output)
    return {'ok': True, 'output': output,
            'duration': round(float(f_probe.get('duration') or 0), 3),
            'elapsed': round(res['elapsed'], 2)}

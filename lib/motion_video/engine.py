"""Motion-video job lifecycle, reusable scene helpers and revision workers (Rust-backed pure helpers)."""

from __future__ import annotations

import hashlib
import json
import os
import re
import time

from lib.agent_core.events import Phase, build_phase
from lib.log import get_logger
from lib.production.heartbeat import heartbeat
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['run_motion_task', 'run_scene_regen_task', 'run_scene_edit_task',
           'run_scene_narration_edit_task', 'run_scene_revert_task',
           'run_scene_asset_swap_task', 'run_subtitle_style_task',
           'resolve_revision_parent',
           'spawn_scene_revision',
           'write_job_manifest', 'resume_interrupted_jobs']


def _emit(task: dict, event: dict) -> None:
    from lib.motion_video.runtime import _append_motion_event
    _append_motion_event(task, event)


def _plan_phases(task: dict) -> list:
    """The projected phase list for this job (P-UX2 stepper vocabulary)."""
    slim = {
        'topic': task.get('topic'),
        'scenes_path': task.get('scenes_path'),
        'srt_path': task.get('srt_path'),
        'narration': bool(task.get('narration')),
        'burn_in': bool(task.get('burn_in')),
        'audio_plan': bool(task.get('audio_plan')),
        'audio_plan_path': task.get('audio_plan_path'),
    }
    return list(_rust_call('motion_engine_plan_phases', {'task': slim}))


def _phase_started(task: dict, phases: list, phase: str) -> None:
    try:
        idx = phases.index(phase) + 1
    except ValueError as _e:
        logger.debug('phase started: unparseable (%s)', _e)
        idx = 0
    _emit(task, {'type': 'phase_started', 'phase': phase,
                 'phase_index': idx, 'phase_total': len(phases),
                 'phases': list(phases), 'started_at': time.time()})


def _aborted(task: dict) -> bool:
    ev = task.get('abort_event')
    return bool(ev is not None and ev.is_set())


def _write(path: str, text: str) -> None:
    from lib.json_store import write_text_atomic
    write_text_atomic(path, text)


def _scene_gate_findings(mv, scene_dir: str, scene_id: str, *,
                         abort_event=None, scene: dict | None = None,
                         html: str = '',
                         fill: dict | None = None) -> list[str]:
    """Run the REAL HyperFrames gates on one composed scene dir."""
    fidelity: list[str] = []
    if html and scene is not None:
        try:
            fidelity = list(mv.check_text_fidelity(html, scene))
        except Exception as e:
            logger.warning('[MotionVideo] scene %s fidelity gate crashed: %s',
                           scene_id, e, exc_info=True)
        if fidelity:
            logger.warning('[MotionVideo] scene %s text fidelity: %.300s',
                           scene_id, ' | '.join(fidelity))
    if html:
        try:
            from lib.motion_video._fill import findings_for_fill
            fidelity += list(findings_for_fill(fill))
        except Exception as e:
            logger.warning('[MotionVideo] scene %s fill gate crashed: %s',
                           scene_id, e, exc_info=True)
    try:
        res = mv.check_project(scene_dir, abort_event=abort_event)
    except Exception as e:
        logger.warning('[MotionVideo] scene %s gate crashed: %s', scene_id, e,
                       exc_info=True)
        return fidelity
    if res.get('ok'):
        return fidelity
    if mv.is_infra_category(res.get('category')):
        logger.info('[MotionVideo] scene %s real gates skipped (%s)',
                    scene_id, res.get('category'))
        return fidelity
    findings = fidelity + [str(e) for e in res.get('errors', [])]
    logger.warning('[MotionVideo] scene %s failed %d real-gate check(s): %.400s',
                   scene_id, len(findings), ' | '.join(findings))
    return findings


def _render_one(mv, scene_dir: str, mp4_path: str, *, quality: str,
                width: int, height: int, fps: int, expect_dur: float,
                abort_event) -> dict:
    """Render + probe-verify one scene. Returns a per-scene result dict."""
    res = mv.render_project(scene_dir, mp4_path, quality=quality,
                            abort_event=abort_event)
    if not res.get('ok'):
        return {'ok': False, 'category': res.get('category', 'unknown'),
                'detail': res.get('detail', '')}
    probe = mv.probe_video(mp4_path)
    errors = mv.verify_spec(probe, width=width, height=height, fps=fps,
                            duration=expect_dur)
    if errors:
        return {'ok': False, 'category': 'io',
                'detail': 'spec mismatch: ' + '; '.join(errors)}
    return {'ok': True, 'elapsed': res.get('elapsed')}


_MANIFEST_FIELDS = (
    'task_id', 'user_id', 'source_kind', 'created_at',
    'srt_path', 'scenes_path', 'workdir', 'voice', 'speed',
    'alignment', 'narration', 'quality', 'parallel', 'width', 'height',
    'burn_in', 'burn_in_fontsdir', 'topic', 'lang', 'max_scenes', 'paper_hash',
    'scene_author', 'author_token_budget', 'creative_mode', 'director',
    'review_storyboard',
    'audio_plan', 'audio_plan_path', 'audio_base_dir',
    'model', 'qa_model',
    'artifact_quality', 'authored_scenes', 'total_scenes',
    'scene_quality', 'quality_summary',
)


def write_job_manifest(task: dict, *, kind: str, state: str) -> None:
    """Persist the job's params + lifecycle state to ``<workdir>/job.json``."""
    from lib.production.jobs import write_manifest
    owner_user_id = int(task.get('_userId') or task.get('user_id') or 0)
    if owner_user_id < 1:
        raise ValueError('motion manifest requires an explicit owner user_id')
    manifest_task = dict(task)
    manifest_task['user_id'] = owner_user_id
    manifest_task['source_kind'] = kind
    write_manifest(task.get('workdir') or '', manifest_task,
                   fields=_MANIFEST_FIELDS,
                   kind=kind, state=state, log_label='MotionVideo')


def _subtitle_style_overrides(workdir: str) -> dict | None:
    """User-pinned subtitle style for this job (``subtitle_style.json``)."""
    from lib.json_store import read_json
    record = read_json(os.path.join(workdir, 'subtitle_style.json'),
                       default=None)
    return record.get('overrides') if isinstance(record, dict) else None


def _drop_page_cache(workdir: str) -> None:
    """fadvise-DONTNEED this job's media outputs (scene mp4s, finals, wavs)."""
    try:
        import glob as _glob
        from lib.cgroup_guard import drop_files_cache
        paths = []
        for pat in ('*.mp4', 'scenes/*/*.mp4', 'audio/*.wav', '*.srt'):
            paths.extend(_glob.glob(os.path.join(workdir, pat)))
        stats = drop_files_cache(paths, min_bytes=1 << 20)
        if stats['files']:
            logger.info('[MotionVideo] page-cache relief for %s: %d files/%.1fMB',
                        workdir, stats['files'], stats['bytes'] / 1e6)
    except Exception as e:
        logger.debug('[MotionVideo] page-cache relief failed for %s: %s',
                     workdir, e)


def _reusable_manifest(audio_dir: str, scenes: list, *, voice=None, speed=None,
                       alignment: str = 'loose', tail_pad: float | None = None
                       ) -> dict | None:
    """Return a persisted narration manifest iff it still matches the scenes."""
    from lib.json_store import read_json

    m = read_json(os.path.join(audio_dir, 'manifest.json'), default=None)
    if not isinstance(m, dict) or not isinstance(scenes, list):
        return None
    if any(not isinstance(scene, dict) for scene in scenes):
        return None
    import math
    if isinstance(speed, float) and not math.isfinite(speed):
        return None
    if isinstance(tail_pad, float) and not math.isfinite(tail_pad):
        return None
    return _rust_call('motion_engine_verify_reusable_manifest', {
        'audio_dir': str(audio_dir or ''),
        'manifest': m,
        'scenes': scenes,
        'voice': voice,
        'speed': speed,
        'alignment': str(alignment),
        'tail_pad': float(tail_pad) if tail_pad is not None else None,
    })


def _composition_contract_findings(html: str, scene_dir: str) -> list[str]:
    """Contract violations that make an on-disk composition STALE."""
    findings: list[str] = []
    try:
        from lib.motion_video._fonts import cjk_fallback_findings
        findings += list(cjk_fallback_findings(html, scene_dir))
    except Exception as e:
        logger.warning('[MotionVideo] contract check (fonts) crashed: %s', e,
                       exc_info=True)
    return findings


def _existing_composition(index_path: str, duration: float,
                          scene: dict | None = None, *,
                          width: int = 1080, height: int = 1440,
                          scene_index: int = 1, total_scenes: int = 1,
                          theme=None) -> str | None:
    """Return an on-disk composition iff it matches this scene's duration."""
    if not os.path.isfile(index_path):
        return None
    try:
        with open(index_path, encoding='utf-8') as f:
            html = f.read()
    except OSError as e:
        logger.debug('[MotionVideo] cannot read %s: %s', index_path, e)
        return None
    from lib.motion_video._template import matches_template
    if matches_template(html, scene or {}, width=width, height=height,
                        duration=duration, scene_index=scene_index,
                        total_scenes=total_scenes, theme=theme):
        logger.info('[MotionVideo] %s holds a degraded fallback card — '
                    're-authoring instead of adopting it', index_path)
        return None
    if not _rust_call('motion_scene_author_check_draft_duration', {
        'html': html,
        'duration': float(duration),
    }):
        return None
    stale = _composition_contract_findings(html, os.path.dirname(index_path))
    if stale:
        logger.info('[MotionVideo] %s predates the current quality contract '
                    '(%s) — re-authoring instead of adopting it',
                    index_path, stale[0][:120])
        return None
    return html


def _scene_already_rendered(mv, mp4_path: str, *, width: int, height: int,
                            fps: int, expect_dur: float) -> bool:
    """True when a scene's mp4 already exists on disk and passes verify_spec."""
    if not os.path.isfile(mp4_path) or os.path.getsize(mp4_path) == 0:
        return False
    try:
        probe = mv.probe_video(mp4_path)
        return not mv.verify_spec(probe, width=width, height=height, fps=fps,
                                  duration=expect_dur)
    except Exception as e:
        logger.debug('[MotionVideo] resume probe of %s failed: %s', mp4_path, e)
        return False


def _commit_scene_html(index_path: str, html: str, scene: dict,
                       scene_dir: str, *, width: int, height: int,
                       duration: float, scene_index: int,
                       total_scenes: int, theme=None) -> str:
    """Write ``html`` to ``index_path`` unless doing so would LOSE quality."""
    from lib.motion_video._quality import is_regression, scene_grade
    from lib.motion_video._template import matches_template

    new_mode = ('template' if matches_template(
        html, scene, width=width, height=height, duration=duration,
        scene_index=scene_index, total_scenes=total_scenes,
        theme=theme) else 'authored')
    new_grade = scene_grade(html, scene_dir, mode=new_mode)

    old_html = ''
    if os.path.isfile(index_path):
        try:
            with open(index_path, encoding='utf-8') as f:
                old_html = f.read()
        except OSError as e:
            logger.debug('[MotionVideo] cannot read %s for grading: %s',
                         index_path, e)
    if old_html:
        fresh = bool(_rust_call('motion_scene_author_check_draft_duration', {
            'html': old_html,
            'duration': float(duration),
        }))
        if fresh:
            old_mode = ('template' if matches_template(
                old_html, scene, width=width, height=height,
                duration=duration, scene_index=scene_index,
                total_scenes=total_scenes, theme=theme) else 'authored')
            old_grade = scene_grade(old_html, scene_dir, mode=old_mode)
            if is_regression(old_grade, new_grade):
                logger.warning(
                    '[MotionVideo] %s REFUSING to overwrite a %s composition '
                    'with a %s one — keeping the known-good file and saving '
                    'the new attempt as a draft',
                    scene.get('id'), old_grade, new_grade)
                try:
                    from lib.motion_video._scene_author import save_draft
                    save_draft(scene_dir, html)
                except Exception as e:
                    logger.warning('[MotionVideo] could not keep the rejected '
                                   'composition as a draft: %s', e)
                return old_html
    _write(index_path, html)
    return html


_MOTION_VISUAL_QA_CACHE_NAME = '.tofu-motion-visual-qa.json'
_MOTION_VISUAL_QA_CACHE_VERSION = 'motion-scene-visual-qa-v1'
_MAX_MOTION_VISUAL_QA_CACHE_BYTES = 64 * 1024
_MAX_MOTION_VISUAL_QA_FINDINGS = 32


def _visual_qa_round(task: dict, sc: dict, scene_dir: str,
                     index_path: str, html: str, *, width: int, height: int,
                     duration: float, scene_index: int, total_scenes: int,
                     theme=None, author_prompt_context_provider=None) -> str:
    """One screenshot -> VLM-checklist -> author-repair round for a scene."""
    try:
        from lib.motion_video._template import matches_template
        if matches_template(html, sc, width=width, height=height,
                            duration=duration, scene_index=scene_index,
                            total_scenes=total_scenes, theme=theme):
            return html
        import lib.design_sys.visual_qa as vqa
        avail = task.get('_visual_qa_available')
        if avail is None:
            avail = vqa.visual_qa_available()
            task['_visual_qa_available'] = avail
            if not avail[0]:
                logger.info('[MotionVideo] visual QA skipped for the whole '
                            'film: %s', avail[1])
        if not avail[0]:
            return html
        from lib.motion_video._scene_author import author_scene, save_draft
        shot_dir = os.path.join(scene_dir, '.tofu-draft')
        os.makedirs(shot_dir, exist_ok=True)
        shot = os.path.join(shot_dir, 'qa-frame.png')
        from lib.design_sys.temporal_qa import (
            DEFAULT_PROGRESS_POINTS,
            screenshot_timeline_contact_sheet,
        )
        progresses = sc.get('qa_progresses') or DEFAULT_PROGRESS_POINTS
        screenshot_timeline_contact_sheet(
            scene_dir, shot, width=width, height=height,
            progresses=progresses, duration_s=duration,
            abort_check=lambda: _aborted(task))
        qa_labels = ' / '.join(
            f'{float(point) * duration:.2f}s' for point in progresses)
        constraints = '; '.join(str(item) for item in
                                (sc.get('recipe_constraints') or []))
        subject = (
            f'视频镜头配方验收接触表（左至右为 {qa_labels}）；'
            f'镜头配方={sc.get("shot_recipe") or "unspecified"}，'
            f'运动族={sc.get("motion_family") or "unspecified"}，'
            f'最低落定停留={sc.get("hold_s") or 0}s。'
            + (f'验收约束：{constraints}' if constraints else ''))
        qa_model = vqa.resolve_visual_qa_model(task.get('qa_model') or '')
        cache_path = os.path.join(
            scene_dir, _MOTION_VISUAL_QA_CACHE_NAME)
        cache = vqa.load_visual_qa_cache(
            cache_path, version=_MOTION_VISUAL_QA_CACHE_VERSION,
            max_entries=1, max_bytes=_MAX_MOTION_VISUAL_QA_CACHE_BYTES)
        try:
            input_sha256 = vqa.qa_frame_input_sha256(
                shot, theme=theme, subject=subject, model=qa_model)
        except (OSError, ValueError) as exc:
            logger.debug('[MotionVideo] %s visual QA cache identity '
                         'unavailable: %s', sc.get('id'), exc)
            input_sha256 = ''
        cached = (vqa.cached_visual_qa_result(
            cache['entries'].get('scene'), input_sha256,
            max_findings=_MAX_MOTION_VISUAL_QA_FINDINGS)
                  if input_sha256 else None)
        if cached is not None:
            res = cached
        else:
            res = vqa.qa_frame(
                shot, theme=theme, label=sc.get('id'), subject=subject,
                model=qa_model, abort_check=lambda: _aborted(task))
            if input_sha256:
                vqa.remember_visual_qa_result(
                    cache, cache_path, 'scene', input_sha256, res,
                    max_entries=1,
                    max_bytes=_MAX_MOTION_VISUAL_QA_CACHE_BYTES,
                    max_findings=_MAX_MOTION_VISUAL_QA_FINDINGS)
        if not res.get('ok'):
            _emit(task, {'type': 'scene_visual_qa', 'scene_id': sc.get('id'),
                         'ran': False,
                         'reason': res.get('reason') or res.get('skipped')})
            return html
        actionable = [f for f in res.get('findings') or []
                      if f.get('severity') in ('blocker', 'major')]
        _emit(task, {'type': 'scene_visual_qa', 'scene_id': sc.get('id'),
                     'ran': True, 'findings': len(res.get('findings') or []),
                     'actionable': len(actionable),
                     'reused': bool(res.get('reused')),
                     'qa_progresses': list(progresses),
                     'shot_recipe': sc.get('shot_recipe') or ''})
        if not actionable:
            return html
        logger.info('[MotionVideo] %s visual QA: %d actionable finding(s) — '
                    'entering an author repair pass',
                    sc.get('id'), len(actionable))
        if _aborted(task):
            return html
        save_draft(scene_dir, html)
        repair = author_scene(
            sc, scene_dir, width=width, height=height, duration=duration,
            scene_index=scene_index, total_scenes=total_scenes,
            token_budget=45000,
            model=task.get('model') or None,
            abort_event=task.get('abort_event'), theme=theme,
            prompt_context=(author_prompt_context_provider()
                            if author_prompt_context_provider else None),
            extra_findings=[vqa.findings_text(actionable)],
            transient_attempts=1)
        if repair.get('mode') != 'authored':
            return html
        from lib.motion_video._runtime_assets import localise_gsap_html
        repair_html = localise_gsap_html(repair['html'], scene_dir)
        return _commit_scene_html(index_path, repair_html, sc, scene_dir,
                                  width=width, height=height,
                                  duration=duration, scene_index=scene_index,
                                  total_scenes=total_scenes, theme=theme)
    except Exception as e:
        logger.warning('[MotionVideo] %s visual QA round failed (%s) — '
                       'keeping the composition as-is', sc.get('id'), e)
        return html


def _run_scene_authors(jobs: list[dict], *, run_author, accept_result,
                       abort_check, max_workers=None) -> bool:
    """Demand-start scenes; adopt on the caller and drain every owned author."""
    from lib.production.concurrency import owned_results
    failure = None
    aborted = bool(abort_check())

    def stopped():
        return aborted or failure is not None or bool(abort_check())

    with owned_results(jobs, run_author, name='motion-scene-author',
                       idle_reuse_hint=max_workers, should_stop=stopped) as outcomes:
        for job, future in outcomes:
            try:
                result = future.result()
                if abort_check():
                    aborted = True
                else:
                    accept_result(job, result)
            except Exception as exc:
                if failure is None or job['index'] < failure[0]:
                    failure = (job['index'], exc)
        aborted = aborted or bool(abort_check())
    if aborted:
        return True
    if failure is not None:
        raise failure[1]
    return False


def _revise_storyboard_with_feedback(task: dict, scenes: list, span,
                                     feedback: str) -> list:
    """ONE bounded revision pass over scenes.json (C4)."""
    prompt = str(_rust_call('motion_engine_revise_storyboard_prompt', {
        'scenes': list(scenes or []),
        'topic': str(task.get('topic') or ''),
        'feedback': str(feedback or ''),
    }))
    try:
        from lib.llm_dispatch.api import dispatch_chat
        from lib.production.llm_policy import (
            production_llm_dispatch_kwargs, production_llm_max_429_attempts)
        content, _usage = dispatch_chat(
            [{'role': 'user', 'content': prompt}], max_tokens=4096,
            temperature=0.3, prefer_model=task.get('model') or None,
            strict_model=bool(task.get('model')),
            **production_llm_dispatch_kwargs(
                abort_check=lambda: _aborted(task),
                max_429_attempts=production_llm_max_429_attempts()),
            log_prefix='[MotionVideo:storyboard-gate]')
        span_start, span_end = span
        revised = list(_rust_call('motion_engine_parse_revised_storyboard', {
            'content': str(content or ''),
            'span_start': float(span_start),
            'span_end': float(span_end),
        }))
        logger.info('[MotionVideo] storyboard gate: revision accepted '
                    '(%d scenes)', len(revised))
        return revised
    except Exception as exc:
        from lib.llm.llm_errors import AbortedError
        if isinstance(exc, AbortedError):
            raise
        logger.warning('[MotionVideo] storyboard revision failed (%s) — '
                       'keeping the board the user saw', exc)
        return scenes


def _interactive_storyboard_gate(task: dict, workdir: str,
                                 scenes: list, span) -> list | None:
    """C4 — review storyboard before the expensive narrate/compose/render fan-out."""
    if not task.get('review_storyboard'):
        return scenes
    from lib.json_store import read_json, write_json_atomic
    marker_path = os.path.join(workdir, 'storyboard_gate.json')
    marker = read_json(marker_path, default=None)
    if isinstance(marker, dict) and marker.get('resolved'):
        return scenes
    guidance_id = f"hg_{task['task_id']}_storyboard"
    brief = [{'page': i + 1,
              'pageType': str(sc.get('shot_recipe') or 'scene')[:40],
              'key_message': str(sc.get('text') or '')[:160]}
             for i, sc in enumerate(scenes)][:24]

    def publish_request():
        _emit(task, {'type': 'storyboard_gate', 'guidance_id': guidance_id,
                     'title': str(task.get('topic') or '')[:160],
                     'pages': brief})
    from lib.tasks_pkg.human_guidance import (
        APPROVAL_REPLIES, request_human_guidance)
    owner = int(task.get('_userId') or task.get('user_id') or 0)
    response = request_human_guidance(
        guidance_id, owner_user_id=owner, on_registered=publish_request,
        abort_check=lambda: _aborted(task))
    if response is None or _aborted(task):
        return None
    feedback = str(response or '').strip()
    revised = feedback and feedback not in APPROVAL_REPLIES
    _emit(task, {'type': 'storyboard_gate_resolved',
                 'guidance_id': guidance_id, 'revised': bool(revised)})
    out = scenes
    if revised:
        logger.info('[MotionVideo] storyboard gate: revision requested: '
                    '%.120s', feedback)
        out = _revise_storyboard_with_feedback(task, scenes, span, feedback)
    else:
        logger.info('[MotionVideo] storyboard gate: approved as-is')
    write_json_atomic(marker_path,
                      {'resolved': True, 'revised': out is not scenes,
                       'feedback': feedback[:400]}, sort_keys=True)
    return out


def run_motion_task(task: dict) -> None:
    """Execute the fixed film workflow; this owner alone settles the job."""
    from lib.motion_video._film_workflow import run_film_workflow
    from lib.motion_video.runtime import _motion_runtime
    from lib.production.stages import StageAborted

    task_id, workdir = task['task_id'], task['workdir']
    source_kind = task.get('source_kind') or ('topic' if task.get('topic') else 'scenes')
    owner_user_id = int(task.get('_userId') or task.get('user_id') or 0)
    if owner_user_id < 1:
        raise ValueError('motion task requires an explicit owner user_id')
    try:
        os.makedirs(workdir, exist_ok=True)
        write_job_manifest(task, kind=source_kind, state='running')
        artifacts = run_film_workflow(task, owner_user_id=owner_user_id)
        delivered = artifacts['publish']
        result, quality = delivered['result'], delivered['quality']
        composition = artifacts['compose']
        task['result'] = result
        task['artifact_quality'] = quality
        task['authored_scenes'] = composition['authored']
        task['total_scenes'] = result['scenes']
        task['scene_quality'] = composition['scene_records']
        task['quality_summary'] = result['quality_summary']
        write_job_manifest(task, kind=source_kind, state='done')
        _drop_page_cache(workdir)
        _emit(task, {'type': 'final', 'final_path': result['final_path'],
                     'duration': result['duration'], 'narrated': result['narrated'],
                     'quality_summary': result['quality_summary']})
        _motion_runtime.finish(task_id, result=result, degraded=quality['degraded'],
                               degraded_reason=quality['reason'])
        logger.info('[MotionVideo] task %s done: %s (%.2fs, %d scenes)',
                    task_id, result['final_path'], result['duration'], result['scenes'])
    except StageAborted:
        event = task.get('abort_event')
        if event is not None:
            event.set()
        write_job_manifest(task, kind=source_kind, state='aborted')
        _motion_runtime.finish(task_id)
    except Exception as exc:
        logger.error('[MotionVideo] task %s failed: %s', task_id, exc, exc_info=True)
        write_job_manifest(task, kind=source_kind, state='error')
        _motion_runtime.finish(task_id, error=exc, error_context='motion-video:engine')
    finally:
        try:
            os.unlink(os.path.join(workdir, 'final.pending.mp4'))
        except FileNotFoundError:
            pass
        except OSError as exc:
            logger.warning('[MotionVideo] candidate cleanup failed: %s', exc)


def _quality_verdict(*, degraded_narration: bool, scene_gate_issues: dict,
                     authoring: bool, authored: int, total: int,
                     scene_records: list | None = None) -> dict:
    """The film's PRODUCT-quality verdict: ``{'degraded': bool, 'reason': str}``."""
    return dict(_rust_call('motion_engine_quality_verdict', {
        'degraded_narration': bool(degraded_narration),
        'scene_gate_issues': dict(scene_gate_issues or {}),
        'authoring': bool(authoring),
        'authored': int(authored),
        'total': int(total),
        'scene_records': list(scene_records or []),
    }))


def resume_interrupted_jobs() -> int:
    """Re-spawn motion jobs left ``running`` on disk by a crashed process."""
    from lib.motion_video._env import motion_root
    from lib.motion_video.runtime import _motion_runtime, _new_motion_task
    from lib.production.jobs import resume_running_jobs

    def _respawn(task_id: str, workdir: str, m: dict) -> None:
        user_id = int(m['user_id'])
        if user_id < 1:
            raise ValueError('motion manifest has no valid owner')
        task = _new_motion_task(
            task_id, srt_path=m.get('srt_path') or '', workdir=workdir,
            voice=m.get('voice') or '', speed=m.get('speed'),
            alignment=m.get('alignment') or 'loose',
            narration=bool(m.get('narration', True)),
            quality=m.get('quality') or 'standard',
            parallel=int(m.get('parallel') or 2),
            width=int(m.get('width') or 1080),
            height=int(m.get('height') or 1440),
            scenes_path=m.get('scenes_path') or '', user_id=user_id)
        for k in ('burn_in', 'burn_in_fontsdir', 'topic', 'lang',
                  'max_scenes', 'paper_hash', 'scene_author',
                  'author_token_budget', 'creative_mode', 'director', 'model',
                  'qa_model', 'audio_plan', 'review_storyboard',
                  'audio_plan_path', 'audio_base_dir'):
            if m.get(k) is not None:
                task[k] = m[k]
        legacy_kind = m.get('kind')
        if legacy_kind not in ('topic', 'scenes', 'paper'):
            legacy_kind = 'topic' if m.get('topic') else 'scenes'
        task['source_kind'] = m.get('source_kind') or legacy_kind
        if m.get('created_at') is not None:
            task['created_at'] = m['created_at']
        _motion_runtime.spawn(task_id, run_motion_task, task)

    return resume_running_jobs(
        os.path.join(motion_root(), 'jobs'),
        is_live=lambda tid: _motion_runtime.get(tid) is not None,
        respawn=_respawn, log_label='MotionVideo')


def resolve_revision_parent(task_id: str, owner_user_id: int):
    """Resolve a scene-revision (regen/edit) parent job."""
    from lib.motion_video.runtime import _motion_runtime
    task = _motion_runtime.get(task_id)
    if task and int(task.get('_userId') or 0) == owner_user_id:
        if task['status'] != 'done':
            return None, '', 'not_done'
        result = task.get('result') or {}
        return task, (result.get('workdir') or task.get('workdir') or ''), ''
    if not re.fullmatch(r'[A-Za-z0-9_-]{1,64}', task_id or ''):
        return None, '', 'not_found'
    from lib.motion_video._env import motion_root
    from lib.production.jobs import read_manifest
    workdir = os.path.join(motion_root(), 'jobs', task_id)
    manifest = read_manifest(workdir)
    if (not manifest
            or int(manifest.get('user_id') or 0) != int(owner_user_id)):
        return None, '', 'not_found'
    if str(manifest.get('state') or '') not in ('done', 'degraded'):
        return None, '', 'not_done'
    return manifest, workdir, ''


def spawn_scene_revision(task_id: str, scene_id: str, params: dict,
                         workdir: str, *, owner_user_id: int,
                         instruction: str = '', op: str = 'rewrite',
                         style: dict | None = None):
    """Create + spawn the regen/edit sub-task from resolved parent params."""
    from lib.motion_video.runtime import (
        _motion_runtime as rt,
        _motion_task_id,
        _new_motion_task,
    )
    sub_id = _motion_task_id()
    sub = _new_motion_task(
        sub_id, srt_path='', workdir=workdir,
        voice=params.get('voice') or '', speed=params.get('speed'),
        alignment=params.get('alignment') or 'loose',
        narration=bool(params.get('narration')),
        quality=params.get('quality') or 'standard',
        parallel=1, width=int(params['width']), height=int(params['height']),
        user_id=owner_user_id)
    sub['scene_id'] = scene_id
    sub['burn_in'] = bool(params.get('burn_in'))
    sub['burn_in_fontsdir'] = params.get('burn_in_fontsdir') or ''
    if op == 'set_subtitle_style':
        sub['edit_of'] = task_id
        sub['style'] = dict(style or {})
        rt.spawn(sub_id, run_subtitle_style_task, sub)
        kind = 'subtitle_style'
    elif op == 'swap_asset':
        sub['edit_of'] = task_id
        sub['query'] = instruction
        sub['asset_kind'] = str((style or {}).get('kind') or 'stock')
        if (style or {}).get('target'):
            sub['target'] = str((style or {}).get('target'))
        rt.spawn(sub_id, run_scene_asset_swap_task, sub)
        kind = 'asset_swap'
    elif op == 'revert':
        sub['edit_of'] = task_id
        sub['version'] = int(instruction or 0)
        rt.spawn(sub_id, run_scene_revert_task, sub)
        kind = 'revert'
    elif instruction:
        sub['instruction'] = instruction
        sub['edit_of'] = task_id
        if op == 'set_narration':
            rt.spawn(sub_id, run_scene_narration_edit_task, sub)
            kind = 'narration_edit'
        else:
            if params.get('model'):
                sub['model'] = params.get('model')
            rt.spawn(sub_id, run_scene_edit_task, sub)
            kind = 'edit'
    else:
        sub['regen_of'] = task_id
        rt.spawn(sub_id, run_scene_regen_task, sub)
        kind = 'regen'
    logger.info('[MotionVideo] %s %s of job %s → task %s',
                kind, scene_id, task_id, sub_id)
    return sub_id, kind


def _load_scene_for_revision(workdir: str, scene_id: str) -> tuple:
    """Shared regen/edit prelude: storyboard row + composition + duration."""
    scenes_file = os.path.join(workdir, 'scenes.json')
    with open(scenes_file, encoding='utf-8') as f:
        scenes = json.load(f)
    target = next((sc for sc in scenes if sc.get('id') == scene_id), None)
    if target is None:
        raise ValueError(f'scene {scene_id!r} not in scenes.json')
    scene_dir = os.path.join(workdir, 'scenes', scene_id)
    index_html = os.path.join(scene_dir, 'index.html')
    if not os.path.isfile(index_html):
        raise ValueError(f'scene {scene_id!r} has no composition to re-render')
    with open(index_html, encoding='utf-8') as f:
        m = re.search(r'data-duration="([0-9.]+)"', f.read())
    expect_dur = float(m.group(1)) if m else (
        float(target['end']) - float(target['start']))
    return scenes, target, scene_dir, index_html, expect_dur


def _render_scene_and_reassemble(task: dict, workdir: str, scenes: list,
                                 scene_id: str, scene_dir: str,
                                 expect_dur: float) -> dict:
    """Regen/edit tail: re-render ONE scene, then rebuild the deliverable."""
    from lib import motion_video as mv

    if _aborted(task):
        return {}
    mp4_path = os.path.join(scene_dir, f'{scene_id}.mp4')
    with heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'):
        r = _render_one(mv, scene_dir, mp4_path,
                        quality=task.get('quality') or 'standard',
                        width=task['width'], height=task['height'], fps=30,
                        expect_dur=expect_dur,
                        abort_event=task.get('abort_event'))
    if not r.get('ok'):
        raise RuntimeError(f"scene {scene_id} re-render failed "
                           f"({r.get('category')}): {r.get('detail', '')[:300]}")
    _emit(task, {'type': 'scene_done', 'scene_id': scene_id, 'ok': True,
                 'elapsed': r.get('elapsed')})
    if _aborted(task):
        return {}

    ordered = []
    for sc in scenes:
        p = os.path.join(workdir, 'scenes', sc['id'], f"{sc['id']}.mp4")
        if not os.path.isfile(p):
            raise ValueError(f"sibling scene {sc['id']!r} mp4 missing — "
                             'cannot re-assemble')
        ordered.append(p)
    silent_final = os.path.join(workdir, 'final_silent.mp4')
    from lib.motion_video._timeline import transition_plan
    transitions = (transition_plan(scenes)
                   if all(sc.get('timeline_contract_version')
                          for sc in scenes) else None)
    with heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'):
        res = mv.concat_mp4s(
            ordered, silent_final, transitions=transitions,
            abort_event=task.get('abort_event'))
    if not res.get('ok'):
        raise RuntimeError('re-concat failed: ' + res.get('detail', ''))

    from lib.motion_video.revision_media import finalize_revision_media
    narration_wav = (os.path.join(workdir, 'audio', 'narration.wav')
                     if task.get('narration') else '')
    assembled = finalize_revision_media(
        task, scenes=scenes,
        video_path=silent_final, narration_wav=narration_wav,
        style_overrides=_subtitle_style_overrides(workdir), media=mv,
        pulse=lambda: heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'),
        aborted=lambda: _aborted(task))
    if assembled:
        _drop_page_cache(workdir)
    return assembled


def run_scene_edit_task(task: dict) -> None:
    """Worker entry — rewrite ONE scene from a user instruction, re-render."""
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    scene_id = task['scene_id']
    instruction = str(task.get('instruction') or '').strip()
    try:
        scenes, target, scene_dir, index_path, expect_dur = (
            _load_scene_for_revision(workdir, scene_id))
        if not instruction:
            raise ValueError('edit requires a non-empty instruction')
        with open(index_path, encoding='utf-8') as f:
            original_html = f.read()
        _emit(task, build_phase(Phase.REGEN, scene_id=scene_id,
                                edit_of=task.get('edit_of'),
                                instruction=instruction[:200]))
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        from lib.motion_video._scene_author import author_scene, save_draft
        from lib.motion_video.scene_versions import snapshot_scene
        version = snapshot_scene(scene_dir, op='edit',
                                 summary=instruction[:200])
        save_draft(scene_dir, original_html)
        theme = None
        try:
            from lib.design_sys.themes import get_theme
            theme = get_theme(str(task.get('theme') or ''))
        except Exception as e:
            logger.debug('[MotionVideo] edit theme resolution skipped: %s', e)
        total = len(scenes)
        scene_index = next(
            (i + 1 for i, sc in enumerate(scenes)
             if sc.get('id') == scene_id), 1)
        repair = author_scene(
            target, scene_dir, width=task['width'], height=task['height'],
            duration=expect_dur, scene_index=scene_index, total_scenes=total,
            model=task.get('model') or None,
            abort_event=task.get('abort_event'), theme=theme,
            edit_instruction=instruction, transient_attempts=1)
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return
        if repair.get('mode') != 'authored':
            raise RuntimeError(
                'the edit could not be applied — the author loop degraded '
                f"({repair.get('detail') or 'no revised composition'}). The "
                'original scene is untouched; try rephrasing the instruction.')
        revised = repair['html']
        from lib.motion_video._runtime_assets import localise_gsap_html
        revised = localise_gsap_html(revised, scene_dir)
        from lib import motion_video as mv
        errs = mv.check_composition_html(revised)
        if errs:
            raise RuntimeError(
                'revised composition failed its gate: ' + ' | '.join(errs)[:300])
        settled = _commit_scene_html(
            index_path, revised, target, scene_dir, width=task['width'],
            height=task['height'], duration=expect_dur,
            scene_index=scene_index, total_scenes=total, theme=theme)
        if settled == original_html:
            result = {'applied': False, 'edit_of': task.get('edit_of'),
                      'scene_id': scene_id,
                      'reason': 'the revision graded no better than the '
                                'existing frame — the original was kept (it '
                                'survives as the scene draft for the next '
                                'attempt)'}
            _emit(task, {'type': 'final', **result})
            _motion_runtime.finish(task_id, result=result)
            logger.info('[MotionVideo] edit %s of job %s: no better draft, '
                        'original kept', scene_id, task.get('edit_of'))
            return

        assembled = _render_scene_and_reassemble(
            task, workdir, scenes, scene_id, scene_dir, expect_dur)
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        result = {'applied': True, 'edit_of': task.get('edit_of'),
                  'scene_id': scene_id, 'instruction': instruction[:400],
                  'version': version, **assembled}
        _emit(task, {'type': 'final', **result})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] edit %s of job %s done', scene_id,
                    task.get('edit_of'))
    except Exception as e:
        logger.error('[MotionVideo] edit task %s failed: %s', task_id, e,
                     exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:edit')


def run_scene_narration_edit_task(task: dict) -> None:
    """Worker entry — replace ONE scene's narration text (deterministic op)."""
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    scene_id = task['scene_id']
    new_text = str(task.get('instruction') or '').strip()
    try:
        scenes, target, scene_dir, _index_path, expect_dur = (
            _load_scene_for_revision(workdir, scene_id))
        if not new_text:
            raise ValueError('set_narration requires the new narration text')
        if len(new_text) > 1200:
            raise ValueError('narration text exceeds 1200 chars')
        audio_dir = os.path.join(workdir, 'audio')
        manifest_path = os.path.join(audio_dir, 'manifest.json')
        from lib.json_store import read_json, write_json_atomic
        manifest = read_json(manifest_path, default=None)
        if not isinstance(manifest, dict) or not manifest.get('ok'):
            raise ValueError(
                'this job has no narration manifest — set_narration only '
                'works on narrated videos')
        request = manifest.get('request') or {}
        from lib.motion_video import _audio as narration_audio
        expected = narration_audio._manifest_request_contract(
            voice=request.get('voice'), speed=request.get('speed'),
            alignment=request.get('alignment') or 'loose',
            tail_pad=request.get('tail_pad'))
        _emit(task, build_phase(Phase.NARRATE, scene_id=scene_id,
                                edit_of=task.get('edit_of')))
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        import tempfile
        staged_scene = dict(target, text=new_text)
        with tempfile.TemporaryDirectory(
                prefix='tofu-narration-edit-') as staging:
            res = narration_audio.synthesize_scene_narrations(
                [staged_scene], staging, voice=expected.get('voice'),
                speed=expected.get('speed'),
                alignment=expected.get('alignment') or 'loose',
                tail_pad=expected.get('tail_pad'),
                abort_event=task.get('abort_event'),
                owner_user_id=int(task.get('_userId')
                                  or task.get('user_id') or 0) or None)
            if not res.get('ok') or res.get('degraded'):
                raise RuntimeError(
                    'TTS synthesis failed or degraded: '
                    + (res.get('detail') or 'unknown'))
            entry = (res.get('scenes') or [{}])[0]
            audio_dur = float(entry.get('audio_duration') or 0)
            if audio_dur <= 0:
                raise RuntimeError('TTS produced no audio for the new text')
            if audio_dur > expect_dur + 0.05:
                raise ValueError(
                    f'the new narration reads {audio_dur:.1f}s but the scene '
                    f'is {expect_dur:.1f}s — shorten the text or use a free-'
                    'form scene edit (rewrite) instead')
            staged_wav = os.path.join(staging, f'{scene_id}.wav')
            with open(staged_wav, 'rb') as f:
                wav_bytes = f.read()
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        scene_wav = os.path.join(audio_dir, f'{scene_id}.wav')
        from lib.json_store import write_bytes_atomic
        write_bytes_atomic(scene_wav, wav_bytes)
        for m_entry in manifest.get('scenes') or []:
            if str(m_entry.get('scene_id') or '') == scene_id:
                m_entry['text_chars'] = len(new_text)
                m_entry['text_sha256'] = (
                    narration_audio._scene_text_sha256(new_text))
                m_entry['wav'] = scene_wav
                m_entry['wav_bytes'] = len(wav_bytes)
                m_entry['wav_sha256'] = hashlib.sha256(
                    wav_bytes).hexdigest()
                m_entry['audio_duration'] = round(audio_dur, 3)
                m_entry['overflow'] = 0.0
        write_json_atomic(manifest_path, manifest, sort_keys=True)

        ordered_wavs = []
        for sc in scenes:
            p = os.path.join(audio_dir, f"{sc['id']}.wav")
            if not os.path.isfile(p):
                raise ValueError(
                    f"sibling scene {sc['id']!r} narration wav missing")
            ordered_wavs.append(p)
        narration_wav = os.path.join(audio_dir, 'narration.wav')
        with heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'):
            cc = narration_audio.concat_narrations(ordered_wavs,
                                                   narration_wav)
        if not cc.get('ok'):
            raise RuntimeError('narration concat failed: '
                               + cc.get('detail', ''))

        target['text'] = new_text
        from lib.json_store import write_text_atomic
        write_text_atomic(os.path.join(workdir, 'scenes.json'),
                          json.dumps(scenes, ensure_ascii=False, indent=1))
        sidecar = os.path.join(workdir, 'final.srt')
        if os.path.isfile(sidecar):
            srt_text = str(_rust_call('motion_engine_build_sidecar_srt', {
                'scenes': scenes,
            }))
            write_text_atomic(sidecar, srt_text)

        from lib import motion_video as mv
        from lib.motion_video.revision_media import finalize_revision_media
        assembled = finalize_revision_media(
            task, scenes=scenes,
            video_path=os.path.join(workdir, 'final_silent.mp4'),
            narration_wav=narration_wav,
            style_overrides=_subtitle_style_overrides(workdir), media=mv,
            pulse=lambda: heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'),
            aborted=lambda: _aborted(task))
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        _drop_page_cache(workdir)
        result = {'applied': True, 'edit_of': task.get('edit_of'),
                  'scene_id': scene_id, 'op': 'set_narration',
                  'audio_duration_s': round(audio_dur, 3), **assembled}
        _emit(task, {'type': 'final', **result})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] narration edit %s of job %s done',
                    scene_id, task.get('edit_of'))
    except Exception as e:
        logger.error('[MotionVideo] narration edit task %s failed: %s',
                     task_id, e, exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:narration-edit')


def _scene_media_refs(index_html_path: str) -> list:
    """Local media references in a composition (remote/data: excluded)."""
    try:
        with open(index_html_path, encoding='utf-8') as f:
            html = f.read()
    except OSError:
        return []
    return list(_rust_call('motion_engine_scene_media_refs', {'html': html}))


def run_scene_asset_swap_task(task: dict) -> None:
    """Worker entry — swap ONE scene's media asset (deterministic op)."""
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    scene_id = task['scene_id']
    query = str(task.get('query') or task.get('instruction') or '').strip()
    kind = str(task.get('asset_kind') or 'stock').strip().lower()
    target = str(task.get('target') or '').strip()
    try:
        scenes, _t, scene_dir, index_path, expect_dur = (
            _load_scene_for_revision(workdir, scene_id))
        if not query:
            raise ValueError('swap_asset requires a query describing the '
                             'new asset')
        if len(query) > 400:
            raise ValueError('query exceeds 400 chars')
        if kind not in ('stock', 'generate', 't2v'):
            raise ValueError("kind must be 'stock', 'generate' or 't2v'")
        refs = _scene_media_refs(index_path)
        if not refs:
            raise ValueError(
                f'scene {scene_id!r} references no local media to swap — '
                'use a free-form scene edit (rewrite) to add one')
        if target:
            if target not in refs:
                raise ValueError(
                    f'target {target!r} is not referenced by this scene '
                    f'(referenced: {", ".join(refs)})')
        elif len(refs) == 1:
            target = refs[0]
        else:
            raise ValueError(
                'this scene references several media files; pass target '
                f'(one of: {", ".join(refs)})')
        current_path = os.path.join(scene_dir, target)
        if not os.path.isfile(current_path):
            raise ValueError(f'current asset file missing: {target}')
        _emit(task, build_phase(Phase.REGEN, scene_id=scene_id,
                                edit_of=task.get('edit_of'),
                                instruction=f'swap asset: {query[:120]}'))
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        old_suffix = os.path.splitext(target)[1].lower()
        if kind == 't2v' and old_suffix not in ('.mp4', '.webm', '.gif'):
            raise ValueError(
                'a text-to-video clip can only replace a VIDEO asset '
                '(.mp4/.webm/.gif) — turning a still image into a clip is a '
                'structural change; use a free-form scene edit (rewrite)')
        with open(index_path, encoding='utf-8') as f:
            original_html = f.read()
        new_html = original_html
        if kind == 'stock':
            media_kind = ('video' if old_suffix in ('.mp4', '.webm', '.gif')
                          else 'image')
            from lib.production.stock_media import resolve_stock_media
            result = resolve_stock_media({'query': query, 'kind': media_kind})
            if not result.get('ok'):
                raise RuntimeError('stock provider returned no media: '
                                   + (result.get('reason') or 'unknown'))
            data = result.get('data') or b''
            if not data:
                raise RuntimeError('stock provider returned empty media')
            new_suffix = str(result.get('suffix') or '').lower() or old_suffix
            from lib.json_store import write_bytes_atomic
            if new_suffix == old_suffix:
                write_bytes_atomic(current_path, data)
                new_rel = target
            else:
                from lib.motion_video._assets import scene_asset_dir
                name = (f'stock_{hashlib.sha256(data).hexdigest()[:20]}'
                        f'{new_suffix}')
                write_bytes_atomic(
                    os.path.join(scene_asset_dir(scene_dir), name), data)
                new_rel = f'assets/{name}'
                new_html = original_html.replace(f'src="{target}"',
                                                 f'src="{new_rel}"')
        elif kind == 'generate':
            from lib.motion_video._scene_author import _generate_scene_asset
            new_rel = _generate_scene_asset(query, scene_dir,
                                            width=1024, height=1024)
            new_html = original_html.replace(f'src="{target}"',
                                             f'src="{new_rel}"')
        else:
            from lib.production.t2v_media import resolve_t2v_clip
            clip = resolve_t2v_clip(
                query, abort_check=lambda: _aborted(task))
            if not clip.get('ok'):
                raise RuntimeError('text-to-video clip failed: '
                                   + (clip.get('reason') or 'unknown'))
            from lib.json_store import write_bytes_atomic
            clip_suffix = str(clip.get('suffix') or '.mp4')
            if clip_suffix == old_suffix:
                write_bytes_atomic(current_path, clip['data'])
                new_rel = target
            else:
                from lib.motion_video._assets import scene_asset_dir
                name = (f't2v_{hashlib.sha256(clip["data"]).hexdigest()[:20]}'
                        f'{clip_suffix}')
                write_bytes_atomic(
                    os.path.join(scene_asset_dir(scene_dir), name),
                    clip['data'])
                new_rel = f'assets/{name}'
                new_html = original_html.replace(f'src="{target}"',
                                                 f'src="{new_rel}"')
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        if new_html != original_html:
            from lib import motion_video as mv
            errs = mv.check_composition_html(new_html)
            if errs:
                raise RuntimeError(
                    'composition broke after the asset swap: '
                    + ' | '.join(errs)[:300])
            _commit_scene_html(
                index_path, new_html, scenes and _t or {}, scene_dir,
                width=task['width'], height=task['height'],
                duration=expect_dur,
                scene_index=next(
                    (i + 1 for i, sc in enumerate(scenes)
                     if sc.get('id') == scene_id), 1),
                total_scenes=len(scenes))

        try:
            from lib.motion_video._asset_preflight import _load, _save
            records = [r for r in _load(scene_dir)
                       if str(r.get('path') or '') != target]
            records.append({'role': f'swapped-{kind}', 'prompt': query,
                            'path': new_rel})
            _save(scene_dir, records)
        except Exception as e:
            logger.warning('[MotionVideo] asset manifest update failed: %s',
                           e)

        assembled = _render_scene_and_reassemble(
            task, workdir, scenes, scene_id, scene_dir, expect_dur)
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        result = {'applied': True, 'edit_of': task.get('edit_of'),
                  'scene_id': scene_id, 'op': 'swap_asset',
                  'target': target, 'asset': new_rel, 'kind': kind,
                  **assembled}
        _emit(task, {'type': 'final', **result})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] asset swap %s of job %s done (%s → %s)',
                    scene_id, task.get('edit_of'), target, new_rel)
    except Exception as e:
        logger.error('[MotionVideo] asset-swap task %s failed: %s',
                     task_id, e, exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:asset-swap')


def run_subtitle_style_task(task: dict) -> None:
    """Worker entry — pin a subtitle style for the job and re-burn/re-mux."""
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    overrides = task.get('style')
    try:
        if not task.get('burn_in'):
            raise ValueError(
                'this job does not burn subtitles (burn_in=false) — there '
                'is no burned subtitle track to restyle')
        silent = os.path.join(workdir, 'final_silent.mp4')
        sidecar = os.path.join(workdir, 'final.srt')
        if not os.path.isfile(silent) or not os.path.isfile(sidecar):
            raise ValueError('job has no silent master / sidecar srt to '
                             're-burn')
        from lib.motion_video._subtitle import (
            apply_style_overrides, style_for_frame)
        apply_style_overrides(
            style_for_frame(int(task['width']), int(task['height'])),
            overrides)
        from lib.json_store import write_json_atomic
        write_json_atomic(os.path.join(workdir, 'subtitle_style.json'),
                          {'overrides': overrides,
                           'edit_of': task.get('edit_of')},
                          sort_keys=True)
        _emit(task, build_phase(Phase.BURN_IN,
                                edit_of=task.get('edit_of')))
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        from lib import motion_video as mv
        from lib.json_store import read_json
        from lib.motion_video.revision_media import finalize_revision_media
        scenes = read_json(os.path.join(workdir, 'scenes.json'), default=[])
        narration_wav = (os.path.join(workdir, 'audio', 'narration.wav')
                         if task.get('narration') else '')
        assembled = finalize_revision_media(
            task, scenes=scenes,
            video_path=silent, narration_wav=narration_wav,
            style_overrides=overrides, media=mv,
            pulse=lambda: heartbeat(task, lambda t, ev: _emit(t, ev), 'regen'),
            aborted=lambda: _aborted(task))
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        _drop_page_cache(workdir)
        result = {'applied': True, 'edit_of': task.get('edit_of'),
                  'op': 'set_subtitle_style', 'style': overrides, **assembled}
        _emit(task, {'type': 'final', **result})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] subtitle style of job %s applied',
                    task.get('edit_of'))
    except Exception as e:
        logger.error('[MotionVideo] subtitle-style task %s failed: %s',
                     task_id, e, exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:subtitle-style')


def run_scene_revert_task(task: dict) -> None:
    """Worker entry — restore ONE scene's composition to a snapshot version."""
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    scene_id = task['scene_id']
    try:
        version = int(task.get('version') or 0)
    except (TypeError, ValueError):
        version = 0
    try:
        scenes, _target, scene_dir, _index_path, expect_dur = (
            _load_scene_for_revision(workdir, scene_id))
        if version < 1:
            raise ValueError('revert requires a snapshot version (1-based)')
        from lib.motion_video.scene_versions import restore_scene_version
        _html, error = restore_scene_version(scene_dir, version)
        if error:
            raise ValueError(error)
        _emit(task, build_phase(Phase.REGEN, scene_id=scene_id,
                                edit_of=task.get('edit_of'),
                                instruction=f'revert to v{version}'))
        assembled = _render_scene_and_reassemble(
            task, workdir, scenes, scene_id, scene_dir, expect_dur)
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        result = {'applied': True, 'edit_of': task.get('edit_of'),
                  'scene_id': scene_id, 'op': 'revert',
                  'version': version, **assembled}
        _emit(task, {'type': 'final', **result})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] revert %s of job %s → v%d done',
                    scene_id, task.get('edit_of'), version)
    except Exception as e:
        logger.error('[MotionVideo] revert task %s failed: %s', task_id, e,
                     exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:revert')


def run_scene_regen_task(task: dict) -> None:
    """Worker entry — re-render ONE scene of a finished job, then re-assemble."""
    from lib import motion_video as mv  # noqa: F401
    from lib.motion_video.runtime import _motion_runtime

    task_id = task['task_id']
    workdir = task['workdir']
    scene_id = task['scene_id']
    try:
        scenes, _target, scene_dir, _index_html, expect_dur = (
            _load_scene_for_revision(workdir, scene_id))
        _emit(task, build_phase(Phase.REGEN,
                                scene_id=scene_id,
                                regen_of=task.get('regen_of')))
        if _aborted(task):
            _motion_runtime.finish(task_id)
            return

        assembled = _render_scene_and_reassemble(
            task, workdir, scenes, scene_id, scene_dir, expect_dur)
        if not assembled:
            _motion_runtime.finish(task_id)
            return
        result = {'regen_of': task.get('regen_of'),
                  'scene_id': scene_id, **assembled}
        _emit(task, {'type': 'final', 'final_path': result['final_path'],
                     'scene_id': scene_id, 'regen_of': task.get('regen_of')})
        _motion_runtime.finish(task_id, result=result)
        logger.info('[MotionVideo] regen %s of job %s done', scene_id,
                    task.get('regen_of'))
    except Exception as e:
        logger.error('[MotionVideo] regen task %s failed: %s', task_id, e,
                     exc_info=True)
        _motion_runtime.finish(task_id, error=e,
                               error_context='motion-video:regen')

"""lib/tasks_pkg/handlers/motion_video.py — Motion-video & produce tool handlers."""

from __future__ import annotations

import json
import os
import re as _re

from lib.log import get_logger
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round, tool_registry
from lib.tasks_pkg.manager._registry import task_user_id
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.motion_video import MOTION_VIDEO_TOOL_NAMES
from lib.tools.produce import (
    EDIT_SLIDES_TOOL_NAME, EDIT_VIDEO_TOOL_NAME, PATCH_SLIDES_TOOL_NAME,
    PRODUCE_REPORT_TOOL_NAME, PRODUCE_RESEARCH_TOOL_NAME, PRODUCE_SLIDES_TOOL_NAME,
    PRODUCE_VIDEO_TOOL_NAME, RESTYLE_SLIDES_TOOL_NAME, REVERT_SLIDES_TOOL_NAME,
    REVERT_VIDEO_TOOL_NAME,
)

logger = get_logger(__name__)


def _resolve(path: str, project_path: str | None) -> str:
    path = (path or '').strip()
    if not path:
        return ''
    if os.path.isabs(path):
        return path
    return os.path.join(project_path, path) if project_path else os.path.abspath(path)


def _fmt(payload: dict) -> str:
    return json.dumps(payload, ensure_ascii=False, indent=1)


# Pinned by tests/motion_video/test_motion_video_p4.py (docs/contracts/API_CONTRACT.md §2.18).
_PRODUCE_WORK_UNIT_KINDS = {
    PRODUCE_VIDEO_TOOL_NAME: 'motion-video',
    PRODUCE_REPORT_TOOL_NAME: 'longform-report',
    PRODUCE_SLIDES_TOOL_NAME: 'slides-deck',
    PRODUCE_RESEARCH_TOOL_NAME: 'research',
    EDIT_VIDEO_TOOL_NAME: 'motion-video',
    REVERT_VIDEO_TOOL_NAME: 'motion-video',
}


def _work_unit_ref(result: dict, fn_name: str) -> dict | None:
    if not isinstance(result, dict):
        return None
    return _rust_bridge.call(
        'handlers.work_unit_ref',
        {'result': result, 'fn_name': str(fn_name or '')},
        sanitize=True,
    )


def _mark_background_task_accepted(task: dict, fn_name: str,
                                   result: dict, round_num: int) -> None:
    if not isinstance(task, dict) or not isinstance(result, dict):
        return
    spec = _rust_bridge.call(
        'handlers.motion_video_accepted_spec',
        {'fn_name': str(fn_name or ''), 'result': result, 'round_num': int(round_num)},
        sanitize=True,
    )
    if spec is not None:
        task['_backgroundTaskAccepted'] = spec


def _task_conv_id(task) -> str:
    return (task.get('conv_id') or task.get('convId') or '') if isinstance(task, dict) else ''


def _finish_produce_round(task, fn_name, tc_id, rn, round_entry, result, badge,
                          *, title: str, source: str = 'Produce',
                          track_background: bool = False):
    tool_content = _fmt(result)
    if track_background:
        _mark_background_task_accepted(task, fn_name, result, rn)
    meta = _build_simple_meta(
        fn_name, tool_content, source=source, title=title,
        snippet=tool_content.split('\n', 1)[0][:120] if tool_content else '',
        badge=badge,
        extra=_work_unit_ref(result, fn_name) if track_background else None,
    )
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False


@tool_registry.tool_set(
    MOTION_VIDEO_TOOL_NAMES,
    category='video',
    description='Motion video (MG animation) generation pipeline')
def _handle_motion_video_tool(task, tc, fn_name, tc_id, fn_args, rn,
                              round_entry, cfg, project_path,
                              project_enabled, all_tools=None):
    from lib import motion_video as mv

    abort_event = task.get('abort_event') if isinstance(task, dict) else None
    proj = project_path if project_enabled else None

    try:
        if fn_name == 'motion_video_env_check':
            if fn_args.get('install', True):
                mv.ensure_hyperframes(install=True)
                mv.ensure_ffmpeg(install=True)
                mv.ensure_ffprobe(install=True)
            result = mv.probe_env()
        elif fn_name == 'motion_video_storyboard_check':
            srt_path = _resolve(fn_args.get('srt_path', ''), proj)
            scenes_path = _resolve(fn_args.get('scenes_path', ''), proj)
            tol = float(fn_args.get('tolerance') or 0.1)
            try:
                with open(srt_path, encoding='utf-8') as f:
                    entries = mv.parse_srt(f.read())
                with open(scenes_path, encoding='utf-8') as f:
                    scenes = json.load(f)
            except (OSError, json.JSONDecodeError) as e:
                logger.debug('handle motion video tool: unreadable/malformed JSON (%s)', e)
                result = {'ok': False, 'errors': [f'cannot read inputs: {e}']}
            else:
                if not entries:
                    result = {'ok': False, 'errors': ['SRT parsed to zero cues']}
                else:
                    span = mv.total_span(entries)
                    errors = mv.check_storyboard(scenes, span, tol=tol)
                    result = {'ok': not errors, 'errors': errors,
                              'span_s': [round(s, 3) for s in span]}
        elif fn_name == 'motion_video_check':
            result = mv.check_project(_resolve(fn_args.get('project_dir', ''), proj),
                                      abort_event=abort_event)
        elif fn_name == 'motion_video_render':
            result = mv.render_project(
                _resolve(fn_args.get('project_dir', ''), proj),
                _resolve(fn_args.get('output', ''), proj),
                quality=fn_args.get('quality') or 'standard',
                fps=fn_args.get('fps'),
                timeout=int(fn_args.get('timeout') or 1800),
                abort_event=abort_event)
        elif fn_name == 'motion_video_probe':
            path = _resolve(fn_args.get('path', ''), proj)
            info = mv.probe_video(path)
            result = {'ok': info is not None, 'path': path, 'probe': info or {}}
        elif fn_name == 'motion_video_concat':
            result = mv.concat_mp4s(
                [_resolve(p, proj) for p in (fn_args.get('inputs') or [])],
                _resolve(fn_args.get('output', ''), proj),
                timeout=int(fn_args.get('timeout') or 1800),
                transitions=fn_args.get('transitions'),
                abort_event=abort_event)
        elif fn_name == 'motion_video_narrate':
            scenes_path = _resolve(fn_args.get('scenes_path', ''), proj)
            out_dir = _resolve(fn_args.get('out_dir', ''), proj)
            try:
                with open(scenes_path, encoding='utf-8') as f:
                    scenes = json.load(f)
            except (OSError, json.JSONDecodeError) as e:
                logger.debug('handle motion video tool: unreadable/malformed JSON (%s)', e)
                result = {'ok': False, 'detail': f'cannot read scenes: {e}'}
            else:
                try:
                    result = mv.synthesize_scene_narrations(
                        scenes, out_dir,
                        voice=fn_args.get('voice') or None,
                        speed=fn_args.get('speed'),
                        alignment=fn_args.get('alignment') or 'loose',
                        abort_event=abort_event,
                        owner_user_id=task_user_id(task))
                except mv.NarrationAborted as _e:
                    logger.debug('handle motion video tool: NarrationAborted (%s)', _e)
                    result = {'ok': False, 'category': 'aborted',
                              'detail': 'narration aborted by user'}
        elif fn_name == 'motion_video_mux':
            video = _resolve(fn_args.get('video', ''), proj)
            audio = _resolve(fn_args.get('audio', ''), proj)
            output = _resolve(fn_args.get('output', ''), proj)
            plan_path = _resolve(fn_args.get('audio_plan_path', ''), proj)
            if plan_path:
                scenes_path = _resolve(fn_args.get('scenes_path', ''), proj)
                with open(plan_path, encoding='utf-8') as handle:
                    raw_plan = json.load(handle)
                scenes = []
                if scenes_path:
                    with open(scenes_path, encoding='utf-8') as handle:
                        scenes = json.load(handle)
                    if not all(scene.get('timeline_contract_version')
                               == mv.TIMELINE_CONTRACT_VERSION for scene in scenes):
                        mv.normalise_timeline_contract(scenes)
                duration = float((mv.probe_video(video) or {}).get('duration') or 0)
                out_dir = os.path.dirname(os.path.abspath(output)) or '.'
                plan = mv.normalise_audio_plan(
                    raw_plan, scenes,
                    base_dir=os.path.dirname(os.path.abspath(plan_path)),
                    stage_dir=os.path.join(out_dir, 'audio', 'assets'),
                    program_duration=duration)
                from lib.json_store import write_json_atomic
                normalized_path = os.path.join(out_dir, 'audio_plan.json')
                attribution_path = os.path.join(out_dir, 'audio_attribution.txt')
                write_json_atomic(normalized_path, plan)
                mv.write_audio_attribution(plan, attribution_path)
                result = mv.mix_audio_timeline(video, audio, plan, output,
                                               abort_event=abort_event)
                result['audio_plan_path'] = normalized_path
                result['audio_attribution_path'] = attribution_path
            else:
                result = mv.mux_audio_video(
                    video, audio, output,
                    loudnorm=bool(fn_args.get('loudnorm', True)),
                    abort_event=abort_event)
        else:
            result = {'ok': False, 'errors': [f'unknown tool {fn_name}']}
    except Exception as e:
        logger.error('[MotionVideo] %s failed: %s', fn_name, e, exc_info=True)
        result = {'ok': False, 'category': 'unknown', 'detail': str(e)}

    badge = str(_rust_bridge.call(
        'handlers.motion_video_badge',
        {'fn_name': fn_name, 'result': result},
        sanitize=True,
    ))
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        source='MotionVideo', title=fn_name.replace('motion_video_', ''))


@tool_registry.tool_set(
    {PRODUCE_VIDEO_TOOL_NAME},
    category='video',
    description='High-level topic → finished video')
def _handle_produce_video(task, tc, fn_name, tc_id, fn_args, rn,
                          round_entry, cfg, project_path,
                          project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_produce_video_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        try:
            from lib.motion_video.service import start_motion_video
            from lib.production.contracts import normalise_creative_mode
            creative_mode = normalise_creative_mode(fn_args.get('creative_mode'))
            model = parsed['model']
            job_id, _ = start_motion_video(
                user_id=task_user_id(task), topic=parsed['topic'], lang=parsed['lang'],
                max_scenes=parsed['max_scenes'], creative_mode=creative_mode,
                narration=parsed['narration'], width=parsed['width'], height=parsed['height'],
                review_storyboard=parsed['review_storyboard'],
                scene_author=parsed['scene_author'],
                model=model or None, qa_model=model or None)
            logger.info('[Produce] video job %s started topic=%r lang=%s visual=%s',
                        job_id, parsed['topic'][:60], parsed['lang'], parsed['visual'])
            built = _rust_bridge.call(
                'handlers.build_produce_video_result',
                {'job_id': job_id, 'parsed': parsed, 'creative_mode': creative_mode},
                sanitize=True)
            result, badge = built['result'], built['badge']
        except Exception as e:
            logger.error('[Produce] failed to start video job: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='video', track_background=True)


@tool_registry.tool_set(
    {PRODUCE_REPORT_TOOL_NAME},
    category='video',
    description='High-level topic → long-form research report')
def _handle_produce_report(task, tc, fn_name, tc_id, fn_args, rn,
                           round_entry, cfg, project_path,
                           project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_produce_report_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        try:
            from lib.longform.engine import start_report_job
            started = start_report_job(
                parsed['topic'], lang=parsed['lang'], depth=parsed['depth'],
                conv_id=_task_conv_id(task), user_id=task_user_id(task))
            built = _rust_bridge.call(
                'handlers.build_produce_report_result',
                {'tid': started['task_id'], 'topic': parsed['topic'],
                 'lang': parsed['lang'], 'depth': parsed['depth'],
                 'deduped': bool(started.get('deduped', False))},
                sanitize=True)
            result, badge = built['result'], built['badge']
        except Exception as e:
            logger.error('[Produce] failed to start report job: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='report', track_background=True)


@tool_registry.tool_set(
    {PRODUCE_SLIDES_TOOL_NAME},
    category='video',
    description='High-level topic → designer-quality editable PPTX')
def _handle_produce_slides(task, tc, fn_name, tc_id, fn_args, rn,
                           round_entry, cfg, project_path,
                           project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_produce_slides_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        try:
            from lib.production.contracts import normalise_creative_mode
            from lib.slides.engine import start_slides_job
            from lib.slides.readiness import SlidesRuntimeUnavailable
            creative_mode = normalise_creative_mode(fn_args.get('creative_mode'))
            started = start_slides_job(
                parsed['topic'], lang=parsed['lang'], style=parsed['style'],
                max_pages=parsed['max_pages'], size=tuple(parsed['size']),
                conv_id=_task_conv_id(task), model=parsed['model'],
                creative_mode=creative_mode,
                review_outline=parsed['review_outline'],
                template_id=parsed['template_id'],
                material=parsed['material'],
                user_id=task_user_id(task))
            built = _rust_bridge.call(
                'handlers.build_produce_slides_result',
                {'tid': started['task_id'], 'parsed': parsed,
                 'creative_mode': creative_mode,
                 'deduped': bool(started.get('deduped', False))},
                sanitize=True)
            result, badge = built['result'], built['badge']
        except SlidesRuntimeUnavailable as e:
            logger.error('[Produce] slides runtime is unavailable: %s', e)
            result, badge = e.tool_result(), 'env-missing'
        except Exception as e:
            logger.error('[Produce] failed to start slides job: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='slides', track_background=True)


@tool_registry.tool_set(
    {EDIT_SLIDES_TOOL_NAME},
    category='video',
    description='Plain-language single-page edit of a produced deck')
def _handle_edit_slides(task, tc, fn_name, tc_id, fn_args, rn,
                        round_entry, cfg, project_path,
                        project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_edit_slides_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        task_id = parsed['task_id']
        owner = task_user_id(task)
        try:
            deck_dir = _resolve_deck_dir(task_id, user_id=owner)
            if not deck_dir:
                result, badge = {'ok': False, 'detail': f'no deck found for task {task_id}'}, 'failed'
            else:
                from lib.slides.author import edit_page
                from lib.slides.versions import list_versions, snapshot_deck
                pages = parsed['pages']
                snapshot_deck(deck_dir, op='edit', summary=parsed['summary'])
                if len(pages) == 1:
                    page = pages[0]
                    res = edit_page(deck_dir, page - 1, parsed['instruction'],
                                    lang=parsed['lang'], owner_user_id=owner)
                    dec = _rust_bridge.call(
                        'handlers.decorate_slides_mutation_result',
                        {'op_kind': 'edit', 'res': res, 'task_id': task_id,
                         'versions': list_versions(deck_dir)[:8], 'page': page},
                        sanitize=True)
                    result, badge = dec['result'], dec['badge']
                else:
                    result = _batch_edit_pages(
                        deck_dir, task_id, pages, parsed['instruction'],
                        lang=parsed['lang'], owner=owner)
                    result['versions'] = list_versions(deck_dir)[:8]
                    badge = 'edited' if result.get('ok') else 'failed'
        except _DeckNotOwned as e:
            result, badge = _deck_not_owned(fn_name, owner, e), 'failed'
        except Exception as e:
            logger.error('[Produce] edit_slides failed: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge, title='edit slides')


def _batch_edit_pages(deck_dir: str, task_id: str, pages: list,
                      instruction: str, *, lang: str, owner: int) -> dict:
    from lib.observability import InstrumentedThreadPoolExecutor
    from lib.slides.author import edit_page

    outcomes: dict[str, dict] = {}

    def _one(page: int) -> None:
        try:
            outcomes[str(page)] = edit_page(
                deck_dir, page - 1, instruction, lang=lang,
                owner_user_id=owner, export=False)
        except Exception as e:
            logger.debug('edit one page failed: %s', e)
            outcomes[str(page)] = {'ok': False, 'detail': str(e)}

    with InstrumentedThreadPoolExecutor(max_workers=2, metric_pool='slides-batch-edit',
                                        thread_name_prefix='slides-batch-edit') as pool:
        list(pool.map(_one, pages))

    result = _rust_bridge.call(
        'handlers.build_batch_edit_slides_result',
        {'task_id': task_id, 'pages': pages, 'outcomes': outcomes},
        sanitize=True)
    if isinstance(result.get('failed'), dict):
        result['failed'] = {int(k): v for k, v in result['failed'].items()}
    edited = result.get('edited') or []
    if edited:
        import glob as _glob
        from lib.slides.export_pptx import export_pptx
        from lib.slides.pptd import parse_deck
        existing = _glob.glob(os.path.join(deck_dir, '*.pptx'))
        out_path = existing[0] if existing else os.path.join(deck_dir, 'deck.pptx')
        try:
            export_pptx(parse_deck(os.path.join(deck_dir, 'deck.pptd')), out_path)
            result['pptx_path'] = out_path
        except Exception as e:
            logger.error('[Produce] batch edit final export failed: %s', e, exc_info=True)
            result['ok'] = False
            result['detail'] = f'{len(edited)} page(s) edited but the final export failed: {e}'
            result.pop('preview_url', None)
            result.pop('note', None)
    return result


class _DeckNotOwned(PermissionError):
    def __init__(self, task_id: str):
        super().__init__(f'deck {task_id} is not owned by this user; only '
                         'its owner can edit, patch, restyle or revert it')


def _deck_not_owned(fn_name: str, user_id: int, error: _DeckNotOwned) -> dict:
    logger.warning('[Produce] %s refused for user %d: %s', fn_name, user_id, error)
    return {'ok': False, 'error': 'deck_not_owned', 'detail': str(error)}


def _resolve_deck_dir(task_id: str, *, user_id: int) -> str:
    from lib.slides.runtime import _slides_runtime
    job = _slides_runtime.get_owned(task_id, user_id=user_id)
    if job is None and _slides_runtime.get(task_id) is not None:
        raise _DeckNotOwned(task_id)
    workdir = ((job.get('result') or {}).get('workdir') or job.get('workdir') or '') if job else ''
    if not workdir and _re.fullmatch(r'[A-Za-z0-9_-]{1,64}', task_id):
        from lib.production.jobs import read_manifest
        from lib.slides.engine import slides_root
        cand = os.path.join(slides_root(), 'jobs', task_id)
        manifest = read_manifest(cand)
        if manifest:
            if int(manifest.get('user_id') or 0) != user_id:
                raise _DeckNotOwned(task_id)
            workdir = cand
    deck_dir = os.path.join(workdir, 'deck') if workdir else ''
    return deck_dir if (deck_dir and os.path.isfile(os.path.join(deck_dir, 'deck.pptd'))) else ''


def _run_slides_mutation(task, fn_name, tc_id, rn, round_entry, title,
                         parsed, op_kind, mutate_fn, *, page=None, version=None):
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        task_id = parsed['task_id']
        owner = task_user_id(task)
        try:
            deck_dir = _resolve_deck_dir(task_id, user_id=owner)
            if not deck_dir:
                result, badge = {'ok': False, 'detail': f'no deck found for task {task_id}'}, 'failed'
            else:
                from lib.slides.versions import list_versions
                res = mutate_fn(deck_dir)
                dec = _rust_bridge.call(
                    'handlers.decorate_slides_mutation_result',
                    {'op_kind': op_kind, 'res': res, 'task_id': task_id,
                     'versions': list_versions(deck_dir)[:8],
                     'page': page, 'version': version},
                    sanitize=True)
                result, badge = dec['result'], dec['badge']
        except _DeckNotOwned as e:
            result, badge = _deck_not_owned(fn_name, owner, e), 'failed'
        except Exception as e:
            logger.error('[Produce] %s failed: %s', fn_name, e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge, title=title)


@tool_registry.tool_set(
    {PATCH_SLIDES_TOOL_NAME},
    category='video',
    description='Deterministic field-level patch of a produced deck page')
def _handle_patch_slides(task, tc, fn_name, tc_id, fn_args, rn,
                         round_entry, cfg, project_path,
                         project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_patch_slides_args',
                               {'fn_args': fn_args}, sanitize=True)

    def _mutate(deck_dir: str) -> dict:
        from lib.slides.patch import apply_page_patch
        from lib.slides.versions import snapshot_deck
        snapshot_deck(deck_dir, op='patch', summary=parsed['summary'])
        return apply_page_patch(deck_dir, parsed['page'] - 1, fn_args.get('ops'))

    return _run_slides_mutation(
        task, fn_name, tc_id, rn, round_entry, 'patch slides',
        parsed, 'patch', _mutate, page=parsed.get('page'))


@tool_registry.tool_set(
    {RESTYLE_SLIDES_TOOL_NAME},
    category='video',
    description='Deck-level deterministic restyle (theme/palette/fonts)')
def _handle_restyle_slides(task, tc, fn_name, tc_id, fn_args, rn,
                           round_entry, cfg, project_path,
                           project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_restyle_slides_args',
                               {'fn_args': fn_args}, sanitize=True)

    def _mutate(deck_dir: str) -> dict:
        from lib.slides.theme_ops import apply_deck_restyle
        from lib.slides.versions import snapshot_deck
        colors, fonts = fn_args.get('colors'), fn_args.get('fonts')
        snapshot_deck(deck_dir, op='restyle', summary=parsed['summary'])
        return apply_deck_restyle(
            deck_dir, theme_id=parsed['theme_id'],
            colors=colors if isinstance(colors, dict) else None,
            fonts=fonts if isinstance(fonts, dict) else None)

    return _run_slides_mutation(
        task, fn_name, tc_id, rn, round_entry, 'restyle slides',
        parsed, 'restyle', _mutate)


@tool_registry.tool_set(
    {REVERT_SLIDES_TOOL_NAME},
    category='video',
    description='Restore a deck to a pre-edit snapshot version')
def _handle_revert_slides(task, tc, fn_name, tc_id, fn_args, rn,
                          round_entry, cfg, project_path,
                          project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_revert_slides_args',
                               {'fn_args': fn_args}, sanitize=True)

    def _mutate(deck_dir: str) -> dict:
        from lib.slides.versions import revert_deck
        return revert_deck(deck_dir, parsed['version'])

    return _run_slides_mutation(
        task, fn_name, tc_id, rn, round_entry, 'revert slides',
        parsed, 'revert', _mutate, version=parsed.get('version'))


def _load_video_revision_target(task_id: str, owner: int, scene_ref: str, *, job_level: bool = False):
    from lib.motion_video.engine import resolve_revision_parent
    params, workdir, error = resolve_revision_parent(task_id, owner)
    scenes: list = []
    scene_id = '_' if job_level else ''
    if not job_level and not error and workdir:
        try:
            with open(os.path.join(workdir, 'scenes.json'), encoding='utf-8') as f:
                scenes = json.load(f)
            scene_id = str(_rust_bridge.call(
                'handlers.resolve_scene_id',
                {'scene_ref': scene_ref, 'scenes': scenes},
                sanitize=True))
        except OSError:
            scenes = []
    return params, workdir, error, scenes, scene_id


@tool_registry.tool_set(
    {REVERT_VIDEO_TOOL_NAME},
    category='video',
    description='Restore a video scene to a pre-edit composition snapshot')
def _handle_revert_video(task, tc, fn_name, tc_id, fn_args, rn,
                         round_entry, cfg, project_path,
                         project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_revert_video_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        task_id, scene_ref, version = parsed['task_id'], parsed['scene_ref'], parsed['version']
        try:
            from lib.motion_video.engine import spawn_scene_revision
            owner = task_user_id(task)
            params, workdir, error, scenes, scene_id = _load_video_revision_target(
                task_id, owner, scene_ref)
            check = _rust_bridge.call(
                'handlers.build_video_revision_error',
                {'kind': 'revert', 'error': error or '', 'has_workdir': bool(workdir),
                 'task_id': task_id, 'scene_ref': scene_ref, 'scene_id': scene_id,
                 'scenes': scenes, 'has_composition': True},
                sanitize=True)
            if check.get('error'):
                result, badge = check['result'], check['badge']
            else:
                sub_id, _ = spawn_scene_revision(
                    task_id, scene_id, params, workdir, owner_user_id=owner,
                    instruction=str(version), op='revert')
                result = {
                    'ok': True, 'task_id': sub_id, 'edit_of': task_id,
                    'scene_id': scene_id, 'op': 'revert', 'version': version,
                    'poll': f'/api/v4/tasks/{sub_id}',
                    'file': f'/api/v4/motion/videos/{task_id}/file',
                    'note': 'The scene revert is running in the background: '
                            'the snapshot composition is restored, only that '
                            'scene is re-rendered, and the final video '
                            're-assembles at its original URL.'}
                badge = 'queued'
        except Exception as e:
            logger.error('[Produce] revert_video failed: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='revert video', track_background=True)


@tool_registry.tool_set(
    {EDIT_VIDEO_TOOL_NAME},
    category='video',
    description='Plain-language single-scene edit of a produced video')
def _handle_edit_video(task, tc, fn_name, tc_id, fn_args, rn,
                       round_entry, cfg, project_path,
                       project_enabled, all_tools=None):
    parsed = _rust_bridge.call('handlers.parse_edit_video_args',
                               {'fn_args': fn_args}, sanitize=True)
    if not parsed.get('valid'):
        result, badge = parsed['result'], parsed['badge']
    else:
        task_id, scene_ref = parsed['task_id'], parsed['scene_ref']
        op, style = parsed['op'], parsed['style']
        try:
            owner = task_user_id(task)
            params, workdir, error, scenes, scene_id = _load_video_revision_target(
                task_id, owner, scene_ref, job_level=bool(parsed['job_level']))
            has_comp = bool(workdir and scene_id and os.path.isfile(
                os.path.join(workdir, 'scenes', scene_id, 'index.html')))
            check = _rust_bridge.call(
                'handlers.build_video_revision_error',
                {'kind': 'edit', 'error': error or '', 'has_workdir': bool(workdir),
                 'task_id': task_id, 'scene_ref': scene_ref, 'scene_id': scene_id,
                 'scenes': scenes, 'has_composition': has_comp},
                sanitize=True)
            if check.get('error'):
                result, badge = check['result'], check['badge']
            else:
                from lib.motion_video.engine import spawn_scene_revision
                if parsed['model']:
                    params = dict(params, model=parsed['model'])
                sub_id, _ = spawn_scene_revision(
                    task_id, scene_id, params, workdir, owner_user_id=owner,
                    instruction=parsed['instruction_clipped'], op=op, style=style)
                lang = parsed['lang']
                note = str(_rust_bridge.call(
                    'handlers.edit_video_note', {'op': op, 'lang': lang}, sanitize=True))
                result = {
                    'ok': True, 'task_id': sub_id, 'edit_of': task_id,
                    'scene_id': scene_id, 'op': op, 'lang': lang,
                    'poll': f'/api/v4/tasks/{sub_id}',
                    'file': f'/api/v4/motion/videos/{task_id}/file',
                    'note': note}
                badge = 'queued'
        except Exception as e:
            logger.error('[Produce] edit_video failed: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='edit video', track_background=True)


@tool_registry.tool_set(
    {PRODUCE_RESEARCH_TOOL_NAME},
    category='video',
    description='High-level direction → scored novel research ideas')
def _handle_produce_research(task, tc, fn_name, tc_id, fn_args, rn,
                             round_entry, cfg, project_path,
                             project_enabled, all_tools=None):
    direction = str(fn_args.get('direction') or '').strip()
    if not direction:
        result, badge = {'ok': False, 'detail': 'direction is required'}, 'failed'
    else:
        try:
            from lib.research.api import produce_research
            from lib.research.contracts import normalize_research_request
            request = normalize_research_request(
                direction, lang=fn_args.get('lang'),
                n_ideas=fn_args.get('n_ideas'),
                seed_arxiv_ids=fn_args.get('seed_arxiv_ids'))
            started = produce_research(
                request.direction, lang=request.lang,
                n_ideas=request.n_ideas, conv_id=_task_conv_id(task),
                seed_arxiv_ids=(list(request.seed_arxiv_ids) or None),
                user_id=task_user_id(task))
            built = _rust_bridge.call(
                'handlers.build_produce_research_result',
                {'tid': started['task_id'], 'direction': request.direction,
                 'lang': request.lang, 'n_ideas': request.n_ideas,
                 'deduped': bool(started.get('deduped', False))},
                sanitize=True)
            result, badge = built['result'], built['badge']
        except Exception as e:
            logger.error('[Produce] failed to start research job: %s', e, exc_info=True)
            result, badge = {'ok': False, 'detail': str(e)}, 'failed'
    return _finish_produce_round(
        task, fn_name, tc_id, rn, round_entry, result, badge,
        title='research', track_background=True)

"""lib/motion_video/_scene_author.py — Per-scene composition author (Rust-backed prompts/tools/faults; thin agent loop I/O)."""

from __future__ import annotations

from dataclasses import dataclass
import logging
import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['AuthorPromptContext', 'author_scene',
           'prepare_author_prompt_context', 'scene_author_enabled',
           'prepare_parallel_author_dependencies',
           'SCENE_AUTHOR_TOOLS', 'is_transient_fault', 'load_draft',
           'save_draft', 'DRAFT_FILENAME']

_DEFAULT_TOKEN_BUDGET = 90000
_MAX_TOKENS_PER_ROUND = 8192
_TRANSIENT_ATTEMPTS = 3
_TRANSIENT_BACKOFF_S = 2.0

DRAFT_SUBDIR = '.tofu-draft'
DRAFT_FILENAME = os.path.join(DRAFT_SUBDIR, 'composition.html')

_ENV_OFF = ('0', 'false', 'no', 'off')
_ENV_ON = ('1', 'true', 'yes', 'on')


def _scene_author_tools() -> list[dict]:
    return list(_rust_call('motion_scene_author_tools', {}))


def __getattr__(name: str):
    if name == 'SCENE_AUTHOR_TOOLS':
        return _scene_author_tools()
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def is_transient_fault(exc: BaseException) -> bool:
    """True when ``exc`` is an infrastructure fault worth RETRYING."""
    return bool(_rust_call('motion_scene_author_is_transient_fault', {
        'exc_type_name': type(exc).__name__,
        'mro_names': [getattr(cls, '__name__', '') for cls in type(exc).__mro__],
        'exc_str': str(exc),
    }))


def scene_author_enabled(task: dict | None = None) -> bool:
    """True when per-scene authoring is switched on for this job."""
    if isinstance(task, dict) and task.get('scene_author') is not None:
        return bool(task['scene_author'])
    env = os.environ.get('TOFU_MOTION_SCENE_AUTHOR', '').strip().lower()
    if env in _ENV_OFF:
        return False
    if env in _ENV_ON:
        return True
    return True


def _read_guide(name: str, limit: int = 12000) -> str:
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'guide', name)
    try:
        with open(path, encoding='utf-8') as f:
            return f.read()[:limit]
    except OSError as e:
        logger.warning('[SceneAuthor] cannot read guide %s: %s', name, e)
        return ''


def save_draft(scene_dir: str, html: str) -> None:
    """Persist the best composition written so far, gate-passing or not."""
    if not html:
        return
    path = os.path.join(scene_dir, DRAFT_FILENAME)
    try:
        from lib.json_store import write_text_atomic
        write_text_atomic(path, html)
    except OSError as e:
        logger.warning('[SceneAuthor] cannot save draft to %s: %s', path, e)


def load_draft(scene_dir: str, duration: float) -> str:
    """The persisted draft for this scene iff it matches ``duration``."""
    path = os.path.join(scene_dir, DRAFT_FILENAME)
    try:
        with open(path, encoding='utf-8') as f:
            html = f.read()
    except OSError as _e:
        logger.debug('[SceneAuthor] no draft at %s (%s)', path, _e)
        return ''
    if not _rust_call('motion_scene_author_check_draft_duration', {
        'html': html,
        'duration': float(duration),
    }):
        return ''
    return html


def clear_draft(scene_dir: str) -> None:
    """Remove the draft once its composition has passed the gate."""
    path = os.path.join(scene_dir, DRAFT_FILENAME)
    try:
        if os.path.isfile(path):
            os.unlink(path)
    except OSError as e:
        logger.debug('[SceneAuthor] cannot clear draft %s: %s', path, e)


def _aspect_ratio_for(width: int, height: int) -> str:
    """Nearest supported aspect-ratio token for a requested pixel size."""
    return str(_rust_call('motion_scene_author_aspect_ratio_for', {
        'width': int(width),
        'height': int(height),
    }))


def _generate_scene_asset(prompt: str, scene_dir: str, *, width: int = 1024,
                          height: int = 1024) -> str:
    """Generate an image, store it in the library, link it into the scene."""
    from lib.image_gen import generate_image
    from lib.motion_video._assets import materialise, store_bytes

    ar = _aspect_ratio_for(width, height)
    res = generate_image(prompt, aspect_ratio=ar,
                         resolution='2K' if max(width, height) > 1280 else '1K')
    if not res.get('ok'):
        raise RuntimeError(res.get('error') or 'image generation failed')
    import base64
    raw = base64.b64decode(res['image_b64'])
    mime = (res.get('mime_type') or 'image/png').lower()
    suffix = {'image/png': '.png', 'image/jpeg': '.jpg', 'image/webp': '.webp'}\
        .get(mime, '.png')
    lib_path = store_bytes(raw, suffix=suffix)
    rel, tier = materialise(lib_path, scene_dir)
    logger.info('[SceneAuthor] generated asset %s (%d bytes, %s) for %s',
                rel, len(raw), tier, scene_dir)
    return rel


def _full_gate(html: str, scene_dir: str, *, abort_event=None,
               scene: dict | None = None,
               advisory: bool = False) -> list[str]:
    """Regex gate + the THREE REAL gates (lint / validate / inspect)."""
    from lib.motion_video._gates import check_composition_html, check_text_fidelity

    errors = list(check_composition_html(html))
    if scene is not None:
        errors += list(check_text_fidelity(html, scene))
    try:
        from lib.motion_video._assets import verify_asset_refs
        errors += list(verify_asset_refs(html, scene_dir))
    except Exception as e:
        logger.warning('[SceneAuthor] asset-ref check crashed: %s', e,
                       exc_info=True)
    try:
        from lib.motion_video._fonts import undeclared_font_families
        for fam in undeclared_font_families(html):
            errors.append(
                f'font-family {fam!r} is neither declared with an @font-face '
                f'in this document nor auto-resolved by the renderer — naming '
                f'an absent face does NOT get you that face, it silently '
                f'falls back to whatever the host has. Either declare it from '
                f'a stored font asset or name one the renderer resolves.')
    except Exception as e:
        logger.warning('[SceneAuthor] font-family check crashed: %s', e,
                       exc_info=True)
    if errors:
        return errors
    fill: list[str] = []
    if advisory:
        try:
            from lib.motion_video._fill import check_composition_fill
            fill = list(check_composition_fill(html))
        except Exception as e:
            logger.warning('[SceneAuthor] fill gate crashed: %s', e,
                           exc_info=True)
        try:
            from lib.motion_video._quality import asset_floor_findings
            fill += list(asset_floor_findings(scene or {}, html, scene_dir,
                                              mode='authored'))
        except Exception as e:
            logger.warning('[SceneAuthor] asset floor crashed: %s', e,
                           exc_info=True)
        try:
            from lib.motion_video._fonts import cjk_fallback_findings
            fill += list(cjk_fallback_findings(html, scene_dir))
        except Exception as e:
            logger.warning('[SceneAuthor] cjk fallback check crashed: %s', e,
                           exc_info=True)
    try:
        from lib.motion_video._render import check_project, is_infra_category
        with open(os.path.join(scene_dir, 'index.html'), 'w',
                  encoding='utf-8') as f:
            f.write(html)
        res = check_project(scene_dir, abort_event=abort_event)
    except Exception as e:
        logger.warning('[SceneAuthor] real gates unavailable: %s', e)
        return fill
    if is_infra_category(res.get('category')):
        logger.info('[SceneAuthor] real gates skipped (%s)', res.get('category'))
        return fill
    out = [str(e) for e in res.get('errors', [])]
    out += [f'{h}' for h in res.get('fix_hints', []) if h]
    return out + fill


def _shared_scene_prompt_prefix(*, width: int, height: int,
                                total_scenes: int, contract: str,
                                craft: str, skeleton: str) -> str:
    """Return the immutable film contract before any scene-specific bytes."""
    return str(_rust_call('motion_scene_author_shared_prompt_prefix', {
        'width': int(width),
        'height': int(height),
        'total_scenes': int(total_scenes),
        'contract': str(contract or ''),
        'craft': str(craft or ''),
        'skeleton': str(skeleton or ''),
    }))


@dataclass(frozen=True, slots=True)
class AuthorPromptContext:
    """Immutable scene-author text shared by every scene in one film."""

    width: int
    height: int
    total_scenes: int
    shared_prefix: str


def prepare_author_prompt_context(*, width: int, height: int,
                                  total_scenes: int) -> AuthorPromptContext:
    """Read and format the film-wide author contract exactly once."""
    contract = _read_guide('COMPOSITION_CONTRACT.md')
    craft = _read_guide('MOTION_CRAFT.md')
    skeleton = _read_guide('skeleton.html', limit=6000)
    return AuthorPromptContext(
        width=width, height=height, total_scenes=total_scenes,
        shared_prefix=_shared_scene_prompt_prefix(
            width=width, height=height, total_scenes=total_scenes,
            contract=contract, craft=craft, skeleton=skeleton))


def prepare_parallel_author_dependencies(*, theme=None,
                                         needs_craft: bool = False) -> bool:
    """Prewarm shared mutable stores before scene-author threads start."""
    ready = True
    if needs_craft:
        try:
            from lib.motion_video._craft import ensure_craft_corpus
            ready = bool(ensure_craft_corpus()) and ready
        except Exception as e:
            logger.warning('[SceneAuthor] craft prewarm failed: %s', e,
                           exc_info=True)
            ready = False

    if theme is not None:
        try:
            from lib.design_sys.fonts import ensure_font, get_font
            requested: set[tuple[str, int]] = set()
            for role in ('display', 'body', 'latin'):
                face = get_font(theme.fonts.get(role, ''))
                if face is None:
                    continue
                requested.update((face.id, source.weight)
                                 for source in face.sources)
            for font_id, weight in sorted(requested):
                if not ensure_font(font_id, weight):
                    ready = False
        except Exception as e:
            logger.warning('[SceneAuthor] theme font prewarm failed: %s', e,
                           exc_info=True)
            ready = False
    else:
        try:
            from lib.motion_video._fonts import ensure_cjk_sans
            ready = bool(ensure_cjk_sans()) and ready
        except Exception as e:
            logger.warning('[SceneAuthor] CJK font prewarm failed: %s', e,
                           exc_info=True)
            ready = False
    return ready


def _validated_author_prompt_context(
        prompt_context: AuthorPromptContext, *, width: int, height: int,
        total_scenes: int) -> AuthorPromptContext:
    if not isinstance(prompt_context, AuthorPromptContext):
        raise TypeError('prompt_context must be AuthorPromptContext')
    actual = (prompt_context.width, prompt_context.height,
              prompt_context.total_scenes)
    expected = (width, height, total_scenes)
    if actual != expected:
        raise ValueError(
            'prompt_context geometry/scene count mismatch: '
            f'expected {expected}, got {actual}')
    return prompt_context


def _build_prompt(scene: dict, *, width: int, height: int, duration: float,
                  scene_index: int, total_scenes: int,
                  font_rel: str = '', theme=None,
                  font_rels: dict | None = None,
                  prompt_context: AuthorPromptContext | None = None) -> str:
    if prompt_context is None:
        prompt_context = prepare_author_prompt_context(
            width=width, height=height, total_scenes=total_scenes)
    else:
        prompt_context = _validated_author_prompt_context(
            prompt_context, width=width, height=height,
            total_scenes=total_scenes)
    shared_prefix = prompt_context.shared_prefix
    from lib.motion_video._creative_plan import normalise_scene_plan
    normalise_scene_plan(scene, scene_index, total_scenes)

    ref_body = None
    bp = str(scene.get('blueprint') or '').strip()
    if bp:
        try:
            from lib.motion_video._craft import craft_reference
            ref = craft_reference(bp, max_bytes=9000)
            if ref.startswith('# craft reference:'):
                ref_body = ref
        except Exception as exc:
            logger.debug('[SceneAuthor] craft blueprint lookup failed (%s): %s',
                         bp, exc)

    theme_block = None
    if theme is not None and font_rels:
        from lib.design_sys.fonts import font_face_block, get_font
        from lib.design_sys.themes import theme_prompt_block
        faces = []
        for role in ('display', 'body', 'latin'):
            face = get_font(theme.fonts.get(role, ''))
            if face is not None and any(k[0] == face.id for k in font_rels):
                faces.append(face)
        css = font_face_block(faces, rel_paths=font_rels)
        body_fam = get_font(theme.fonts.get('body', ''))
        staged_ids = {f.id for f in faces}
        theme_css = theme_prompt_block(theme, for_video=True,
                                       staged_font_ids=staged_ids)
        theme_block = {
            'theme_css': theme_css,
            'font_css': css,
            'body_family': body_fam.family if body_fam else '',
        }

    index = ''
    if scene.get('allow_craft_browse'):
        try:
            from lib.motion_video._craft import craft_index
            index = craft_index()
        except Exception as e:
            logger.warning('[SceneAuthor] craft index unavailable: %s', e)
            index = ''

    res = _rust_call('motion_scene_author_build_prompt', {
        'scene': scene if isinstance(scene, dict) else {},
        'shared_prefix': shared_prefix,
        'duration': float(duration),
        'scene_index': int(scene_index),
        'total_scenes': int(total_scenes),
        'font_rel': str(font_rel or ''),
        'theme_block': theme_block,
        'craft_index': index,
        'reference_body': ref_body,
    })
    if isinstance(scene, dict) and isinstance(res.get('scene'), dict):
        scene.update(res['scene'])
    return str(res.get('prompt') or '')


def author_scene(scene: dict, scene_dir: str, *, width: int, height: int,
                 duration: float, scene_index: int, total_scenes: int,
                 token_budget: int | None = None,
                 model: str | None = None,
                 abort_event=None,
                 theme=None,
                 prompt_context: AuthorPromptContext | None = None,
                 extra_findings: list | None = None,
                 edit_instruction: str | None = None,
                 transient_attempts: int = _TRANSIENT_ATTEMPTS) -> dict:
    """Author one scene's composition with a naturally completing agent loop."""
    import time as _time

    from lib.agent_loop.agent_loop import AbortSignal
    from lib.motion_video._template import render_scene_html

    token_budget = (_DEFAULT_TOKEN_BUDGET if not token_budget
                    else int(token_budget))
    from lib.motion_video._creative_plan import normalise_scene_plan
    normalise_scene_plan(scene, scene_index, total_scenes)
    planned_craft = ([str(scene.get("blueprint"))]
                     if scene.get("blueprint") else [])

    def _fallback(detail: str, *, rounds: int = 0, tokens: int = 0) -> dict:
        logger.info('[SceneAuthor] %s → template fallback (%s)',
                    scene.get('id'), detail)
        return {'ok': True, 'mode': 'template', 'rounds': rounds,
                'tokens': tokens, 'detail': detail,
                'craft_reads': list(planned_craft),
                'html': render_scene_html(scene, width=width, height=height,
                                          duration=duration,
                                          scene_index=scene_index,
                                          total_scenes=total_scenes,
                                          theme=theme)}

    abort = (AbortSignal.from_event(abort_event) if abort_event is not None
             else AbortSignal.never())
    if abort.aborted:
        return _fallback('aborted before authoring')

    resumed = load_draft(scene_dir, duration)
    force_loop = bool(extra_findings) or bool(
        edit_instruction and str(edit_instruction).strip())
    if resumed and extra_findings:
        logger.info('[SceneAuthor] %s draft enters QA repair (%d aesthetic '
                    'finding(s)) — skipping the zero-spend adoption',
                    scene.get('id'), len(extra_findings))
    elif resumed and force_loop:
        logger.info('[SceneAuthor] %s draft enters instruction edit — '
                    'skipping the zero-spend adoption', scene.get('id'))
    elif resumed:
        logger.info('[SceneAuthor] %s resuming from a %d-char draft',
                    scene.get('id'), len(resumed))
        try:
            pending = _full_gate(resumed, scene_dir, abort_event=abort_event,
                                 scene=scene, advisory=True)
        except Exception as e:
            logger.warning('[SceneAuthor] %s draft pre-check crashed: %s',
                           scene.get('id'), e, exc_info=True)
            pending = ['draft pre-check crashed']
        if not pending:
            clear_draft(scene_dir)
            logger.info('[SceneAuthor] %s adopted its persisted draft — it '
                        'passes the gate as written (0 rounds, 0 tokens)',
                        scene.get('id'))
            return {'ok': True, 'mode': 'authored', 'html': resumed,
                    'craft_reads': list(planned_craft),
                    'rounds': 0, 'tokens': 0, 'detail': 'adopted draft'}
        logger.info('[SceneAuthor] %s draft NOT adopted (%d finding(s), e.g. '
                    '%.120s) — entering the repair loop with it as the seed',
                    scene.get('id'), len(pending), pending[0])

    try:
        if prompt_context is None:
            prompt_context = prepare_author_prompt_context(
                width=width, height=height, total_scenes=total_scenes)
        else:
            prompt_context = _validated_author_prompt_context(
                prompt_context, width=width, height=height,
                total_scenes=total_scenes)
    except Exception as e:
        logger.warning('[SceneAuthor] %s prompt context failed: %s',
                       scene.get('id'), e, exc_info=True)
        return _fallback(f'prompt context failed: {e}')

    attempts = max(1, int(transient_attempts))
    total_tokens = 0
    last_transient = ''
    for attempt in range(1, attempts + 1):
        res = _author_once(
            scene, scene_dir, width=width, height=height, duration=duration,
            scene_index=scene_index, total_scenes=total_scenes,
            token_budget=token_budget, model=model,
            abort=abort, abort_event=abort_event, seed_html=resumed,
            theme=theme, prompt_context=prompt_context,
            extra_findings=extra_findings,
            edit_instruction=edit_instruction)
        total_tokens += res['tokens']

        if res['outcome'] == 'authored':
            clear_draft(scene_dir)
            logger.info('[SceneAuthor] %s authored in %d round(s), %d tokens'
                        '%s', scene.get('id'), res['rounds'], total_tokens,
                        f' (attempt {attempt})' if attempt > 1 else '')
            return {'ok': True, 'mode': 'authored', 'html': res['html'],
                    'rounds': res['rounds'], 'tokens': total_tokens,
                    'craft_reads': list(dict.fromkeys(
                        planned_craft + list(res.get('craft_reads') or []))),
                    'detail': ''}

        if res['html']:
            resumed = res['html']
            save_draft(scene_dir, res['html'])

        if res['outcome'] == 'transient' and attempt < attempts \
                and not abort.aborted:
            last_transient = res['detail']
            delay = _TRANSIENT_BACKOFF_S * (2 ** (attempt - 1))
            logger.warning(
                '[SceneAuthor] %s attempt %d/%d hit a TRANSIENT fault (%s) — '
                'retrying in %.1fs; %d chars of work kept as a draft',
                scene.get('id'), attempt, attempts, res['detail'][:120],
                delay, len(res['html'] or ''))
            if abort_event is not None:
                abort_event.wait(delay)
            else:
                _time.sleep(delay)
            if abort.aborted:
                return _fallback('aborted during transient backoff',
                                 rounds=res['rounds'], tokens=total_tokens)
            continue

        if res['outcome'] == 'transient':
            return _fallback(
                f'transient fault persisted across {attempts} attempt(s): '
                f'{res["detail"][:160]}',
                rounds=res['rounds'], tokens=total_tokens)
        detail = res['detail']
        if last_transient:
            detail += f' (an earlier attempt also hit: {last_transient[:80]})'
        return _fallback(detail, rounds=res['rounds'], tokens=total_tokens)

    return _fallback('author loop exhausted its attempts',
                     tokens=total_tokens)


def _author_once(scene: dict, scene_dir: str, *, width: int, height: int,
                 duration: float, scene_index: int, total_scenes: int,
                 token_budget: int, model: str | None,
                 abort, abort_event, seed_html: str = '', theme=None,
                 prompt_context: AuthorPromptContext | None = None,
                 extra_findings: list | None = None,
                 edit_instruction: str | None = None) -> dict:
    """ONE attempt of the author loop."""
    import json as _json

    from lib.agent_loop.agent_loop import AbortSignal, run_agent_loop

    state = {'html': seed_html, 'tokens': 0, 'gate_ok': False,
             'craft_reads': ([str(scene.get('blueprint'))]
                             if scene.get('blueprint') else [])}
    font_rel = ''
    font_rels: dict = {}
    try:
        from lib.motion_video._runtime_assets import ensure_gsap
        ensure_gsap(scene_dir)
    except Exception as e:
        logger.warning('[SceneAuthor] could not stage GSAP: %s', e)
    if theme is not None:
        try:
            from lib.design_sys.fonts import (get_font,
                                              stage_font_into_scene)
            for role in ('display', 'body', 'latin'):
                face = get_font(theme.fonts.get(role, ''))
                if face is None:
                    continue
                for src in face.sources:
                    rel = stage_font_into_scene(scene_dir, face.id,
                                                src.weight)
                    if rel:
                        font_rels[(face.id, src.weight)] = rel
        except Exception as e:
            logger.warning('[SceneAuthor] theme font staging failed: %s', e)
            font_rels = {}
    if not font_rels:
        try:
            from lib.motion_video._assets import materialise
            from lib.motion_video._fonts import ensure_cjk_sans
            font_path = ensure_cjk_sans()
            if font_path:
                font_rel, _tier = materialise(
                    font_path, scene_dir,
                    name='cjk-sans' + os.path.splitext(font_path)[1])
        except Exception as e:
            logger.warning('[SceneAuthor] could not stage the CJK sans face: %s', e)
    if scene.get('allow_craft_browse'):
        try:
            from lib.motion_video._craft import ensure_craft_corpus
            ensure_craft_corpus()
        except Exception as e:
            logger.warning('[SceneAuthor] craft corpus unavailable: %s', e)
    prompt = _build_prompt(scene, width=width, height=height,
                           duration=duration, scene_index=scene_index,
                           total_scenes=total_scenes, font_rel=font_rel,
                           theme=theme, font_rels=font_rels,
                           prompt_context=prompt_context)
    pending = (
        _full_gate(seed_html, scene_dir, abort_event=abort_event,
                   scene=scene, advisory=True)
        if seed_html else []
    )
    if seed_html or extra_findings:
        prompt = str(_rust_call('motion_scene_author_append_seed_and_qa', {
            'base_prompt': prompt,
            'seed_html': str(seed_html or ''),
            'pending': [str(e) for e in pending],
            'extra_findings': [str(f) for f in (extra_findings or [])],
            'edit_instruction': str(edit_instruction or ''),
        }))
    messages = [{'role': 'user', 'content': prompt}]
    from lib.production.llm_policy import (
        production_llm_dispatch_kwargs,
        production_llm_max_429_attempts,
    )
    max_429_attempts = production_llm_max_429_attempts()

    def _dispatch(rnd, tools):
        from lib.llm_dispatch.api import dispatch_chat
        content, usage = dispatch_chat(
            messages, max_tokens=_MAX_TOKENS_PER_ROUND, temperature=0.3,
            tools=tools, prefer_model=model,
            strict_model=bool(model),
            **production_llm_dispatch_kwargs(
                abort_check=combined.is_set,
                max_429_attempts=max_429_attempts),
            log_prefix=f'[SceneAuthor:{scene.get("id")}:R{rnd}]')
        tool_calls = []
        if isinstance(usage, dict):
            state['tokens'] += int(usage.get('total_tokens') or 0)
            tool_calls = usage.get('_tool_calls') or []
        msg = {'role': 'assistant', 'content': content or None,
               'tool_calls': tool_calls}
        return msg, None, usage

    def _on_round(rnd, msg, finish, usage):
        if state['tokens'] > token_budget:
            logger.warning('[SceneAuthor] %s hit the %d-token budget (%d used)'
                           ' — stopping (work so far is kept)',
                           scene.get('id'), token_budget, state['tokens'])
            state['budget_exhausted'] = True

    def _on_tool_round(rnd, msg):
        messages.append(msg)

    def _reply(tc_id: str, payload) -> None:
        messages.append({'role': 'tool', 'tool_call_id': tc_id,
                         'content': payload if isinstance(payload, str)
                         else _json.dumps(payload, ensure_ascii=False)})

    def _execute(rnd, tc):
        fn = tc.get('function') or {}
        name = fn.get('name') or ''
        tc_id = tc.get('id', '')
        try:
            args = _json.loads(fn.get('arguments') or '{}')
        except (_json.JSONDecodeError, TypeError) as e:
            _reply(tc_id, f'Invalid JSON arguments: {e}')
            return
        if not isinstance(args, dict):
            args = {}

        if name == 'write_composition':
            html = str(args.get('html') or '')
            if len(html) < 200:
                _reply(tc_id, 'Rejected: that is not a complete HTML document.')
                return
            state['html'] = html
            save_draft(scene_dir, html)
            errors = _full_gate(html, scene_dir, abort_event=abort_event,
                                scene=scene, advisory=True)
            state['gate_ok'] = not errors
            _reply(tc_id, {'written_chars': len(html),
                           'gate_errors': errors[:8],
                           'passes_gate': not errors})
        elif name == 'composition_check':
            if not state['html']:
                _reply(tc_id, 'Nothing written yet — call write_composition first.')
                return
            errors = _full_gate(state['html'], scene_dir,
                                abort_event=abort_event, scene=scene,
                                advisory=True)
            state['gate_ok'] = not errors
            _reply(tc_id, {'gate_errors': errors[:8], 'passes_gate': not errors})
        elif name == 'web_search':
            query = str(args.get('query') or '').strip()
            if not query:
                _reply(tc_id, 'Error: query is required')
                return
            try:
                from lib.tasks_pkg.handlers.search._core import _web_search_one
                results, _diag, _eb, _v = _web_search_one(
                    query, str(scene.get('text') or ''), '', vertical='off')
                from tofu_search.search import format_search_for_tool_response
                _reply(tc_id, format_search_for_tool_response(
                    results, query=query)[:12000])
            except Exception as e:
                logger.warning('[SceneAuthor] web_search failed: %s', e)
                _reply(tc_id, f'Search failed: {e}')
        elif name == 'generate_asset':
            prompt_str = str(args.get('prompt') or '').strip()
            if not prompt_str:
                _reply(tc_id, 'Error: prompt is required')
                return
            try:
                w = int(args.get('width') or 1024)
                h = int(args.get('height') or 1024)
            except (TypeError, ValueError) as e:
                logger.debug('[SceneAuthor] bad width/height (%s) — using 1024x1024', e)
                w = h = 1024
            try:
                rel = _generate_scene_asset(prompt_str, scene_dir, width=w, height=h)
            except Exception as e:
                logger.warning('[SceneAuthor] generate_asset failed: %s', e)
                _reply(tc_id, f'Asset generation failed ({e}). Continue '
                              f'without it — do NOT reference a file that '
                              f'was not created.')
                return
            state.setdefault('assets', []).append(rel)
            _reply(tc_id, {
                'path': rel,
                'usage': f'<img src="{rel}"> or background-image: url(\'{rel}\')',
                'note': 'stored on disk and scene-local; safe to reference'})
        elif name == 'fetch_url':
            url = str(args.get('url') or '').strip()
            if not url:
                _reply(tc_id, 'Error: url is required')
                return
            try:
                from lib.tasks_pkg.handlers.search._core import _fetch_url_one
                got = _fetch_url_one(url, str(scene.get('text') or ''),
                                     fetch_reason='scene asset')
                _reply(tc_id, (got.get('page_content')
                               or f'Failed to fetch {url}')[:12000])
            except Exception as e:
                logger.warning('[SceneAuthor] fetch_url failed: %s', e)
                _reply(tc_id, f'Fetch failed: {e}')
        elif name == 'craft_reference':
            from lib.motion_video._craft import craft_reference
            ref = str(args.get('name') or '').strip()
            if not ref:
                _reply(tc_id, 'Error: name is required')
                return
            body = craft_reference(ref)
            state.setdefault('craft_reads', []).append(ref)
            _reply(tc_id, body)
        else:
            _reply(tc_id, f'Unknown tool {name!r}')

    combined = AbortSignal(
        lambda: abort.aborted or bool(state.get('budget_exhausted')))

    rounds = 0
    try:
        outcome = run_agent_loop(
            abort=combined,
            round_tools=_scene_author_tools(), dispatch=_dispatch,
            execute_tool=_execute, on_round_result=_on_round,
            on_tool_round=_on_tool_round)
        rounds = outcome.rounds
    except Exception as e:
        from lib.llm.llm_errors import AbortedError
        if abort.aborted or isinstance(e, AbortedError):
            return {'outcome': 'aborted', 'html': state['html'],
                    'rounds': rounds, 'tokens': state['tokens'],
                    'craft_reads': list(state.get('craft_reads') or []),
                    'detail': 'aborted during author dispatch'}
        kind = 'transient' if is_transient_fault(e) else 'quality'
        logger.log(
            logging.WARNING if kind == 'transient' else logging.ERROR,
            '[SceneAuthor] %s loop raised (%s): %s', scene.get('id'), kind, e,
            exc_info=(kind != 'transient'))
        return {'outcome': kind, 'html': state['html'], 'rounds': rounds,
                'tokens': state['tokens'],
                'craft_reads': list(state.get('craft_reads') or []),
                'detail': f'author loop error: {type(e).__name__}: {e}'}

    if abort.aborted:
        return {'outcome': 'aborted', 'html': state['html'], 'rounds': rounds,
                'tokens': state['tokens'],
                'craft_reads': list(state.get('craft_reads') or []),
                'detail': 'aborted during authoring'}
    if not state['html']:
        return {'outcome': 'quality', 'html': '', 'rounds': rounds,
                'tokens': state['tokens'],
                'craft_reads': list(state.get('craft_reads') or []),
                'detail': 'author wrote no composition'}
    errors = _full_gate(state['html'], scene_dir, abort_event=abort_event,
                        scene=scene)
    if errors:
        return {'outcome': 'quality', 'html': state['html'], 'rounds': rounds,
                'tokens': state['tokens'],
                'craft_reads': list(state.get('craft_reads') or []),
                'detail': ('authored composition still fails the static gate: '
                           + '; '.join(str(e) for e in errors[:3]))}
    return {'outcome': 'authored', 'html': state['html'], 'rounds': rounds,
            'tokens': state['tokens'],
            'craft_reads': list(state.get('craft_reads') or []), 'detail': ''}

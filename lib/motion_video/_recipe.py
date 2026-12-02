"""lib/motion_video/_recipe.py — Topic -> scenes.json front-half (Rust-backed prompt/parse/scoring; thin search/LLM/TTS I/O)."""

from __future__ import annotations

import json
import os

from lib.log import get_logger
from lib.production.contracts import normalise_creative_mode
from lib.production.llm_policy import (
    context_abort_check,
    production_llm_dispatch_kwargs,
    production_llm_max_429_attempts,
)
from lib.production.research import (
    RESEARCH_RESUME_TTL_S,
    current_fact_errors,
    evidence_checkpoint_version,
    format_research_cards,
    gate_research_bundle,
    research_topic,
    summarise_current_signals,
)
from lib.production.stages import Stage, StageAborted
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['build_scenes_from_topic', 'RESEARCH', 'SCRIPT', 'TIMELINE',
           'video_recipe_stages', 'script_stage_for_source',
           'normalise_assets', 'ASSET_ROLES', 'ASSET_ROLES_REQUIRING_FILE']

_DEFAULT_MAX_SCENES = 8
_MIN_SCENE_S = 2.5
_MAX_SCENE_S = 15.0
_FALLBACK_CHARS_PER_SECOND = 4.2
_RESEARCH_CHECKPOINT_VERSION = evidence_checkpoint_version(freshness='week')
_SCRIPT_CHECKPOINT_VERSION = 'motion-script-v3'
_DIRECTOR_LENSES = (
    ('evidence-motion',
     'Use native data/diagram animation and evidence-led compositions when '
     'facts support them; make every motion communicate a relationship.'),
    ('documentary-multimodal',
     'Use a documentary rhythm with purposeful stock video/GIF/web captures, '
     'spatial continuity, and contrast between live media and native graphics.'),
)
_VISUAL_MODALITIES = (
    'generated-still', 'stock-video', 'stock-gif', 'web-capture',
    'native-data', 'native-diagram', 'kinetic-type', 'hybrid',
)
ASSET_ROLES = ('subject', 'diagram', 'background')
ASSET_ROLES_REQUIRING_FILE = ('subject', 'diagram')
_MAX_ASSET_PROMPT = 1200
_SOURCES_CARD_S = 3.5


# ── Seams (monkeypatchable) ───────────────────────────────

def _web_search(query: str, *, user_question: str = '', freshness: str = '',
                max_results: int = 12, deepen: bool = False):
    """Run one web search through the tofu-search service. Returns results."""
    from lib.search.search_runtime import ensure_search_runtime
    search_runtime = ensure_search_runtime()
    return search_runtime.perform_web_search(
        query, user_question=user_question, freshness=freshness,
        max_results=max_results, deepen=deepen)


def _llm_chat(messages, **kwargs):
    """Non-streaming LLM call through the dispatcher. Returns (content, usage)."""
    from lib.llm_dispatch.api import dispatch_chat
    return dispatch_chat(messages, **kwargs)


def _source_beats_agent_call(messages, **kwargs):
    """One structured authoring round through the shared Tofu Agent chassis."""
    from lib.agent_loop.agent_loop import AbortSignal, run_agent_loop
    from lib.llm_dispatch.api import dispatch_stream
    from lib.llm.stream_result import require_verified_provider_stream_result
    from lib.llm.llm_errors import AbortedError

    content = []
    result = None

    def dispatch(_round, _tools):
        nonlocal result
        result = require_verified_provider_stream_result(dispatch_stream(
            messages, tools=[], on_content=content.append,
            on_attempt_restart=lambda *_args, **_kwargs: content.clear(), **kwargs),
            context='motion source beats')
        return result

    def reject_tool(_round, _call):
        raise ValueError('source beats requested an ungranted tool')

    outcome = run_agent_loop(
        abort=AbortSignal.from_callback(kwargs.get('abort_check')),
        round_tools=[], dispatch=dispatch, execute_tool=reject_tool,
        before_round=lambda round_index: 'structured round limit' if round_index else None)
    if outcome.aborted:
        raise AbortedError('source-beat Agent aborted')
    if not outcome.completed or result is None:
        raise ValueError('source-beat Agent did not complete')
    return ''.join(content), result.usage


def _raise_if_script_aborted(ctx: dict, where: str) -> None:
    abort_check = context_abort_check(ctx)
    if abort_check is not None and abort_check():
        raise StageAborted(f'aborted {where} script dispatch')


def _tts_durations(scenes: list[dict], out_dir: str, *, voice=None, speed=None,
                   alignment: str = 'loose', abort_event=None,
                   owner_user_id: int | None = None,
                   tenant_id: str | None = None) -> dict:
    """Synthesize per-scene narration + return the alignment manifest."""
    from lib import motion_video as mv
    return mv.synthesize_scene_narrations(
        scenes, out_dir, voice=voice, speed=speed, alignment=alignment,
        abort_event=abort_event, owner_user_id=owner_user_id,
        tenant_id=tenant_id)


# ── Pure helpers (Rust-backed) ────────────────────────────

def normalise_assets(raw) -> list[dict]:
    """Validate a beat's ``assets`` array into ``[{'role', 'prompt', ...}]``."""
    return list(_rust_call('motion_recipe_normalise_assets', {'raw': raw}))


def _cards_from_results(results) -> list[dict]:
    """Turn web-search results into fact cards {point, url, title}."""
    return list(_rust_call('motion_recipe_cards_from_results', {
        'results': list(results or []),
    }))


# ── Stage: research ───────────────────────────────────────

def _run_research(ctx: dict) -> dict:
    topic = ctx['topic']

    def _search(query: str, **kwargs):
        import inspect
        params = inspect.signature(_web_search).parameters.values()
        supports_kwargs = any(p.kind == inspect.Parameter.VAR_KEYWORD
                              for p in params)
        names = {p.name for p in params}
        common = {
            'user_question': kwargs.get('user_question', topic),
            'freshness': kwargs.get('freshness', ''),
        }
        if supports_kwargs or {'max_results', 'deepen'} <= names:
            common.update({
                'max_results': kwargs.get('max_results', 12),
                'deepen': kwargs.get('deepen', False),
            })
        return _web_search(query, **common)

    return research_topic(
        topic, max_cards=18, current_freshness='week',
        fallback_unfiltered_current=True, search_fn=_search)


def _gate_research(ctx: dict, artifact: dict) -> list:
    return gate_research_bundle(artifact)


RESEARCH = Stage(
    'research', _run_research, gate=_gate_research, retry=1,
    resume_ttl_s=RESEARCH_RESUME_TTL_S,
    checkpoint_version=_RESEARCH_CHECKPOINT_VERSION)


# ── Stage: script ─────────────────────────────────────────

def _build_script_prompt(topic: str, cards: list[dict], *, lang: str,
                         max_scenes: int, research: dict | None = None,
                         gate_feedback: list | None = None) -> str:
    import datetime
    research = dict(research or {})
    research.setdefault('cards', cards)
    today = (str(research.get('as_of') or '')[:10]
             or datetime.date.today().isoformat())
    numbered = format_research_cards(research)
    signals = (research.get('current_signals')
               or summarise_current_signals(cards))
    return str(_rust_call('motion_recipe_build_script_prompt', {
        'topic': str(topic or ''),
        'numbered': numbered,
        'signals': signals if isinstance(signals, dict) else {},
        'today': today,
        'lang': str(lang or 'zh'),
        'max_scenes': int(max_scenes),
        'gate_feedback': [str(item) for item in (gate_feedback or [])],
    }))


def _parse_script(content: str) -> dict:
    return dict(_rust_call('motion_recipe_parse_script', {'content': str(content or '')}))


def _sources_line(cards: list[dict], lang: str) -> str:
    return str(_rust_call('motion_recipe_sources_line', {
        'cards': list(cards or []),
        'lang': str(lang or 'zh'),
    }))


def _normalise_visual_modality(value, *, assets: list, media: list) -> str:
    return str(_rust_call('motion_recipe_normalise_visual_modality', {
        'value': value,
        'assets': list(assets or []),
        'media': list(media or []),
    }))


def _script_candidate(raw: dict, *, topic: str, lang: str, research: dict,
                      max_scenes: int, usage: dict) -> dict:
    """Normalize one script draft into the checkpointed beat contract."""
    return dict(_rust_call('motion_recipe_script_candidate', {
        'raw': raw if isinstance(raw, dict) else {},
        'topic': str(topic or ''),
        'lang': str(lang or 'zh'),
        'research': research if isinstance(research, dict) else {},
        'max_scenes': int(max_scenes),
        'usage': usage if isinstance(usage, dict) else {},
    }))


def _script_errors(ctx: dict, artifact: dict) -> list:
    """Pure script gate used before critic selection and by the Stage gate."""
    segs = artifact.get('segments') or []
    errors = []
    if len(segs) < 2:
        return [f'script has too few segments ({len(segs)}; need ≥2)']
    if any(not s.strip() for s in segs):
        return ['script has an empty segment']
    research = ctx.get('artifacts', {}).get('research') or {}
    script_text = '\n'.join(
        list(segs)
        + [str(beat.get('on_screen') or '')
           for beat in artifact.get('beats') or []])
    errors.extend(current_fact_errors(
        research, script_text, cited_ids=artifact.get('source_ids') or []))
    return errors


def _script_score(candidate: dict) -> int:
    return int(_rust_call('motion_recipe_script_score', {
        'candidate': candidate if isinstance(candidate, dict) else {},
    }))


def _script_digest(candidate: dict) -> dict:
    return dict(_rust_call('motion_recipe_script_digest', {
        'candidate': candidate if isinstance(candidate, dict) else {},
    }))


def _script_critic_choice(ctx: dict, candidates: list[dict]) \
        -> tuple[int, str, dict]:
    from lib.production.critic import critic_prompt, parse_critic_choice
    prompt = critic_prompt(
        'You are an independent short-video creative director. Select the '
        'stronger script/storyboard. Judge factual grounding, spoken narrative '
        'flow, shot and modality diversity, asset-to-claim relevance, executable '
        'motion, and visual continuity. Penalize repeated templates, decorative '
        'motion, generic media searches, and visuals that do not prove the '
        'spoken claim.',
        ('content', 'evidence', 'motion', 'coherence'),
        [_script_digest(item) for item in candidates])
    _raise_if_script_aborted(ctx, 'before critic')
    content, usage = _llm_chat(
        [{'role': 'user', 'content': prompt}], max_tokens=1200,
        temperature=0.0, prefer_model=ctx.get('model') or None,
        strict_model=bool(ctx.get('model')),
        **production_llm_dispatch_kwargs(
            abort_check=context_abort_check(ctx),
            max_429_attempts=ctx.get('max_429_attempts')),
        log_prefix='[Recipe:script-critic]')
    _raise_if_script_aborted(ctx, 'after critic')
    winner, reason, scores = parse_critic_choice(
        content, len(candidates), label='script critic',
        default_reason='critic selected the stronger script')
    return winner, reason, {
        'usage': usage if isinstance(usage, dict) else {},
        'scores': scores,
    }


def _run_script(ctx: dict) -> dict:
    topic = ctx['topic']
    lang = ctx.get('lang', 'zh')
    max_scenes = ctx.get('max_scenes', _DEFAULT_MAX_SCENES)
    research = ctx['artifacts']['research']
    cards = research['cards']
    mode = normalise_creative_mode(
        ctx.get('creative_mode'), default='standard')
    gate_feedback = list(ctx.pop('_script_gate_feedback', []) or [])
    base_prompt = _build_script_prompt(
        topic, cards, lang=lang, max_scenes=max_scenes, research=research,
        gate_feedback=gate_feedback)
    lenses = _DIRECTOR_LENSES if mode == 'director' else (('standard', ''),)
    candidates: list[dict] = []
    rejected: list[str] = []
    candidate_attempts: list[dict] = []
    for lens_name, lens in lenses:
        usage: dict = {}
        prompt = base_prompt
        if lens:
            prompt += ('\nDirector candidate lens (binding): ' + lens
                       + '\nDo not mention this lens in the output.')
        try:
            before_label = ('before' if mode == 'standard'
                            else f'before candidate {lens_name}')
            after_label = ('after' if mode == 'standard'
                           else f'after candidate {lens_name}')
            _raise_if_script_aborted(ctx, before_label)
            content, usage = _llm_chat(
                [{'role': 'user', 'content': prompt}],
                max_tokens=4096, temperature=0.45,
                prefer_model=ctx.get('model') or None,
                strict_model=bool(ctx.get('model')),
                **production_llm_dispatch_kwargs(
                    abort_check=context_abort_check(ctx),
                    max_429_attempts=ctx.get('max_429_attempts')),
                log_prefix=f'[Recipe:script:{lens_name}]')
            _raise_if_script_aborted(ctx, after_label)
            candidate = _script_candidate(
                _parse_script(content), topic=topic, lang=lang,
                research=research, max_scenes=max_scenes, usage=usage)
            errors = _script_errors(ctx, candidate)
            if errors:
                candidate_attempts.append({
                    'lens': lens_name, 'passed': False,
                    'usage': usage if isinstance(usage, dict) else {},
                    'errors': errors[:3],
                })
                rejected.extend(errors)
                logger.info('[Recipe:script] rejected %s: %s', lens_name,
                            '; '.join(errors[:3]))
                continue
            candidate['_director_lens'] = lens_name
            candidates.append(candidate)
            candidate_attempts.append({
                'lens': lens_name, 'passed': True,
                'usage': usage if isinstance(usage, dict) else {},
                'errors': [],
            })
        except StageAborted:
            raise
        except Exception as exc:
            from lib.llm.llm_errors import AbortedError
            if isinstance(exc, AbortedError):
                raise StageAborted(str(exc)) from exc
            if mode == 'standard':
                raise
            candidate_attempts.append({
                'lens': lens_name, 'passed': False,
                'usage': usage if isinstance(usage, dict) else {},
                'errors': [str(exc)[:400]],
            })
            rejected.append(f'{lens_name}: {exc}')
            logger.warning('[Recipe:script] candidate %s failed: %s',
                           lens_name, exc)
    if not candidates:
        ctx['_script_gate_feedback'] = rejected[:6]
        raise ValueError('no script candidate passed: '
                         + '; '.join(rejected[:4]))
    fallback_scores = [_script_score(candidate) for candidate in candidates]
    winner = max(range(len(candidates)), key=lambda index: fallback_scores[index])
    reason = 'deterministic fallback selected the richer valid script'
    critic_meta: dict = {'usage': {}, 'scores': []}
    if len(candidates) > 1:
        try:
            winner, reason, critic_meta = _script_critic_choice(ctx, candidates)
        except StageAborted:
            raise
        except Exception as exc:
            from lib.llm.llm_errors import AbortedError
            if isinstance(exc, AbortedError):
                raise StageAborted(str(exc)) from exc
            logger.warning('[Recipe:script] critic failed; using score: %s', exc)
            reason += f' (critic unavailable: {type(exc).__name__})'
    selected = candidates[winner]
    winner_lens = str(selected.pop('_director_lens', '') or 'standard')
    selected['creative_mode'] = mode
    selected['director'] = {
        'candidate_count': len(candidates),
        'rejected_count': len(lenses) - len(candidates),
        'winner_index': winner + 1,
        'winner_lens': winner_lens,
        'reason': reason,
        'fallback_scores': fallback_scores,
        'critic_scores': critic_meta.get('scores') or [],
        'critic_usage': critic_meta.get('usage') or {},
        'candidate_attempts': candidate_attempts,
    }
    logger.info('[Recipe:script] topic=%r → %d segment(s), sources card %r, '
                'title=%r mode=%s winner=%d', topic[:60],
                len(selected['segments']), selected['sources_line'][:40],
                selected['title'][:60], mode, winner + 1)
    return selected


def _gate_script(ctx: dict, artifact: dict) -> list:
    errors = _script_errors(ctx, artifact)
    if errors:
        ctx['_script_gate_feedback'] = list(errors)
    else:
        ctx.pop('_script_gate_feedback', None)
    return errors


SCRIPT = Stage(
    'script', _run_script, gate=_gate_script, retry=1,
    checkpoint_version=f'{_SCRIPT_CHECKPOINT_VERSION}-standard')


# ── Shared: prose -> spoken beats + on-screen captions ────

def _build_source_beat_prompt(source_text: str, *, lang: str, max_scenes: int,
                              char_budget: int, caption_capacity: int) -> str:
    """Prompt for rewriting EXISTING prose (a paper report) into beats."""
    return str(_rust_call('motion_recipe_build_source_beat_prompt', {
        'source_text': str(source_text or ''),
        'lang': str(lang or 'zh'),
        'max_scenes': int(max_scenes),
        'char_budget': int(char_budget),
        'caption_capacity': int(caption_capacity),
    }))


def script_stage_for_source(source_text: str, *, lang: str = 'zh',
                            max_scenes: int = _DEFAULT_MAX_SCENES,
                            char_budget: int = 58,
                            caption_capacity: int = 88,
                            model: str | None = None, abort_check=None,
                            max_429_attempts: int | None = None) -> list[dict]:
    """Rewrite existing prose into bounded beats. Returns beat dicts."""
    prompt = _build_source_beat_prompt(
        source_text, lang=lang, max_scenes=max_scenes,
        char_budget=char_budget, caption_capacity=caption_capacity)
    if abort_check is not None and abort_check():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('aborted before source-beat dispatch')
    content, _usage = _source_beats_agent_call(
        [{'role': 'user', 'content': prompt}],
        max_tokens=4096, temperature=0.4,
        prefer_model=model,
        strict_model=bool(model),
        **production_llm_dispatch_kwargs(
            abort_check=abort_check,
            max_429_attempts=max_429_attempts),
        log_prefix='[Recipe:source-beats]')
    if abort_check is not None and abort_check():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('aborted after source-beat dispatch')
    beats = list(_rust_call('motion_recipe_parse_source_beats_reply', {
        'content': str(content or ''),
        'max_scenes': int(max_scenes),
    }))
    logger.info('[Recipe:source-beats] %d beat(s) from %d chars of source',
                len(beats), len(source_text or ''))
    return beats


# ── Stage: timeline ───────────────────────────────────────

def _provisional_scenes(segments: list[str], sources_line: str = '',
                        beats: list[dict] | None = None) -> list[dict]:
    """A first-cut storyboard (contiguous from 0) used only to drive TTS."""
    return list(_rust_call('motion_recipe_provisional_scenes', {
        'segments': [str(s) for s in (segments or [])],
        'sources_line': str(sources_line or ''),
        'beats': list(beats or []),
    }))


def _rescore_from_manifest(scenes: list[dict], manifest: dict) -> list[dict]:
    """Rewrite scene start/end from the TTS manifest's real durations."""
    res = list(_rust_call('motion_recipe_rescore_from_manifest', {
        'scenes': list(scenes or []),
        'manifest': manifest if isinstance(manifest, dict) else {},
    }))
    for orig, updated in zip(scenes, res):
        if isinstance(orig, dict) and isinstance(updated, dict):
            orig.update(updated)
    return scenes


def _run_timeline(ctx: dict) -> dict:
    script = ctx['artifacts']['script']
    scenes = _provisional_scenes(script['segments'],
                                 script.get('sources_line') or '',
                                 script.get('beats') or [])
    audio_dir = os.path.join(ctx['workdir'], 'audio')
    manifest = {'ok': False, 'degraded': True}
    if ctx.get('narration', True):
        spoken = [s for s in scenes if s.get('spoken', True)]
        try:
            manifest = _tts_durations(
                spoken, audio_dir, voice=ctx.get('voice') or None,
                speed=ctx.get('speed'), alignment=ctx.get('alignment', 'loose'),
                abort_event=ctx.get('abort_event'),
                owner_user_id=ctx.get('owner_user_id'),
                tenant_id=ctx.get('tenant_id'))
        except Exception as e:
            logger.warning('[Recipe:timeline] TTS pass failed (%s) — '
                           'falling back to char-estimated durations', e)
            manifest = {'ok': False, 'degraded': True}
    if manifest.get('ok'):
        scenes = _rescore_from_manifest(scenes, manifest)
        from lib.json_store import write_json_atomic as _wja
        _wja(os.path.join(audio_dir, 'manifest.json'), manifest)
        logger.info('[Recipe:timeline] %d scene(s) timed from real TTS audio',
                    len(scenes))
    else:
        logger.info('[Recipe:timeline] %d scene(s), char-estimated durations '
                    '(TTS %s)', len(scenes),
                    'degraded' if manifest.get('degraded') else 'off')
    from lib.motion_video._creative_plan import normalise_film_plan
    normalise_film_plan(scenes)
    scenes_path = os.path.join(ctx['workdir'], 'scenes.json')
    from lib.json_store import write_json_atomic
    write_json_atomic(scenes_path, scenes)
    return {'scenes_path': scenes_path, 'scenes': len(scenes),
            'timed_from_audio': bool(manifest.get('ok')),
            'creative_mode': script.get('creative_mode') or 'standard',
            'director': script.get('director') or {},
            'span_s': round(scenes[-1]['end'] - scenes[0]['start'], 3)
            if scenes else 0.0}


def _gate_timeline(ctx: dict, artifact: dict) -> list:
    path = artifact.get('scenes_path')
    if not path or not os.path.isfile(path):
        return ['timeline did not write scenes.json']
    try:
        with open(path, encoding='utf-8') as f:
            scenes = json.load(f)
    except (OSError, json.JSONDecodeError) as e:
        logger.debug('gate timeline: unreadable/malformed JSON (%s)', e)
        return [f'scenes.json unreadable: {e}']
    if not scenes:
        return ['scenes.json is empty']
    from lib import motion_video as mv
    span = (float(scenes[0]['start']), float(scenes[-1]['end']))
    errors = mv.check_storyboard(scenes, span)
    from lib.motion_video._shot_recipes import shot_contract_errors
    return errors + shot_contract_errors(scenes)


TIMELINE = Stage('timeline', _run_timeline, gate=_gate_timeline, retry=0)


def video_workflow(creative_mode: str = 'director'):
    """Topic-planning subworkflow invoked by the complete film workflow."""
    from lib.production.workflows import AgentToolWorkflow, WorkflowNode
    creative_mode = normalise_creative_mode(creative_mode)
    script = Stage(
        'script', _run_script, gate=_gate_script, retry=1,
        checkpoint_version=f'{_SCRIPT_CHECKPOINT_VERSION}-{creative_mode}')
    return AgentToolWorkflow('motion-video.storyboard', '1', (
        WorkflowNode(RESEARCH, 'deterministic', {'type': 'object'}),
        WorkflowNode(script, 'model', {'type': 'object'}),
        WorkflowNode(TIMELINE, 'deterministic', {
            'type': 'object', 'required': ['scenes_path', 'scenes', 'span_s'],
            'properties': {'scenes_path': {'type': 'string', 'minLength': 1},
                           'scenes': {'type': 'integer', 'minimum': 1},
                           'span_s': {'type': 'number', 'exclusiveMinimum': 0}}}),
    ))


def video_recipe_stages(creative_mode: str = 'director') -> list:
    """Domain stages from the same authored workflow definition."""
    return [node.stage for node in video_workflow(creative_mode).nodes]


def build_scenes_from_topic(topic: str, workdir: str, *, lang: str = 'zh',
                            max_scenes: int = _DEFAULT_MAX_SCENES,
                            creative_mode: str = 'director',
                            narration: bool = True, voice: str = '',
                            speed=None, alignment: str = 'loose',
                            model: str | None = None,
                            owner_user_id: int | None = None,
                            tenant_id: str | None = None,
                            abort_event=None,
                            emit=None) -> dict:
    """Run research -> script -> timeline; return the timeline artifact."""
    os.makedirs(workdir, exist_ok=True)
    creative_mode = normalise_creative_mode(creative_mode)
    ctx = {
        'topic': topic, 'workdir': workdir, 'lang': lang,
        'max_scenes': max_scenes, 'narration': narration, 'voice': voice,
        'speed': speed, 'alignment': alignment, 'abort_event': abort_event,
        'model': model, 'owner_user_id': owner_user_id,
        'tenant_id': tenant_id,
        'creative_mode': creative_mode,
    }
    abort_check = (lambda: bool(abort_event is not None
                                and abort_event.is_set()))
    ctx['abort_check'] = abort_check
    ctx['max_429_attempts'] = production_llm_max_429_attempts()
    state_path = os.path.join(workdir, 'pipeline_state.json')
    from lib.production.workflows import run_workflow
    artifacts = run_workflow(
        video_workflow(creative_mode), ctx, state_path=state_path, emit=emit,
        abort_check=abort_check)
    return artifacts['timeline']

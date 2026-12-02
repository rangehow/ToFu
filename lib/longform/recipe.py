"""lib/longform/recipe.py — topic -> long-form research report (Rust-backed pure logic)."""

from __future__ import annotations

import hashlib
import os

from lib.log import get_logger
from lib.production.research import RESEARCH_RESUME_TTL_S
from lib.production.stages import Stage
from lib.production.workflows import AgentToolWorkflow, WorkflowNode, run_workflow
from lib.research import _rust_bridge as _rb

logger = get_logger(__name__)

__all__ = ['build_report_from_topic', 'longform_recipe_stages']

_DEPTHS = {'brief': (3, 400), 'standard': (5, 700), 'deep': (8, 1000)}
_MAX_SECTIONS = 10
_OUTLINE_MAX_TOKENS = 2048
_OUTLINE_TEMPERATURE = 0.3
_SECTION_MAX_TOKENS = 4096
_SECTION_TEMPERATURE = 0.4


def _checkpoint_version(revision: str, payload: dict) -> str:
    """Bind a checkpoint contract to the exact recipe inputs it consumes."""
    return str(_rb.call(
        'longform_recipe_checkpoint_version',
        {'revision': revision, 'payload': payload},
        sanitize=True,
    ))


def _research_checkpoint_version(ctx: dict) -> str:
    return _checkpoint_version('longform-research-v2', {
        'topic': str(ctx.get('topic') or ''),
        'lang': str(ctx.get('lang') or 'zh'),
    })


def _outline_checkpoint_version(ctx: dict) -> str:
    return _checkpoint_version('longform-outline-v3', {
        'topic': str(ctx.get('topic') or ''),
        'lang': str(ctx.get('lang') or 'zh'),
        'depth': str(ctx.get('depth') or 'standard'),
        'max_tokens': _OUTLINE_MAX_TOKENS,
        'temperature': _OUTLINE_TEMPERATURE,
    })


def _section_prompt_cards(ctx: dict) -> list[dict]:
    cards = ctx['artifacts']['research']['cards']
    return [
        {'point': str(card.get('point') or ''),
         'url': str(card.get('url') or '')}
        for card in cards
    ]


def _section_checkpoint_version(ctx: dict, heading: str) -> str:
    _sections, words = _DEPTHS[ctx.get('depth', 'standard')]
    return _checkpoint_version('section-body-v4', {
        'title': str(ctx['artifacts']['outline']['title']),
        'heading': str(heading),
        'lang': str(ctx.get('lang') or 'zh'),
        'words': words,
        'cards': _section_prompt_cards(ctx),
        'max_tokens': _SECTION_MAX_TOKENS,
        'temperature': _SECTION_TEMPERATURE,
    })


def _assemble_checkpoint_version(ctx: dict) -> str:
    outline = ctx['artifacts']['outline']
    cards = ctx['artifacts']['research']['cards']
    sections = []
    for index, heading in enumerate(outline['sections'], 1):
        artifact = ctx['artifacts'].get(f'section-{index:02d}') or {}
        sections.append({
            'heading': str(heading),
            'artifact_heading': str(artifact.get('heading') or ''),
            'body': str(artifact.get('body') or ''),
        })
    return _checkpoint_version('longform-markdown-v3', {
        'title': str(outline['title']),
        'lang': str(ctx.get('lang') or 'zh'),
        'depth': str(ctx.get('depth') or 'standard'),
        'sections': sections,
        'sources': [
            {'title': str(card.get('title') or ''),
             'url': str(card.get('url') or '')}
            for card in cards
        ],
    })


def _web_search(query: str, *, user_question: str = ''):
    from lib.search.search_runtime import ensure_search_runtime
    search_runtime = ensure_search_runtime()
    return search_runtime.perform_web_search(
        query, user_question=user_question)


def _llm_chat(messages, **kwargs):
    from lib.llm_dispatch.api import dispatch_chat
    return dispatch_chat(messages, **kwargs)


def _parse_json(content: str):
    return _rb.call('longform_recipe_parse_json', {'content': content or ''})


def _run_research(ctx: dict) -> dict:
    from lib.motion_video._recipe import _cards_from_results
    topic, lang = ctx['topic'], ctx.get('lang', 'zh')
    queries = [topic,
               f'{topic} 最新 进展' if lang == 'zh' else f'{topic} latest research']
    cards, seen = [], set()
    for q in queries:
        try:
            for c in _cards_from_results(_web_search(q, user_question=topic)):
                if c['url'] not in seen:
                    seen.add(c['url'])
                    cards.append(c)
        except Exception as e:
            logger.warning('[Longform:research] query %r failed: %s', q, e)
    logger.info('[Longform:research] %r -> %d sourced card(s)', topic[:60], len(cards))
    return {'topic': topic, 'cards': cards[:30]}


def _gate_research(ctx: dict, art: dict) -> list:
    if not art.get('cards'):
        return ['research produced zero sourced cards — every claim in the '
                'report must be grounded in a real URL']
    return []


def _run_outline(ctx: dict) -> dict:
    topic, lang = ctx['topic'], ctx.get('lang', 'zh')
    depth = ctx.get('depth', 'standard')
    cards = ctx['artifacts']['research']['cards']
    prompt = str(_rb.call(
        'longform_recipe_outline_prompt',
        {'topic': topic, 'lang': lang, 'depth': depth, 'cards': cards},
        sanitize=True,
    ))
    content, _usage = _llm_chat([{'role': 'user', 'content': prompt}],
                                max_tokens=_OUTLINE_MAX_TOKENS,
                                temperature=_OUTLINE_TEMPERATURE,
                                abort_check=ctx.get('abort_check'),
                                max_retries=2,
                                max_429_attempts=ctx.get('max_429_attempts'),
                                log_prefix='[Longform:outline]')
    return _rb.call(
        'longform_recipe_parse_outline',
        {'content': content or '', 'topic': topic, 'depth': depth},
    )


def _gate_outline(ctx: dict, art: dict) -> list:
    return _rb.call(
        'longform_recipe_gate_outline',
        {'depth': ctx.get('depth', 'standard'), 'art': art},
        sanitize=True,
    )


def _section_prompt_prefix(ctx: dict) -> str:
    """Build the immutable evidence-first prefix shared by every section."""
    return str(_rb.call(
        'longform_recipe_section_prompt_prefix',
        {
            'lang': ctx.get('lang', 'zh'),
            'depth': ctx.get('depth', 'standard'),
            'title': ctx['artifacts']['outline']['title'],
            'cards': ctx['artifacts']['research']['cards'],
        },
        sanitize=True,
    ))


def _section_prompt(ctx: dict, heading: str, *, prefix: str | None = None) -> str:
    """Append only the section-specific task after the shared evidence."""
    stable_prefix = prefix if prefix is not None else _section_prompt_prefix(ctx)
    return str(_rb.call(
        'longform_recipe_section_prompt',
        {'lang': ctx.get('lang', 'zh'), 'prefix': stable_prefix, 'heading': heading},
    ))


def _make_section_stage(index: int, heading: str, *,
                        checkpoint_version: str = '',
                        section_prompt_prefix: str | None = None) -> Stage:
    def _run(ctx: dict) -> dict:
        prompt = _section_prompt(ctx, heading, prefix=section_prompt_prefix)
        content, usage = _llm_chat([{'role': 'user', 'content': prompt}],
                                   max_tokens=_SECTION_MAX_TOKENS,
                                   temperature=_SECTION_TEMPERATURE,
                                   abort_check=ctx.get('abort_check'),
                                   max_retries=2,
                                   max_429_attempts=ctx.get('max_429_attempts'),
                                   log_prefix=f'[Longform:sec{index}]')
        return {'heading': heading, 'body': (content or '').strip(),
                'tokens': (usage or {}).get('total_tokens', 0)
                if isinstance(usage, dict) else 0}

    def _gate(ctx: dict, art: dict) -> list:
        if len(art.get('body') or '') < 80:
            return [f'section {heading!r} came back too short']
        return []

    if not checkpoint_version:
        heading_digest = hashlib.sha256(
            heading.encode('utf-8')).hexdigest()[:16]
        checkpoint_version = f'section-body-v4:{heading_digest}'
    return Stage(
        f'section-{index:02d}', _run, gate=_gate, retry=1,
        checkpoint_version=checkpoint_version)


def _run_assemble(ctx: dict) -> dict:
    outline = ctx['artifacts']['outline']
    cards = ctx['artifacts']['research']['cards']
    lang = ctx.get('lang', 'zh')
    depth = ctx.get('depth', 'standard')
    section_artifacts = {
        f'section-{i:02d}': ctx['artifacts'].get(f'section-{i:02d}')
        for i in range(1, len(outline['sections']) + 1)
        if ctx['artifacts'].get(f'section-{i:02d}')
    }
    res = _rb.call(
        'longform_recipe_assemble_markdown',
        {
            'lang': lang,
            'depth': depth,
            'outline': outline,
            'cards': cards,
            'section_artifacts': section_artifacts,
        },
        sanitize=True,
    )
    markdown = res['markdown']
    path = os.path.join(ctx['workdir'], 'report.md')
    from lib.json_store import write_text_atomic
    write_text_atomic(path, markdown)
    logger.info('[Longform:assemble] %d chars, %d section(s), %d source(s)',
                len(markdown), len(outline['sections']), len(cards))
    return {'path': path, 'chars': res['chars'],
            'sections': res['sections'],
            'sections_written': res['sections_written'],
            'sections_requested': res['sections_requested'],
            'sources': res['sources'],
            'title': res['title']}


def _gate_assemble(ctx: dict, art: dict) -> list:
    if not os.path.isfile(art.get('path') or ''):
        return ['assemble did not write report.md']
    if art.get('chars', 0) < 200:
        return ['assembled report is implausibly short']
    return []


def _section_stages(ctx: dict, sections: list | None = None) -> list:
    headings = list(sections if sections is not None else
                    ctx['artifacts']['outline']['sections'])
    prompt_prefix = _section_prompt_prefix(ctx)
    return [
        _make_section_stage(
            index, heading,
            checkpoint_version=_section_checkpoint_version(ctx, heading),
            section_prompt_prefix=prompt_prefix,
        )
        for index, heading in enumerate(headings, 1)
    ]


def _assemble_stage(ctx: dict | None = None) -> Stage:
    checkpoint_version = (
        _assemble_checkpoint_version(ctx) if ctx is not None
        else 'longform-markdown-v3'
    )
    return Stage('assemble', _run_assemble, gate=_gate_assemble,
                 checkpoint_version=checkpoint_version)


def longform_recipe_stages(sections: list | None = None, *,
                           ctx: dict | None = None) -> list:
    """Ordered stages. Section stages are appended once the outline exists."""
    research_version = (
        _research_checkpoint_version(ctx) if ctx is not None
        else 'longform-research-v2'
    )
    outline_version = (
        _outline_checkpoint_version(ctx) if ctx is not None
        else 'longform-outline-v3'
    )
    stages = [Stage(
                  'research', _run_research, gate=_gate_research, retry=1,
                  resume_ttl_s=RESEARCH_RESUME_TTL_S,
                  checkpoint_version=research_version),
              Stage('outline', _run_outline, gate=_gate_outline, retry=1,
                    checkpoint_version=outline_version)]
    prompt_prefix = (
        _section_prompt_prefix(ctx) if sections and ctx is not None else None)
    for i, heading in enumerate(sections or [], 1):
        version = (_section_checkpoint_version(ctx, heading)
                   if ctx is not None else '')
        stages.append(_make_section_stage(
            i, heading, checkpoint_version=version,
            section_prompt_prefix=prompt_prefix))
    if sections:
        stages.append(_assemble_stage(ctx))
    return stages


def _report_workflow(name: str, stages: list, *, mode='sequence') -> AgentToolWorkflow:
    return AgentToolWorkflow('longform.' + name, '1', tuple(
        WorkflowNode(stage, 'deterministic' if stage.name in ('research', 'assemble') else 'model',
                     {'type': 'object'}) for stage in stages), mode=mode)


def build_report_from_topic(topic: str, workdir: str, *, lang: str = 'zh',
                            depth: str = 'standard', abort_event=None,
                            emit=None) -> dict:
    """Run research -> outline -> sections(xN) -> assemble; return the report."""
    os.makedirs(workdir, exist_ok=True)
    if depth not in _DEPTHS:
        depth = 'standard'
    ctx = {'topic': topic, 'workdir': workdir, 'lang': lang, 'depth': depth,
           'abort_event': abort_event}
    state_path = os.path.join(workdir, 'pipeline_state.json')
    abort_check = (lambda: bool(abort_event is not None and abort_event.is_set()))
    ctx['abort_check'] = abort_check
    from runtime_guards import resolve_resource_budget
    ctx['max_429_attempts'] = resolve_resource_budget(
        'TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS', maximum=64)

    run_workflow(_report_workflow('planning', longform_recipe_stages(ctx=ctx)),
                 ctx, state_path=state_path, emit=emit, abort_check=abort_check)
    section_stages = _section_stages(ctx)
    run_workflow(
        _report_workflow('sections', section_stages, mode='independent'),
        ctx, state_path=state_path,
        dependent_stage_names=('assemble',), emit=emit,
        abort_check=abort_check)
    artifacts = run_workflow(
        _report_workflow('delivery', [_assemble_stage(ctx)]),
        ctx, state_path=state_path, emit=emit,
        abort_check=abort_check)
    return artifacts['assemble']

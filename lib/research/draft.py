"""One-shot LLM draft of a frozen experiment protocol for one accepted idea (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.error_envelope import BadRequest
from lib.identity import require_user_id
from lib.llm.llm_json import extract_json
from lib.log import audit_log, get_logger
from lib.research import _rust_bridge as _rb

from .observation_audit import decision_rule_contract
from .persistence import load_research_artifacts

logger = get_logger(__name__)

_DRAFT_MAX_TOKENS = 4000
_DRAFT_TEMPERATURE = 0.0
_MAX_SURVEY_EXCERPT_CHARS = 12_000
_MAX_IDEA_FIELD_CHARS = 2_000


def dispatch_stream(*args, **kwargs):
    """Facade -> real dispatcher. Patched by tests as ``draft.dispatch_stream``."""
    from lib.llm_dispatch import dispatch_stream as _ds
    return _ds(*args, **kwargs)


def _find_idea(accepted: Any, idea_id: str) -> dict[str, Any] | None:
    return _rb.call('research_find_idea', {'accepted': accepted, 'idea_id': idea_id}, sanitize=True)


def _find_gap(open_gaps: Any, gap_id: str) -> dict[str, Any]:
    return _rb.call('research_find_gap', {'open_gaps': open_gaps, 'gap_id': gap_id}, sanitize=True)


def _idea_packet(idea: Mapping[str, Any]) -> dict[str, Any]:
    return _rb.call('research_idea_packet', {'idea': idea}, sanitize=True)


def _messages(direction: str, lang: str, idea: Mapping[str, Any],
              gap: Mapping[str, Any], survey_md: str) -> list[dict[str, str]]:
    return _rb.call(
        'research_draft_messages',
        {
            'direction': direction,
            'lang': lang,
            'idea': idea,
            'gap': gap,
            'survey_md': survey_md,
            'decision_rule_schema': decision_rule_contract(),
        },
        sanitize=True,
    )


def draft_protocol(
    direction: str,
    lang: str,
    idea_id: str,
    *,
    user_id: int,
    model: str = '',
    source_task_id: str | None = None,
) -> dict[str, Any]:
    """Draft one frozen protocol for one accepted idea of one direction."""
    user_id = require_user_id(user_id, context='research protocol draft owner')
    clean_direction = str(direction or '').strip()[:2_000]
    clean_idea_id = str(idea_id or '').strip()[:160]
    if not clean_direction or not clean_idea_id:
        raise BadRequest('direction and idea_id are required', field='idea_id')
    norm_lang = 'zh' if lang == 'zh' else 'en'
    if source_task_id is None:
        artifacts = load_research_artifacts(clean_direction, norm_lang, user_id=user_id)
    else:
        if not isinstance(source_task_id, str) or not source_task_id:
            raise BadRequest('source_task_id must identify a saved research task', field='source_task_id')
        from .records import load_idea_source
        artifacts = load_idea_source(source_task_id, user_id=user_id,
            direction=clean_direction, lang=norm_lang, idea_id=clean_idea_id)
    if not artifacts.get('found'):
        raise BadRequest('no persisted research artifacts for this direction', field='direction')
    idea = _find_idea(artifacts.get('accepted'), clean_idea_id)
    if idea is None:
        raise BadRequest('unknown idea_id for this direction', field='idea_id')
    gap = _find_gap(artifacts.get('open_gaps'), str(idea.get('linked_gap_id') or ''))

    from lib.llm.stream_result import require_verified_provider_stream_result
    from lib.paper.agent_loop_policy import PAPER_AGENT_ROUTE_MAX_RETRIES

    buf = {'content': ''}

    def _on_content(chunk):
        buf['content'] += chunk

    stream_result = require_verified_provider_stream_result(
        dispatch_stream(
            _messages(clean_direction, norm_lang, idea, gap,
                      str(artifacts.get('survey_md') or '')),
            on_content=_on_content,
            prefer_model=model or None, strict_model=bool(model),
            capability='text', user_id=user_id,
            max_tokens=_DRAFT_MAX_TOKENS, temperature=_DRAFT_TEMPERATURE,
            thinking_enabled=False, max_retries=PAPER_AGENT_ROUTE_MAX_RETRIES,
            log_prefix='[Research:Draft]'),
        context='research protocol draft')
    message = stream_result.message
    content = buf['content'] or (
        str(message.get('content') or '') if isinstance(message, Mapping) else '')
    parsed = extract_json(content, repair=True)
    result = _rb.call(
        'research_finalize_draft_protocol',
        {
            'parsed': parsed,
            'idea': idea,
            'clean_idea_id': clean_idea_id,
            'source_task_id': source_task_id,
        },
        sanitize=True,
    )
    audit_log('research_protocol_draft', direction=clean_direction[:120],
              idea_id=clean_idea_id, user_id=int(user_id))
    return result


__all__ = ['draft_protocol']

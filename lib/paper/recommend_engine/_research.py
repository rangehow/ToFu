"""Research current literature and return structured recommendation candidates.

Instead of guessing candidate titles from the model's frozen training memory
(which cannot know about a conference happening *today* or papers posted last
week), the model is given the project's own ``web_search`` / ``fetch_url`` tools
and told to actually RESEARCH the current literature BEFORE it proposes
candidates. A "current date" anchor is injected so it never treats an
in-progress year as the future. The final turn returns strict JSON.

"""

import hashlib

from lib.agent_loop.agent_loop import AbortSignal
from lib.llm_dispatch.api import dispatch_stream
from lib.log import get_logger
from lib.llm.json_extract import extract_first_json_object
from lib.paper._rust_bridge import call as _rust_call
from lib.paper.agent_loop_policy import run_guarded_paper_agent_loop
from lib.paper.agent_usage import PaperAgentUsageMeter

from ..prompts import date_anchor_clause
from ..tools import (
    PaperToolResultBudgetV2,
    build_research_tool_schemas,
    execute_paper_tool,
    freeze_paper_tool_epoch,
    make_paper_exec_shim,
    make_research_tool_executor,
)
from ._ground import _detect_lang

logger = get_logger(__name__)

_RESEARCH_VERTICAL = 'academic'


def __getattr__(name: str):
    if name == '_RECOMMEND_SYSTEM':
        val = _rust_call('recommend_system_prompt', {})
        globals()[name] = val
        return val
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def _parse_llm_json(content):
    """Extract the first JSON object from an LLM reply (tolerates code fences)."""
    return extract_first_json_object(content, log_prefix='[Paper:Recommend]', log=logger)


def _research_and_interpret(description, max_results, *, abort=None,
                            on_tool_event=None, user_id=None):
    """Agentic interpretation: research the current literature, then return the
    model's structured candidate/correction JSON.

    Runs the shared tool-calling loop (``web_search`` / ``fetch_url`` via the
    report engine's ``execute_paper_tool``) with a date-anchored system
    prompt, so the model surfaces genuinely current papers instead of guessing
    from stale training memory. This is the single seam the streaming pipeline
    and the blocking wrapper both go through, and the one tests monkeypatch to
    run offline.

    Args:
        description: the user's fuzzy free-text description.
        max_results: max grounded cards eventually wanted (only used to bound
            how many candidates are worth proposing — grounding enforces it).
        abort: optional zero-arg predicate; trips the loop's triple abort check.
        on_tool_event: optional ``(event_dict) -> None`` callback fired with a
            ``tool_start`` / ``tool_done`` event for each research tool call, so
            the caller can stream research activity to the UI. The blocking
            wrapper leaves this ``None``.

    Returns:
        The parsed JSON dict (``{"candidates": [...], "correction": ...}``), or
        ``None`` when the model's final message was not parseable JSON.

    Raises:
        AbortedError: the loop was aborted mid-dispatch (caller treats as a
            clean empty finish, not an error).
        Exception: any hard LLM dispatch failure (caller flags ``llmError``).
    """
    ui_lang = _detect_lang(description)
    rec_sys = globals().get('_RECOMMEND_SYSTEM')
    if rec_sys is None:
        rec_sys = _rust_call('recommend_system_prompt', {})
    system = date_anchor_clause(ui_lang) + rec_sys
    messages = [
        {'role': 'system', 'content': system},
        {'role': 'user', 'content': description},
    ]
    abort_signal = AbortSignal.from_callback(abort)
    _agent_usage = PaperAgentUsageMeter.for_stage('recommend')
    user_question = description[:300]
    paper_tools, paper_contracts = freeze_paper_tool_epoch(
        build_research_tool_schemas(), owner_user_id=user_id)
    _exec_shim = make_paper_exec_shim(
        task_id=('paper-recommend-' + hashlib.sha256(
            description.encode('utf-8')).hexdigest()[:16]),
        abort=abort_signal.is_set, owner_user_id=user_id,
        tool_contract_documents_by_name=paper_contracts)
    _result_budget = PaperToolResultBudgetV2(owner_user_id=user_id)
    contracts_by_round = {}

    # Per-round content buffer (reset each dispatch). The FINAL (no-tool) round's
    # content is the JSON answer; interim prose emitted alongside a tool call is
    # discarded so it never pollutes the JSON parse (same pattern as the report
    # engine). ``_last['msg']`` is the belt for models that put content on the
    # message rather than streaming it.
    _round = {'content': ''}
    _last = {'msg': None}

    def _dispatch(rnd, tools):
        _round['content'] = ''
        effective_tools, contracts_by_round[rnd] = freeze_paper_tool_epoch(
            tools, owner_user_id=user_id)

        def _on_content(text):
            _round['content'] += text

        logger.info('[Paper:Recommend] Research round %d — msgs=%d tools=%s',
                    rnd + 1, len(messages),
                    'yes' if effective_tools else 'no')
        from lib.llm.stream_result import ensure_provider_stream_result
        return ensure_provider_stream_result(dispatch_stream(
            messages,
            on_content=_on_content,
            abort_check=abort_signal.is_set,
            capability='text',
            tools=effective_tools,
            max_tokens=4000,
            temperature=0,
            thinking_enabled=False,
            log_prefix='[Paper:Recommend]',
        ))

    def _on_round_result(rnd, msg, finish, usage):
        _last['msg'] = msg

    def _begin_tool_round(rnd, msg):
        # This round issued tool calls, so any prose it emitted is interim
        # scaffolding, not the final JSON — drop it and append the assistant
        # turn so the tool results attach to it.
        _round['content'] = ''
        messages.append(msg)

    # Shared research tool-round executor. Recommendation forces the academic
    # vertical so known-title lookup does not depend on general web availability.
    _execute_tool = make_research_tool_executor(
        messages, user_question=user_question, abort_signal=abort_signal,
        result_budget=_result_budget, exec_shim=_exec_shim,
        paper_tool_executor=execute_paper_tool,
        on_tool_event=on_tool_event, log_prefix='[Paper:Recommend]',
        force_vertical=_RESEARCH_VERTICAL,
        contract_documents_for_round=contracts_by_round.get)

    run_guarded_paper_agent_loop(
        context='Paper Recommend agent',
        usage_meter=_agent_usage,
        abort=abort_signal,
        round_tools=paper_tools,
        dispatch=_dispatch,
        execute_tool=_execute_tool,
        on_round_result=_on_round_result,
        on_tool_round=_begin_tool_round,
        on_round_end=_result_budget.finish_round,
    )

    content = _round['content']
    if not content and isinstance(_last['msg'], dict):
        content = _last['msg'].get('content') or ''
    parsed = _parse_llm_json(content)
    if isinstance(parsed, dict):
        parsed['_agentUsageV1'] = _agent_usage.snapshot()
    return parsed

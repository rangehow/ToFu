"""Post-stream classification order and authorized continuation policies.

Entry analyse_stream_result sequences cancellation, protocol recovery,
transport/text/tool recovery, and normal continuation. The public api module
adapts typed provider evidence and returns RecoveryDecision; this coordinator
neither dispatches tools nor introduces a second recovery state machine.
"""

from lib.agent_core.events import EventType, Phase, build_event, emit_phase
from lib.log import get_logger
from lib.tasks_pkg.manager import (
    append_event, begin_live_text_paragraph, reset_task_text,
)
from lib.tasks_pkg.segments import _rust_bridge

from lib.tasks_pkg.stream_handler import _budget as retry_budget
from lib.tasks_pkg.stream_handler._audit import _maybe_audit_phase_scope
from lib.tasks_pkg.stream_handler._response_recovery import recover_response_artifacts
from lib.tasks_pkg.stream_handler._tool_recovery import (
    recover_incomplete_tool_stream, recover_missing_tool_payload,
)
from lib.tasks_pkg.stream_handler._transport_recovery import (
    _handle_empty_abnormal_stream, _handle_stream_anomaly, _stream_diagnostics,
)


logger = get_logger(__name__)


def _handle_pending_program_continuation(
    task,
    assistant_msg,
    messages,
    result,
    *,
    usage,
    tid,
    round_num,
):
    """Replay one opaque program result or terminate a protocol loop."""
    if not (usage or {}).get('_program_pending'):
        return None

    from lib.tasks_pkg.orchestrator._programmatic import (
        admit_program_continuation,
    )
    allowed, continuations, continuation_limit = (
        admit_program_continuation(task, assistant_msg))
    if allowed:
        replay = {
            'role': 'assistant',
            'content': assistant_msg.get('content') or '',
        }
        for field in (
            'reasoning_content', '_responses_items',
            '_anthropic_content_blocks',
        ):
            if assistant_msg.get(field):
                replay[field] = assistant_msg[field]
        messages.append(replay)
        logger.info(
            '[%s] Programmatic tool program completed without final message '
            'at round %d — replaying program_output and continuing (%d/%d)',
            tid, round_num, continuations, continuation_limit,
        )
        result['action'] = 'program_continue'
        return result

    logger.error(
        '[%s] Programmatic continuation exceeded %d rounds at round %d; '
        'ending to prevent a protocol loop',
        tid, continuation_limit, round_num,
    )
    result['action'] = 'break'
    result['last_finish_reason'] = 'abnormal_stop'
    result['loop_exit_reason'] = (
        f'program_continuation_exhausted_round_{round_num}')
    return result


def _handle_commentary_continuation(task, assistant_msg, messages, result, *,
                                   tid, round_num):
    """A completed Responses response can still be an intermediate update.

    Two continuations per task bound paid work independently of its wording,
    checklist, failed-tool history and the ordinary stream-recovery budget.
    """
    from lib.llm.responses_outbound._message_phase import is_commentary_only
    from lib.tasks_pkg.stream_handler._intent_stall import (
        _awaiting_human, known_external_blocker,
    )

    content = assistant_msg.get('content') or ''
    if (not is_commentary_only(assistant_msg)
            or _awaiting_human(task, assistant_msg, content)
            or known_external_blocker(task) is not None):
        return None
    limit = 2
    count = int(task.get('_commentary_continuation_count') or 0)
    if count >= limit:
        result.update(
            action='break', last_finish_reason='abnormal_stop',
            loop_exit_reason=f'commentary_continuation_exhausted_round_{round_num}')
        logger.warning('[%s] Commentary continuation exhausted (%d/%d)',
                       tid, count, limit)
        return result

    from lib.tasks_pkg.assistant_messages import append_assistant_prose_message
    from lib.tasks_pkg.segments import record_continuation_prose

    task['_commentary_continuation_count'] = count + 1
    append_assistant_prose_message(messages, assistant_msg, task=task)
    record_continuation_prose(
        task, llm_round=round_num, content=content,
        thinking=assistant_msg.get('reasoning_content') or '')
    # Commentary is intermediate work, never part of the final answer: the
    # record above becomes its only owner, so it renders once, at its round.
    content_epoch = reset_task_text(task)
    append_event(task, build_event(
        EventType.DELTA_RESET, roundNum=round_num, discard=True,
        contentEpoch=content_epoch))
    text = str(
        _rust_bridge.call(
            'stream_handler.build_continuation_prompt',
            {'kind': 'intermediate_response', 'error_text': ''},
            sanitize=True,
        )
    )
    from lib.tasks_pkg.context_composer import append_injection
    append_injection(
        messages, 'intermediate_response', text, task=task, round_num=round_num,
        action='continue', reason='intermediate_response')
    emit_phase(task, Phase.INTENT_STALL_NUDGE, attempt=count + 1, max=limit,
               detail='Model returned only a progress note — continuing '
                     '(%d/%d)…' % (count + 1, limit),
               detailKey='stream.phase.commentaryContinuationNudge',
               detailArgs={'attempt': count + 1, 'max': limit})
    result['action'] = 'continue'
    return result


def _handle_output_contract(task, assistant_msg, messages, result, *,
                            tid, round_num, round_content):
    """A delegated worker's invalid structured answer gets one corrective round.

    A second invalid answer settles normally; the scheduler records the
    violation beside the raw answer instead of re-running work that may
    already have had side effects.
    """
    count = int(task.get('_output_contract_retry_count') or 0)
    if count >= 1:
        return None
    from lib.swarm.spawn_contracts import parse_structured_answer
    value, error = parse_structured_answer(round_content, task['_invocationOutputSchema'])
    if value is not None:
        return None

    from lib.tasks_pkg.assistant_messages import append_assistant_prose_message
    from lib.tasks_pkg.segments import record_continuation_prose

    task['_output_contract_retry_count'] = count + 1
    append_assistant_prose_message(messages, assistant_msg, task=task)
    record_continuation_prose(
        task, llm_round=round_num, content=round_content,
        thinking=assistant_msg.get('reasoning_content') or '')
    content_epoch = reset_task_text(task)
    append_event(task, build_event(
        EventType.DELTA_RESET, roundNum=round_num, discard=True,
        contentEpoch=content_epoch))
    text = str(
        _rust_bridge.call(
            'stream_handler.build_continuation_prompt',
            {'kind': 'output_contract', 'error_text': str(error or '')},
            sanitize=True,
        )
    )
    from lib.tasks_pkg.context_composer import append_injection
    append_injection(
        messages, 'output_contract', text, task=task, round_num=round_num,
        action='continue', reason='output_contract')
    logger.info('[%s] Output contract violation at round %d; one corrective round: %s',
                tid, round_num, error)
    result['action'] = 'continue'
    return result


def _handle_intent_stall_nudge(task, assistant_msg, messages, result, *,
                               tid, model, round_num, round_content,
                               round_thinking):
    """Re-drive a prose-only stop after a failed tool round, once per task."""
    _stall_nudges = int(task.get('_intent_stall_nudge_count') or 0)
    if _stall_nudges >= 1:
        return None
    from lib.tasks_pkg.stream_handler._intent_stall import (
        NUDGE_TEXT as _stall_text,
        should_nudge_intent_stall as _should_stall_nudge,
    )
    _do_nudge, _stall_reason = _should_stall_nudge(
        task, assistant_msg, round_content)
    if _do_nudge:
        task['_intent_stall_nudge_count'] = _stall_nudges + 1
        from lib.tasks_pkg.assistant_messages import (
            append_assistant_prose_message,
        )
        append_assistant_prose_message(
            messages, assistant_msg, task=task)
        from lib.tasks_pkg.segments import record_continuation_prose
        record_continuation_prose(
            task, llm_round=round_num, content=round_content,
            thinking=round_thinking)
        separators = begin_live_text_paragraph(task)
        if separators:
            append_event(task, build_event(EventType.DELTA, **separators))
        from lib.tasks_pkg.context_composer import append_injection
        append_injection(
            messages, 'intent_stall', _stall_text, task=task,
            round_num=round_num, action='continue', reason='intent_stall')
        from lib.tasks_pkg.stream_handler._intent_stall import (
            build_stall_nudge_record as _build_stall_record,
        )
        try:
            task.setdefault('_stallNudges', []).append(
                _build_stall_record(task, round_num))
        except Exception as _sn_e:  # a chip must never break the loop
            logger.warning('[%s] stall-nudge chip record failed: %s',
                           tid, _sn_e)
        logger.info(
            '[%s] ↻ Intent-stall nudge at round %d: previous tool '
            'round failed and this round was prose-only with no tool '
            'calls — re-driving once. model=%s content=%dchars',
            tid, round_num, model, len(round_content))
        emit_phase(task, Phase.INTENT_STALL_NUDGE,
                   attempt=_stall_nudges + 1,
                   max=1,
                   detail='↻ Previous tool call did not run — nudging the '
                          'model to continue…',
                   detailKey='stream.phase.intentStallNudge')
        result['action'] = 'continue'
        return result
    if _stall_reason not in ('prev_tool_ok', 'no_tool_rounds',
                             'no_content', 'has_tool_calls'):
        logger.debug(
            '[%s] intent-stall nudge skipped at round %d: %s',
            tid, round_num, _stall_reason)
    return None


def _analyse_tool_call_round(assistant_msg, last_finish_reason, task, tid, model,
                             round_num, premature_retry_count, messages, result, usage):
    """Decide a round that returned tool calls.

    An output-token limit continues the same reasoning, an incomplete tool
    stream is recovered before dispatch, and validated calls proceed.
    """
    if (last_finish_reason in ('length', 'max_tokens')
            and not task.get('aborted') and not task.get('error')):
        from lib.tasks_pkg.stream_handler._terminal_recovery import (
            _continue_from_output_limit,
        )
        return _continue_from_output_limit(
            assistant_msg, task, round_num=round_num, model=model,
            result=result, usage=usage, messages=messages)

    tool_stream_recovery = recover_incomplete_tool_stream(
        task=task, result=result, assistant_msg=assistant_msg, usage=usage,
        round_num=round_num, phase_retry_count=premature_retry_count,
        tid=tid, model=model)
    if tool_stream_recovery is not None:
        return tool_stream_recovery

    # A validated tool call is deliverable progress. A later no-actionable
    # incident is isolated and may use the remaining phase-wide recovery budget.
    retry_budget._clear_no_actionable_retry_streak(task)
    task.pop('_output_limit_recovery_count', None)

    # assistant_msg has tool_calls → proceed to tool execution (or check budget)
    return result


def _deliberate_silence_or_denied(task, assistant_msg, messages, last_finish_reason, usage,
                                 result, round_num):
    """Deliberate silence, or a denied declaration whose public text was reset.

    ``project_terminal_control_text`` keeps the provider's declaration for
    replay; a refused one resets public text to empty, so the ordinary
    empty-stop recovery must treat it as an empty stop rather than an answer
    that would have shown the control token. Returns ``result`` when silence
    was declared, ``True`` when it was refused, else ``None``.
    """
    from lib.tasks_pkg.stream_handler._router_silence import project_terminal_control_text
    if last_finish_reason not in ('stop', 'end_turn') or (usage or {}).get('_stream_anomaly'):
        return None
    silent, rejected = project_terminal_control_text(
        task, assistant_msg, messages, llm_round=round_num)
    if silent:
        result['action'] = 'break'
        result['loop_exit_reason'] = f'deliberate_silence_round_{round_num}'
        return result
    return rejected or None


def analyse_stream_result(
    assistant_msg, last_finish_reason, task, tid, model,
    round_num, _premature_retry_count, messages, usage=None,
):
    """Return the break/continue/proceed decision for one streamed round.

    A task-owned phase counter overrides the legacy caller counter so retries
    remain bounded across Worker/Planner rounds. Zero-byte recovery also writes
    ``_force_rotate_pair`` for the next dispatch. Transport recovery never
    appends to ``messages``: a retry resends the request the provider already
    saw. The returned mapping owns the updated retry count, finish reason,
    loop-exit cause, and abort phase.
    """
    if '_premature_retry_count_phase' in task:
        _premature_retry_count = int(task.get('_premature_retry_count_phase') or 0)
        _maybe_audit_phase_scope()

    result = {
        'action': 'proceed',
        'loop_exit_reason': None,
        'abort_detected_phase': None,
        'premature_retry_count': _premature_retry_count,
        'last_finish_reason': last_finish_reason,
    }

    # ── Error finish reason → break ──
    if last_finish_reason == 'error':
        result['action'] = 'break'
        result['loop_exit_reason'] = f'finish_reason_error_round_{round_num}'
        logger.error(
            '[%s] ✕ Loop breaking due to finish_reason=error at round %d. '
            'error=%s content=%dchars',
            tid, round_num, task.get('error', 'none'),
            len(task.get('content') or ''),
        )
        return result

    # ── No tool calls returned ──
    if not assistant_msg.get('tool_calls'):
        # Check if abort happened mid-stream
        if task['aborted']:
            result['action'] = 'break'
            result['abort_detected_phase'] = f'post_stream_round_{round_num}'
            result['loop_exit_reason'] = f'aborted_post_stream_round_{round_num}'
            logger.debug(
                '[%s] Abort detected after LLM stream (round %d, model=%s). '
                'Model returned no tool_calls — likely interrupted mid-generation. '
                'content=%dchars',
                tid, round_num, model, len(task.get('content') or ''),
            )
            return result

        program_result = _handle_pending_program_continuation(
            task,
            assistant_msg,
            messages,
            result,
            usage=usage,
            tid=tid,
            round_num=round_num,
        )
        if program_result is not None:
            # The opaque program state is protocol-level deliverable progress;
            # a later deadline is isolated rather than part of the prior streak.
            retry_budget._clear_no_actionable_retry_streak(task)
            return program_result


        rejected_empty = _deliberate_silence_or_denied(task, assistant_msg, messages,
                                          last_finish_reason, usage, result, round_num)

        from lib.tasks_pkg.stream_handler._terminal_recovery import (
            recover_abnormal_terminal,
        )
        terminal_result = recover_abnormal_terminal(
            assistant_msg, last_finish_reason, task,
            round_num=round_num, model=model, result=result, usage=usage,
            messages=messages, silence_refused=bool(rejected_empty),
        )
        if terminal_result is not None:
            return terminal_result
        round_thinking = assistant_msg.get('reasoning_content', '') or ''
        round_content = assistant_msg.get('content', '') or ''

        # Real SSE chunk count distinguishes a true zero-byte stream from a
        # later transport cut; the remaining fields enrich diagnosis/events.
        (_trace_id, _resp_trace, _stream_elapsed_ms, _stream_anomaly,
         _empty_stop, _route_id, _route_mode, _failure_stage,
         _semantic_progress_timeout, _chunks_received) = _stream_diagnostics(usage)
        # A denied silence declaration left no public text: recover it as an
        # empty stop instead of settling an empty answer.
        _empty_stop = _empty_stop or rejected_empty

        _is_zero_byte = bool(
            _rust_bridge.call(
                'stream_handler.is_zero_byte_stream',
                {
                    'round_content': round_content,
                    'round_thinking': round_thinking,
                    'stream_anomaly': bool(_stream_anomaly),
                    'empty_stop': bool(_empty_stop),
                    'chunks_received': _chunks_received,
                    'stream_elapsed_ms': float(_stream_elapsed_ms or 0),
                },
                sanitize=True,
            )
        )

        abnormal_result = _handle_empty_abnormal_stream(
            task=task,
            result=result,
            usage=usage,
            tid=tid,
            model=model,
            round_num=round_num,
            phase_retry_count=_premature_retry_count,
            round_thinking=round_thinking,
            round_content=round_content,
            trace_id=_trace_id,
            resp_trace=_resp_trace,
            stream_elapsed_ms=_stream_elapsed_ms,
            stream_anomaly=_stream_anomaly,
            empty_stop=_empty_stop,
            route_id=_route_id,
            route_mode=_route_mode,
            failure_stage=_failure_stage,
            semantic_progress_timeout=_semantic_progress_timeout,
            is_zero_byte=_is_zero_byte,
        )
        if abnormal_result is not None:
            return abnormal_result

        response_recovery = recover_response_artifacts(
            task=task, result=result, messages=messages, usage=usage,
            tid=tid, model=model,
            round_num=round_num, phase_retry_count=_premature_retry_count,
            round_thinking=round_thinking, round_content=round_content,
            trace_id=_trace_id, elapsed_ms=_stream_elapsed_ms,
            empty_stop=_empty_stop, is_zero_byte=_is_zero_byte)
        if response_recovery is not None:
            return response_recovery

        missing_payload_recovery = recover_missing_tool_payload(
            task=task, result=result, usage=usage,
            last_finish_reason=last_finish_reason, round_num=round_num,
            phase_retry_count=_premature_retry_count, tid=tid, model=model,
            trace_id=_trace_id)
        if missing_payload_recovery is not None:
            return missing_payload_recovery

        if _stream_anomaly:
            return _handle_stream_anomaly(
                task=task,
                result=result,
                round_content=round_content,
                premature_retry_count=_premature_retry_count,
                tid=tid,
                model=model,
                round_num=round_num,
                trace_id=_trace_id,
                empty_stop=_empty_stop,
            )

        if last_finish_reason == 'stop':
            commentary_result = _handle_commentary_continuation(
                task, assistant_msg, messages, result, tid=tid, round_num=round_num)
            if commentary_result is not None:
                return commentary_result

        # ── Intent-stall nudge () ──
        stall_result = _handle_intent_stall_nudge(
            task, assistant_msg, messages, result, tid=tid, model=model,
            round_num=round_num, round_content=round_content,
            round_thinking=round_thinking)
        if stall_result is not None:
            return stall_result

        if (last_finish_reason == 'stop'
                and isinstance(task.get('_invocationOutputSchema'), dict)):
            contract_result = _handle_output_contract(
                task, assistant_msg, messages, result, tid=tid,
                round_num=round_num, round_content=round_content)
            if contract_result is not None:
                return contract_result

        # Normal exit — model returned content without tool calls
        result['action'] = 'break'
        result['loop_exit_reason'] = f'no_tool_calls_round_{round_num}'

        # Missing tool payloads were already claimed by their recovery owner.
        logger.debug(
            '[%s] Loop ending normally: model=%s returned text without '
            'tool_calls at round %d. finish_reason=%s content=%dchars',
            tid, model, round_num, result['last_finish_reason'],
            len(task.get('content') or ''),
        )
        return result

    return _analyse_tool_call_round(
        assistant_msg, last_finish_reason, task, tid, model, round_num,
        _premature_retry_count, messages, result, usage)

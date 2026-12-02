"""Provider-neutral abnormal terminal recovery at the post-stream boundary (Rust-backed)."""

from lib.agent_core.events import Phase, emit_phase
from lib.tasks_pkg.segments import _rust_bridge

ABNORMAL_TERMINAL_RECOVERY_MAX = 2
TERMINAL_RESPONSE_RECOVERY_NOTICE = (
    '[SYSTEM: TERMINAL RESPONSE RECOVERY]\n'
    'Your last response ended without usable assistant text '
    'or a tool call. Continue the current authorized task from '
    'the preserved tool results. If more work is needed, use '
    'the native tool schema. Otherwise provide a final answer, '
    'or state the specific blocker or required user input. '
    'Do not repeat operations with execution receipts.'
)
REFUSED_SILENCE_RECOVERY_NOTICE = (
    '[SYSTEM: TERMINAL RESPONSE RECOVERY]\n'
    'Your last response was the [SILENT] declaration, and it was refused: '
    'this Turn may not end silently. Only a Global Router reply to a nonhuman '
    'notice, with no owner message steered into its Turn, may end with [SILENT]. '
    'Write a brief reply now, or continue with the native tool schema if more '
    'work is needed. Do not answer [SILENT] again, and do not repeat operations '
    'with execution receipts.'
)
OUTPUT_LIMIT_FINISH_REASONS = {'length', 'max_tokens'}
OUTPUT_LIMIT_RECOVERY_NOTICE = (
    '[SYSTEM: OUTPUT LIMIT RECOVERY]\n'
    'Your last response reached the output-token limit. Its generated '
    'analysis and text are preserved above; no tool call from it ran. '
    'Resume directly from that work instead of restarting or repeating it. '
    'Provide the requested deliverable, preserving the original task '
    'requirements and required output format; if more work is needed and '
    'a native tool is available, issue one complete call with its schema. '
    'Do not replace requested code or structured output with a short status '
    'note, and do not repeat operations that already have receipts.'
)
OUTPUT_LIMIT_EXHAUSTED_MESSAGE = (
    'Model repeatedly reached the output-token limit without '
    'a usable answer or a complete tool call.'
)
OUTPUT_LIMIT_EXHAUSTED_HINT = (
    '• 这不是网络中断：模型把整轮输出预算都用在思考上，没有产出答复或工具调用。\n'
    '• 直接 Retry 很可能重复同样结果。请降低或关闭思考（thinking）、换一个模型，'
    '或把任务拆小后再试。\n'
    '• This is not a network cut: the model spent the whole output budget on '
    'reasoning and produced no answer or tool call.\n'
    '• A plain Retry will likely repeat it. Lower or disable thinking, switch '
    'models, or split the task, then retry.'
)


def abnormal_terminal_kind(assistant_msg, finish_reason, task, usage=None):
    """Classify missing terminal output, excluding real tools and cancellation."""
    return _rust_bridge.call(
        'stream_handler.abnormal_terminal_kind',
        {
            'assistant_msg': assistant_msg,
            'finish_reason': finish_reason or '',
            'task': task,
            'usage': usage,
        },
        sanitize=True,
    )


def recover_abnormal_terminal(
    assistant_msg,
    finish_reason,
    task,
    *,
    round_num,
    model,
    result,
    usage=None,
    messages=None,
    silence_refused=False,
):
    """Return a retry/failure directive or None; at most two retries per task."""
    from lib.llm.terminal_tool_text import classify_longcat_tool_text

    profile = (task.get('config') or {}).get('harnessProfile', 'auto')
    if classify_longcat_tool_text(
        assistant_msg.get('content'),
        profile=profile,
        model=model,
        has_native_tool_calls=bool(assistant_msg.get('tool_calls')),
    ):
        usage = dict(usage or {}, _unresolved_tool_marker=True)
    kind = abnormal_terminal_kind(assistant_msg, finish_reason, task, usage)
    if kind is None:
        return None
    task['_suppress_whole_turn_retry_to_preserve_partial'] = True
    if kind == 'output_limit':
        return _continue_from_output_limit(
            assistant_msg,
            task,
            round_num=round_num,
            model=model,
            result=result,
            usage=usage,
            messages=messages,
        )
    attempts = max(
        int(task.get('_abnormal_terminal_recovery_count') or 0),
        int(result.get('premature_retry_count') or 0),
    )
    decision = dict(result)
    if attempts < ABNORMAL_TERMINAL_RECOVERY_MAX:
        attempts += 1
        task['_abnormal_terminal_recovery_count'] = attempts
        decision['premature_retry_count'] = attempts
        if '_premature_retry_count_phase' in task:
            task['_premature_retry_count_phase'] = attempts
        if messages is not None:
            text = (
                '[SYSTEM: TOOL PROTOCOL RECOVERY]\n'
                'Your last response contained an unexecuted tool-call packet. '
                'No operation from that text was executed. Continue from the '
                'preserved tool results and reissue the intended next operation '
                'using the provided native tool schema, not XML tags. Do not '
                'repeat operations that already have execution receipts.'
            )
            if kind == 'empty_stop' and silence_refused:
                text = REFUSED_SILENCE_RECOVERY_NOTICE
            elif kind != 'unresolved_tool_marker':
                text = TERMINAL_RESPONSE_RECOVERY_NOTICE
            from lib.tasks_pkg.context_composer import append_injection
            append_injection(
                messages,
                'terminal_recovery',
                text,
                task=task,
                round_num=round_num,
                action='continue',
                reason=kind,
            )
        emit_phase(
            task,
            Phase.RETRYING,
            attempt=attempts,
            max=ABNORMAL_TERMINAL_RECOVERY_MAX,
            bucket=kind,
            detail=(
                'Model ended without a usable terminal response; '
                'continuing from preserved tool results '
                f'({attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX}).'
            ),
        )
        decision['action'] = 'continue'
        return decision

    from lib.error_envelope import make_envelope
    task['error'] = make_envelope(
        'abnormal_stop',
        message=(
            'Model repeatedly returned no usable terminal response '
            f'({kind}); bounded recovery exhausted.'
        ),
        detail=(
            'Model repeatedly ended without a usable terminal response; '
            'the two per-task recovery attempts are exhausted. '
            'Completed tool operations and their results were preserved.'
        ),
        model=model,
        context=f'round-{round_num}',
        source='llm-stream',
        raw=(
            f'bucket={kind} attempts={attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX} '
            f"trace_id={str((usage or {}).get('trace_id') or '')[:160]}"
        ),
    )
    decision.update(
        action='break',
        last_finish_reason='abnormal_stop',
        loop_exit_reason=f'abnormal_terminal_retries_exhausted_round_{round_num}',
    )
    return decision


def _continue_from_output_limit(
    assistant_msg,
    task,
    *,
    round_num,
    model,
    result,
    usage,
    messages,
):
    decision = dict(result)
    task['_suppress_whole_turn_retry_to_preserve_partial'] = True
    attempts = int(task.get('_output_limit_recovery_count') or 0)
    if attempts >= ABNORMAL_TERMINAL_RECOVERY_MAX:
        if (assistant_msg.get('content') or '').strip():
            decision.update(
                action='break',
                last_finish_reason='length',
                loop_exit_reason=f'output_limit_round_{round_num}',
            )
            return decision
        from lib.error_envelope import make_envelope
        task['error'] = make_envelope(
            'abnormal_stop',
            message=OUTPUT_LIMIT_EXHAUSTED_MESSAGE,
            detail=(
                'The cut response and completed tool results were preserved. '
                'The existing two-attempt terminal recovery budget is exhausted.'
            ),
            hint=OUTPUT_LIMIT_EXHAUSTED_HINT,
            model=model,
            context=f'round-{round_num}',
            source='llm-stream',
            raw=(
                f'bucket=output_limit attempts={attempts}/'
                f'{ABNORMAL_TERMINAL_RECOVERY_MAX} '
                f"trace_id={str((usage or {}).get('trace_id') or '')[:160]}"
            ),
        )
        decision.update(
            action='break',
            last_finish_reason='abnormal_stop',
            loop_exit_reason=f'output_limit_exhausted_round_{round_num}',
        )
        return decision

    attempts += 1
    task['_output_limit_recovery_count'] = attempts
    plan = _rust_bridge.call(
        'stream_handler.build_output_limit_continuation',
        {'assistant_msg': assistant_msg, 'base_notice': OUTPUT_LIMIT_RECOVERY_NOTICE},
        sanitize=True,
    )
    from lib.tasks_pkg.assistant_messages import append_assistant_prose_message
    append_assistant_prose_message(messages, plan['cut'], task=task)
    from lib.tasks_pkg.context_composer import append_injection
    append_injection(
        messages,
        'output_limit_recovery',
        plan['text'],
        task=task,
        round_num=round_num,
        action='continue',
        reason='output_limit',
    )
    emit_phase(
        task,
        Phase.RETRYING,
        attempt=attempts,
        max=ABNORMAL_TERMINAL_RECOVERY_MAX,
        bucket='output_limit',
        detail=(
            'Output limit reached; resuming from the preserved response '
            f'({attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX}).'
        ),
    )
    decision['action'] = 'continue'
    return decision

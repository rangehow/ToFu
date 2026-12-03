# HOT_PATH
"""Human-facing ``ask_human`` and structured-checklist handlers.

This module owns the handler dependency bindings used by tests and runtime.
A Project Router's question is also relayed to the owner's Global Router
(``lib.router.relay.relay_project_question``, docs/ROUTER.md R3).
"""

from __future__ import annotations

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.executor import (
    _build_simple_meta,
    _finalize_tool_round,
    tool_registry,
)
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

def _question_has_reader(task):
    """Whether a person reads this task's questions.

    Besides attended chat tasks, the currently bound project Coordinator's own
    root task qualifies even when unattended (a result-driven continuation):
    its conversation is the user's channel. A failed role lookup has no reader.
    """
    if not task.get('_attended'):
        try:
            from lib.tasks_pkg.coordinator_policy import coordinator_scope
            return coordinator_scope(task) is not None
        except Exception:
            logger.warning('[Executor] ask_human: Coordinator role lookup failed; '
                           'treating task=%s as unattended',
                           task_log_tag(task.get('id', '?')), exc_info=True)
            return False
    return True


def _is_human_author(author, owner):
    if not isinstance(author, dict) or author.get('actor') != 'human':
        return False
    from lib.turn_initiation import require_human_turn, steer_author_turn
    try:
        require_human_turn(steer_author_turn(author), user_id=owner)
    except ValueError:
        return False
    except Exception:
        # An unreadable authority delays the answer to the next poll, like a receipt read.
        logger.warning('[Executor] ask_human: steer author verification failed', exc_info=True)
        return False
    return True


def _human_message_pending(task):
    """Whether a human chat message waits in this turn's steer lane.

    The lane also carries nonhuman input (channel events, relayed reports and
    questions, forwarded context; docs/ROUTER.md). The steer seam records a
    human author only for human input (``turn_initiation.steer_author``), and a
    Global Router forward of the owner's message counts only once
    ``require_human_turn`` verifies it (R2), so only the owner's own words can
    answer or supersede a question.
    """
    from lib.agent_inbox import pending_items
    from lib.tasks_pkg.manager import task_user_id
    owner = task_user_id(task)
    return any(_is_human_author(item.get('steerAuthor'), owner)
               for item in pending_items(task['convId'], modes=['user-steer']))


def _await_answer(task, guidance_id, publish_request):
    """Wait for the card answer; a human chat message sent into this turn ends the wait.

    Returns ``(response, superseded)``. The shared wait reads an accepted answer
    before this check, so an answer that arrived first still wins; Stop keeps
    its abort result because the caller checks ``aborted`` first.
    """
    from lib.tasks_pkg.human_guidance import request_human_guidance
    conversation_id = task.get('convId')
    if not conversation_id:
        return request_human_guidance(
            guidance_id, task=task, on_registered=publish_request), False
    replied = False

    def replied_in_chat():
        nonlocal replied
        replied = replied or _human_message_pending(task)
        return replied

    response = request_human_guidance(
        guidance_id, task=task, on_registered=publish_request,
        abort_check=replied_in_chat)
    return response, response is None and replied


def _relay_to_global_router(task, tc_id, round_entry, blocking):
    """A Project Router's question also reaches the owner's Global Router (docs/ROUTER.md R3).

    The notice points at this card; a relay failure never fails the question.
    The question is also indexed for the digest and the cross-project view
    (docs/ROUTER.md R10 "Owner question unanswered").
    """
    try:
        from lib.tasks_pkg.coordinator_policy import coordinator_scope
        scope = coordinator_scope(task)
        if scope is None:
            return
        question = {
            'projectPath': scope['project_path'], 'coordinatorId': scope['conversation_id'],
            'turnId': task['_turnId'], 'toolCallId': tc_id, 'guidanceId': round_entry['guidanceId'],
            'blocking': blocking, 'question': round_entry['guidanceQuestion'],
            'options': round_entry['guidanceOptions'],
            'questions': round_entry.get('guidanceBatchQuestions') or []}
        from lib.router.proactive.questions import record_question
        try:
            record_question(scope['user_id'], question)
        except Exception:
            logger.warning('[Executor] owner question index failed: guidance_id=%s',
                           round_entry.get('guidanceId'), exc_info=True)
        from lib.router.relay import relay_project_question
        relay_project_question(scope['user_id'], question)
    except Exception:
        logger.warning('[Executor] ask_human: Global Router question relay failed: '
                       'guidance_id=%s, task=%s', round_entry.get('guidanceId'),
                       task_log_tag(task.get('id', '?')), exc_info=True)


def _record_owner_answer(task, guidance_id):
    """The answer reached this task's model: the owner's request for this reply (docs/ROUTER.md R9).

    Only the owner's durable answer command resolves a card, so the project
    dispatch source admits it like a steered owner message
    (``lib.project_dispatch.delegation._answered_owner_source``).
    """
    from lib.project_dispatch.delegation import OWNER_ANSWERS_KEY
    task[OWNER_ANSWERS_KEY] = (*(task.get(OWNER_ANSWERS_KEY) or ()), guidance_id)


def _handle_withdraw_question(task, fn_name, tc_id, withdraw, rn, round_entry):
    """The ask_human ``withdraw`` action: a lead withdraws its own open owner question.

    Only a bound lead's question is indexed (``_relay_to_global_router``), so
    only a bound lead can withdraw, and only a question of its own conversation
    (``lib.router.proactive.questions.withdraw_question``). The receipt text,
    title, badge and round updates are Rust-owned.
    """
    from lib.router.proactive.questions import QuestionNotWithdrawable, withdraw_question
    withdraw = withdraw if isinstance(withdraw, dict) else {}
    guidance_id = str(withdraw.get('guidance_id') or '').strip()
    reason = str(withdraw.get('reason') or '').strip()
    refusal = None
    card = ''
    if not guidance_id:
        refusal = 'withdraw.guidance_id is required (the hg_ id of your open question).'
    else:
        try:
            from lib.tasks_pkg.coordinator_policy import coordinator_scope
            scope = coordinator_scope(task)
        except Exception:
            logger.warning('[Executor] ask_human withdraw: lead role lookup failed, task=%s',
                           task_log_tag(task.get('id', '?')), exc_info=True)
            scope = None
        if scope is None:
            refusal = ('Only a bound lead (project Coordinator or Global Router) withdraws '
                       'owner questions, and only its own.')
        else:
            try:
                _record, card = withdraw_question(
                    scope['user_id'], scope['conversation_id'], guidance_id, reason=reason,
                    live_rounds=task.get('toolRounds'))
            except QuestionNotWithdrawable as error:
                refusal = f'Cannot withdraw {guidance_id}: {error}.'
    built = _rust_bridge.call(
        'handlers.build_withdraw_question_outcome',
        {'withdraw': withdraw, 'refusal': refusal or '', 'card': card or ''},
        sanitize=True,
    )
    tool_content = str(built['tool_content'])
    if built.get('ok'):
        logger.info('[Executor] ask_human withdrew owner question: guidance_id=%s, card=%s, task=%s',
                    guidance_id, card, task_log_tag(task.get('id', '?')))
    else:
        logger.info('[Executor] ask_human withdraw refused: guidance_id=%s, task=%s',
                    guidance_id, task_log_tag(task.get('id', '?')))
    meta_spec = built.get('meta_spec') or {}
    meta = _build_simple_meta(
        fn_name, tool_content, source=str(meta_spec.get('source') or 'HumanGuidance'),
        title=str(meta_spec.get('title') or ''),
        snippet=str(meta_spec.get('snippet') or ''),
        badge=str(meta_spec.get('badge') or ''),
        extra=meta_spec.get('extra'))
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False


def _finalize_human_meta(task, fn_name, rn, round_entry, tool_content, meta_spec):
    """Settle one Rust-described human-guidance meta spec."""
    if not isinstance(meta_spec, dict):
        return
    meta = _build_simple_meta(
        fn_name, tool_content,
        source=str(meta_spec.get('source') or 'HumanGuidance'),
        title=str(meta_spec.get('title') or ''),
        snippet=str(meta_spec.get('snippet') or ''),
        badge=str(meta_spec.get('badge') or ''),
        extra=meta_spec.get('extra'))
    _finalize_tool_round(task, rn, round_entry, [meta])


def _finalize_human_outcome(task, fn_name, rn, round_entry, prepared, outcome, **extra):
    """Apply one Rust-owned ask_human outcome (content, round updates, meta)."""
    payload = {
        'outcome': str(outcome or ''),
        'mode': str(prepared.get('mode') or ''),
        'guidance_id': str(prepared.get('guidance_id') or ''),
        'question': str(prepared.get('question') or ''),
        'response_type': str(prepared.get('response_type') or ''),
        'questions': list(prepared.get('questions') or ()),
        **extra,
    }
    built = _rust_bridge.call(
        'handlers.build_ask_human_outcome', payload, sanitize=True)
    round_entry.update(built.get('round_updates') or {})
    tool_content = str(built.get('tool_content') or '')
    _finalize_human_meta(
        task, fn_name, rn, round_entry, tool_content, built.get('meta_spec'))
    return tool_content, built


@tool_registry.handler('ask_human', category='human_guidance',
                       description='Ask the user a question and wait for their response')
def _handle_ask_human(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    """Handle ask_human tool — block until the user responds unless blocking=false."""
    from lib.ids import short_id

    guidance_id = short_id('hg_', 12)
    prepared = _rust_bridge.call(
        'handlers.prepare_ask_human_request',
        {
            'fn_args': fn_args,
            'guidance_id': guidance_id,
            'rn': rn,
            'tc_id': tc_id,
        },
        sanitize=True,
    )
    mode = str(prepared.get('mode') or '')
    if mode == 'withdraw':
        return _handle_withdraw_question(
            task, fn_name, tc_id, prepared.get('withdraw'), rn, round_entry)
    if mode == 'batch':
        return _handle_ask_human_batch(
            task, tc, fn_name, tc_id, fn_args, rn, round_entry,
            cfg, project_path, project_enabled, prepared)
    if mode == 'missing_question':
        logger.warning('[Executor] ask_human called with empty question, task=%s',
                       task_log_tag(task.get('id', '?')))
        tool_content = str(prepared.get('tool_content') or '')
        _finalize_human_meta(
            task, fn_name, rn, round_entry, tool_content, prepared.get('meta_spec'))
        return tc_id, tool_content, False

    guidance_id = str(prepared.get('guidance_id') or guidance_id)
    question = str(prepared.get('question') or '')
    response_type = str(prepared.get('response_type') or 'free_text')
    options = list(prepared.get('options') or ())

    round_entry.update(prepared.get('round_updates') or {})
    logger.info('[Executor] ask_human: question=%.200s, type=%s, '
                'options=%d, guidance_id=%s, task=%s',
                question, response_type, len(options), guidance_id,
                task_log_tag(task.get('id', '?')))

    def publish_request():
        append_event(task, dict(prepared['event']))

    if not _question_has_reader(task):
        publish_request()
        logger.warning('[Executor] ask_human in an unattended execution mode '
                       '(no interactive session) — returning sentinel instead '
                       'of blocking: guidance_id=%s, task=%s',
                       guidance_id, task_log_tag(task.get('id', '?')))
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'unattended')
        return tc_id, tool_content, False
    blocking = bool(prepared.get('blocking'))
    _relay_to_global_router(task, tc_id, round_entry, blocking)
    if not blocking:
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'nonblocking')
        return tc_id, tool_content, False
    logger.info('[Executor] ask_human blocking indefinitely for user '
                'response: guidance_id=%s, task=%s',
                guidance_id, task_log_tag(task.get('id', '?')))
    user_response, superseded = _await_answer(task, guidance_id, publish_request)

    if task.get('aborted') or (user_response is None and not superseded):
        logger.warning('[Executor] ask_human aborted/cancelled: '
                       'guidance_id=%s, task=%s, aborted=%s — round left '
                       'awaiting_human so the turn settlement keeps '
                       'offering the answer_guidance late-answer resume',
                       guidance_id, task_log_tag(task.get('id', '?')),
                       task.get('aborted', False))
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'aborted')
        return tc_id, tool_content, False
    if superseded:
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'superseded')
        return tc_id, tool_content, False
    _record_owner_answer(task, guidance_id)
    tool_content, _built = _finalize_human_outcome(
        task, fn_name, rn, round_entry, prepared, 'answered',
        user_response=str(user_response or ''))
    logger.info('[Executor] ask_human received response: '
                'guidance_id=%s, response_len=%d, task=%s',
                guidance_id, len(user_response or ''),
                task_log_tag(task.get('id', '?')))
    return tc_id, tool_content, False


def _normalize_batch_questions(questions):
    """Validate and normalize the questions[] array for batch mode."""
    return list(
        _rust_bridge.call(
            'handlers.normalize_batch_questions',
            {'questions': list(questions or ())},
            sanitize=True,
        )
    )


def _handle_ask_human_batch(task, tc, fn_name, tc_id, fn_args, rn,
                            round_entry, cfg, project_path, project_enabled,
                            raw_questions):
    """Handle ask_human batch mode — block until the user answers all questions.

    ``raw_questions`` is normally the Rust-prepared request from
    :func:`_handle_ask_human`; a raw ``questions[]`` list is accepted for the
    direct-call compatibility of existing tests and callers.
    """
    if isinstance(raw_questions, dict) and 'mode' in raw_questions:
        prepared = raw_questions
    else:
        from lib.ids import short_id
        questions = _normalize_batch_questions(raw_questions)
        if len(questions) < 2:
            # Fall back to single-question mode with the first valid question.
            fn_args = {key: value for key, value in fn_args.items()
                       if key != 'questions'}
            if questions:
                fn_args['question'] = questions[0]['question']
                fn_args['response_type'] = questions[0]['response_type']
                fn_args['options'] = questions[0]['options']
            return _handle_ask_human(
                task, tc, fn_name, tc_id, fn_args, rn, round_entry,
                cfg, project_path, project_enabled)
        prepared = _rust_bridge.call(
            'handlers.prepare_ask_human_request',
            {
                'fn_args': {**fn_args, 'questions': list(raw_questions or ())},
                'guidance_id': short_id('hg_', 12),
                'rn': rn,
                'tc_id': tc_id,
            },
            sanitize=True,
        )
    guidance_id = str(prepared.get('guidance_id') or '')
    questions = list(prepared.get('questions') or ())
    logger.info('[Executor] ask_human batch: %d questions, guidance_id=%s, '
                'task=%s', len(questions), guidance_id,
                task_log_tag(task.get('id', '?')))

    round_entry.update(prepared.get('round_updates') or {})

    def publish_request():
        append_event(task, dict(prepared['event']))

    if not _question_has_reader(task):
        publish_request()
        logger.warning('[Executor] ask_human batch in an unattended execution '
                       'mode — returning sentinel: guidance_id=%s, task=%s',
                       guidance_id, task_log_tag(task.get('id', '?')))
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'unattended')
        return tc_id, tool_content, False
    blocking = bool(prepared.get('blocking'))
    _relay_to_global_router(task, tc_id, round_entry, blocking)
    if not blocking:
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'nonblocking')
        return tc_id, tool_content, False
    logger.info('[Executor] ask_human batch blocking indefinitely for '
                'user response: guidance_id=%s, task=%s',
                guidance_id, task_log_tag(task.get('id', '?')))
    user_response, superseded = _await_answer(task, guidance_id, publish_request)

    if task.get('aborted') or (user_response is None and not superseded):
        logger.warning('[Executor] ask_human batch aborted/cancelled: '
                       'guidance_id=%s, task=%s, aborted=%s — round left '
                       'awaiting_human so the turn settlement keeps '
                       'offering the answer_guidance late-answer resume',
                       guidance_id, task_log_tag(task.get('id', '?')),
                       task.get('aborted', False))
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'aborted')
        return tc_id, tool_content, False
    if superseded:
        tool_content, _built = _finalize_human_outcome(
            task, fn_name, rn, round_entry, prepared, 'superseded')
        return tc_id, tool_content, False

    _record_owner_answer(task, guidance_id)
    tool_content, built = _finalize_human_outcome(
        task, fn_name, rn, round_entry, prepared, 'answered',
        user_response=str(user_response or ''))
    logger.info('[Executor] ask_human batch received %d answers: '
                'guidance_id=%s, task=%s',
                int(built.get('answers_count') or 0), guidance_id,
                task_log_tag(task.get('id', '?')))
    return tc_id, tool_content, False


def _todo_board_failure(task, fn_name, tc_id, rn, round_entry, error):
    """Finalize an uncertain or committed board failure without a false rejection."""
    from lib.conversations.coordinator_tools import failed_result, refusal_payload
    content = failed_result(refusal_payload('update_task_progress', error))
    meta = _build_simple_meta(fn_name, content, source='Checklist',
                              title='Task board update needs reconciliation',
                              snippet=str(error)[:200], extra=getattr(error, 'progress_view', None) or {})
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, content, False


@tool_registry.handler('todo_write', category='task',
                       description='Maintain the structured task checklist')
def _handle_todo_write(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    """Apply one flat progress snapshot and finalize its receipt.

    Note: NOT a state-changing tool (no file mutation) — so it correctly does
    NOT reset the zero-deliverable streak; the two guards stay orthogonal.
    """
    from lib.conversations.coordinator_progress import (
        ProgressPostCommitError, ProgressWriteUnconfirmed, plan_publication)
    from lib.tools.todo import apply_todo_write_to_task, public_todo_state

    # A board-keeping Coordinator's checklist is its task board: one progress source.
    try:
        todos, tool_content, outcome = apply_todo_write_to_task(
            task, fn_args, publish=plan_publication(task, round_entry=round_entry))
    except (ProgressPostCommitError, ProgressWriteUnconfirmed) as error:
        return _todo_board_failure(task, fn_name, tc_id, rn, round_entry, error)
    if project_enabled and project_path:
        try:
            from lib.conversations.project_brain import note_todo_signal
            note_todo_signal(
                task,
                project_path,
                todos,
                accepted=not bool(outcome.get('rejected')),
            )
        except Exception as exc:
            # Coordination derivation is fail-soft; a valid checklist must
            # never be rolled back by an unavailable project projection.
            logger.debug('[ProjectBrain] todo signal skipped: %s', exc)
    state = public_todo_state(outcome['state'])
    tm = _rust_bridge.call(
        'handlers.build_todo_write_meta',
        {'todos': todos, 'state': state, 'outcome': outcome, 'tool_content': tool_content},
        sanitize=True)
    logger.info('[Executor] todo_write: %d items, %d done, %d in_progress, '
                'updates=%d noop=%s rejected=%s (task=%s)', tm['total'], tm['done'], tm['in_prog'],
                state.get('update_count', 0), outcome.get('no_op'),
                outcome.get('rejected'), task_log_tag(task.get('id', '?')))
    meta = _build_simple_meta(
        fn_name, tool_content, source='Checklist',
        title=tm['title'], snippet=tm['snippet'], badge=tm['badge'], extra=tm['extra'])
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False

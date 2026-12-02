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

_NONBLOCKING_CONTENT = (
    'Question shown to the user without waiting (id {guidance_id}). Keep working '
    'on whatever does not depend on the answer; if you assume a default meanwhile, '
    'say which. Their reply will arrive later as a normal user message quoting '
    'this question.')
_SUPERSEDED_CONTENT = (
    'The user replied in chat instead of answering this question; their message '
    'follows. Treat it as their answer or new direction.')


def _requests_nonblocking(fn_args):
    return bool(_rust_bridge.call('handlers.requests_nonblocking',
                                  {'fn_args': fn_args}, sanitize=True))


def _clip_human(s: str, limit: int = 2000) -> str:
    return str(_rust_bridge.call('handlers.clip_human_text',
                                 {'text': s or '', 'limit': limit}, sanitize=True)) if s else s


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


def _finalize_nonblocking(task, fn_name, rn, round_entry, title, extra):
    """Settle a shown question at once; its reply arrives as a chat message."""
    round_entry['guidanceBlocking'] = False
    tool_content = _NONBLOCKING_CONTENT.format(guidance_id=extra['guidanceId'])
    logger.info('[Executor] ask_human shown without waiting: guidance_id=%s, '
                'task=%s', extra['guidanceId'], task_log_tag(task.get('id', '?')))
    meta = _build_simple_meta(
        fn_name, tool_content, source='HumanGuidance', title=title,
        snippet='Asked without waiting for an answer', badge='asked',
        extra={**extra, 'blocking': False})
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tool_content


def _finalize_superseded(task, fn_name, rn, round_entry, title, extra):
    """Settle a waiting question the user answered with a chat message instead."""
    round_entry['guidanceSuperseded'] = True
    logger.info('[Executor] ask_human superseded by a chat message: '
                'guidance_id=%s, task=%s', extra['guidanceId'],
                task_log_tag(task.get('id', '?')))
    meta = _build_simple_meta(
        fn_name, _SUPERSEDED_CONTENT, source='HumanGuidance', title=title,
        snippet='The user replied in chat instead', badge='superseded',
        extra=extra)
    _finalize_tool_round(task, rn, round_entry, [meta])
    return _SUPERSEDED_CONTENT


_WITHDRAWN_CONTENT = (
    'Withdrew owner question {guidance_id}: {reason}\n'
    '{card} It no longer counts as an open owner question. The card stays '
    'answerable: if the owner answers it anyway, '
    'his answer still reaches you and overrides this withdrawal and anything '
    'you decided meanwhile.')


def _handle_withdraw_question(task, fn_name, tc_id, withdraw, rn, round_entry):
    """The ask_human ``withdraw`` action: a lead withdraws its own open owner question.

    Only a bound lead's question is indexed (``_relay_to_global_router``), so
    only a bound lead can withdraw, and only a question of its own conversation
    (``lib.router.proactive.questions.withdraw_question``).
    """
    from lib.router.proactive.questions import QuestionNotWithdrawable, withdraw_question
    withdraw = withdraw if isinstance(withdraw, dict) else {}
    guidance_id = str(withdraw.get('guidance_id') or '').strip()
    reason = str(withdraw.get('reason') or '').strip()
    refusal = None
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
    if refusal is not None:
        logger.info('[Executor] ask_human withdraw refused: guidance_id=%s, task=%s',
                    guidance_id, task_log_tag(task.get('id', '?')))
        meta = _build_simple_meta(fn_name, refusal, source='HumanGuidance', title='Question not withdrawn',
                                  snippet=refusal[:200], badge='error')
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, refusal, False
    logger.info('[Executor] ask_human withdrew owner question: guidance_id=%s, card=%s, task=%s',
                guidance_id, card, task_log_tag(task.get('id', '?')))
    tool_content = _WITHDRAWN_CONTENT.format(
        guidance_id=guidance_id, reason=reason,
        card=('Its card is marked withdrawn.' if card != 'unmarked'
              else 'Its card could not be marked (its Turn is running elsewhere or unreadable).'))
    meta = _build_simple_meta(fn_name, tool_content, source='HumanGuidance',
                              title=f'Withdrew question {guidance_id}', snippet=reason[:200],
                              badge='withdrawn', extra={'withdrawnGuidanceId': guidance_id})
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False


@tool_registry.handler('ask_human', category='human_guidance',
                       description='Ask the user a question and wait for their response')
def _handle_ask_human(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    """Handle ask_human tool — block until the user responds unless blocking=false."""
    from lib.ids import short_id

    if fn_args.get('withdraw') is not None:
        return _handle_withdraw_question(task, fn_name, tc_id, fn_args['withdraw'], rn, round_entry)

    # Batch mode: questions[] takes precedence over single-question fields.
    questions = fn_args.get('questions')
    if isinstance(questions, list) and len(questions) >= 2:
        return _handle_ask_human_batch(
            task, tc, fn_name, tc_id, fn_args, rn, round_entry,
            cfg, project_path, project_enabled, questions)

    question = fn_args.get('question', '')
    response_type = fn_args.get('response_type', 'free_text')
    options = list(
        _rust_bridge.call(
            'handlers.normalize_ask_human_options',
            {'options': fn_args.get('options', [])},
            sanitize=True,
        )
    )

    if not question:
        logger.warning('[Executor] ask_human called with empty question, task=%s',
                       task_log_tag(task.get('id', '?')))
        tool_content = 'Error: question parameter is required.'
        meta = _build_simple_meta(
            fn_name, tool_content, source='HumanGuidance',
            title='Missing question', snippet='No question provided',
            badge='error',
        )
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False

    guidance_id = short_id('hg_', 12)
    logger.info('[Executor] ask_human: question=%.200s, type=%s, '
                'options=%d, guidance_id=%s, task=%s',
                question, response_type, len(options), guidance_id,
                task_log_tag(task.get('id', '?')))

    round_entry['status'] = 'awaiting_human'
    round_entry['guidanceId'] = guidance_id
    round_entry['guidanceQuestion'] = question
    round_entry['guidanceType'] = response_type
    round_entry['guidanceOptions'] = options

    def publish_request():
        append_event(task, {
            'type': 'human_guidance_request',
            'roundNum': rn,
            'toolCallId': tc_id,
            'guidanceId': guidance_id,
            'question': question,
            'responseType': response_type,
            'options': options,
        })

    if not _question_has_reader(task):
        publish_request()
        logger.warning('[Executor] ask_human in an unattended execution mode '
                       '(no interactive session) — returning sentinel instead '
                       'of blocking: guidance_id=%s, task=%s',
                       guidance_id, task_log_tag(task.get('id', '?')))
        user_response = None
        tool_content = ('Cannot ask the user in this execution mode — no '
                        'interactive session is available to answer. Proceed '
                        'with your best assumption or use the tools available '
                        'to you to find the answer yourself.')
        # Mark the round resolved (not awaiting_human) so no UI/consumer waits.
        round_entry['status'] = 'unanswerable'
        meta = _build_simple_meta(
            fn_name, tool_content, source='HumanGuidance',
            title=question[:2000],
            snippet='No interactive session — proceeding without an answer',
            badge='unanswerable',
            extra={
                'guidanceId': guidance_id,
                'question': question,
                'responseType': response_type,
                'unanswerable': True,
            },
        )
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False
    guidance_meta = {
        'guidanceId': guidance_id,
        'question': question,
        'responseType': response_type,
    }
    blocking = not _requests_nonblocking(fn_args)
    _relay_to_global_router(task, tc_id, round_entry, blocking)
    if not blocking:
        tool_content = _finalize_nonblocking(
            task, fn_name, rn, round_entry, question[:2000], guidance_meta)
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
        return tc_id, '[Task was aborted while waiting for human guidance]', False
    if superseded:
        tool_content = _finalize_superseded(
            task, fn_name, rn, round_entry, question[:2000], guidance_meta)
        return tc_id, tool_content, False
    _record_owner_answer(task, guidance_id)
    tool_content = f'Human response: {user_response}'
    logger.info('[Executor] ask_human received response: '
                'guidance_id=%s, response_len=%d, task=%s',
                guidance_id, len(user_response), task_log_tag(task.get('id', '?')))

    meta = _build_simple_meta(
        fn_name, tool_content, source='HumanGuidance',
        title=_clip_human(question),
        snippet=_clip_human(user_response or 'No response'),
        badge='answered' if user_response else 'aborted',
        extra={
            'guidanceId': guidance_id,
            'question': question,
            'responseType': response_type,
            'userResponse': user_response,
        },
    )
    _finalize_tool_round(task, rn, round_entry, [meta])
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
    """Handle ask_human batch mode — block until the user answers all questions."""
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

    guidance_id = short_id('hg_', 12)
    logger.info('[Executor] ask_human batch: %d questions, guidance_id=%s, '
                'task=%s', len(questions), guidance_id,
                task_log_tag(task.get('id', '?')))

    summary = str(_rust_bridge.call(
        'handlers.build_ask_human_batch_summary', {'questions': questions}, sanitize=True))

    round_entry['status'] = 'awaiting_human'
    round_entry['guidanceId'] = guidance_id
    round_entry['guidanceQuestion'] = summary
    round_entry['guidanceType'] = 'batch'
    round_entry['guidanceBatchQuestions'] = questions
    round_entry['guidanceOptions'] = []

    def publish_request():
        append_event(task, {
            'type': 'human_guidance_request',
            'roundNum': rn,
            'toolCallId': tc_id,
            'guidanceId': guidance_id,
            'question': summary,
            'responseType': 'batch',
            'batchQuestions': questions,
            'options': [],
        })

    if not _question_has_reader(task):
        publish_request()
        logger.warning('[Executor] ask_human batch in an unattended execution '
                       'mode — returning sentinel: guidance_id=%s, task=%s',
                       guidance_id, task_log_tag(task.get('id', '?')))
        user_response = None
        tool_content = ('Cannot ask the user in this execution mode — no '
                        'interactive session is available to answer. Proceed '
                        'with your best assumption or use the tools available '
                        'to you to find the answer yourself.')
        round_entry['status'] = 'unanswerable'
        meta = _build_simple_meta(
            fn_name, tool_content, source='HumanGuidance',
            title=summary[:200],
            snippet='No interactive session — proceeding without an answer',
            badge='unanswerable',
            extra={
                'guidanceId': guidance_id,
                'question': summary,
                'responseType': 'batch',
                'batchQuestions': questions,
                'unanswerable': True,
            },
        )
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False
    guidance_meta = {
        'guidanceId': guidance_id,
        'question': summary,
        'responseType': 'batch',
        'batchQuestions': questions,
    }
    blocking = not _requests_nonblocking(fn_args)
    _relay_to_global_router(task, tc_id, round_entry, blocking)
    if not blocking:
        tool_content = _finalize_nonblocking(
            task, fn_name, rn, round_entry, summary[:200], guidance_meta)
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
        return tc_id, '[Task was aborted while waiting for human guidance]', False
    if superseded:
        tool_content = _finalize_superseded(
            task, fn_name, rn, round_entry, summary[:200], guidance_meta)
        return tc_id, tool_content, False

    formatted_batch = _rust_bridge.call(
        'handlers.format_batch_answers',
        {'questions': questions, 'user_response': str(user_response or '')},
        sanitize=True,
    )
    answers = formatted_batch['answers']
    _record_owner_answer(task, guidance_id)
    tool_content = formatted_batch['toolContent']
    logger.info('[Executor] ask_human batch received %d answers: '
                'guidance_id=%s, task=%s',
                len(answers), guidance_id, task_log_tag(task.get('id', '?')))

    meta = _build_simple_meta(
        fn_name, tool_content, source='HumanGuidance',
        title=_clip_human(summary),
        snippet=_clip_human(user_response or 'No response'),
        badge='answered' if user_response else 'aborted',
        extra={
            'guidanceId': guidance_id,
            'question': summary,
            'responseType': 'batch',
            'batchQuestions': questions,
            'batchAnswers': answers,
            'userResponse': user_response,
        },
    )
    _finalize_tool_round(task, rn, round_entry, [meta])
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

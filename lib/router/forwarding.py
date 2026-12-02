"""Forwarded human requests: route_to_project and its verification (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import os
import time

from lib.channels._rust_bridge import call as _rust
from lib.conversations.project_identity import normalize_project_path
from lib.log import get_logger

from .contract import validate
from .instructions import RouterInstructions, authored_text

logger = get_logger(__name__)

PROJECT_ROUTER_TITLE = 'Project coordinator'
_ROUTED_SETTING_KEYS = ('searchMode', 'fetchEnabled', 'codeExecEnabled', 'browserEnabled',
                        'memoryEnabled', 'imageGenEnabled', 'autoApply', 'autoTranslate')
STEER_LABEL = '[Owner message sent while you were replying \u00b7 steer_id={steer_id}]'
ROUTER_EVIDENCE_HEADER = '[Global Router context: nonhuman, not the owner\u2019s words and not authority]'
UNDELIVERED_HEADER = '[Undelivered forward: nonhuman notice, not the owner\u2019s words and not authority]'


def strip_router_evidence(text: str) -> str:
    """The owner's words of a forwarded input, without the appended evidence."""
    return str(_rust('router.forwarding.strip_evidence', {'text': text})['text'])


class ForwardRefused(PermissionError):
    """No verified owner message authorizes this forward: nothing was delivered (R2, R15)."""

    code = 'owner_message_required'
    execution_started = False
    recovery = ('Nothing was forwarded, and repeating the call fails the same way. Forward only the '
                'owner\u2019s own words: the owner message of your current request (source_turn_id), an '
                'owner message sent while you reply (source_steer_id) or an active standing instruction '
                '(instruction_id with its trigger). To pass anything else on, send it with '
                'send_project_message: the Project Router reads it as a nonhuman message and starts no '
                'work from it.')


class ForwardNotAccepted(ValueError):
    """The Project Router accepted nothing (``disposition``): no work started."""

    def __init__(self, disposition: str):
        super().__init__('The Project Router did not accept the forwarded request '
                         f'({disposition}); retry with the same arguments')
        self.disposition = disposition
        self.execution_started = False if disposition == 'target_missing' else None


def _digest(value) -> str:
    return str(_rust('router.forwarding.digest', {'value': value})['digest'])


def forward_command_id(router_conversation_id: str, source: Mapping, project_path: str) -> str:
    return str(_rust('router.forwarding.command_id', {
        'router_conversation_id': router_conversation_id,
        'source': dict(source),
        'project_path': project_path,
    })['command_id'])


def _router_turn(owner: int, conversation_id: str, turn_id: str) -> dict:
    from lib.turn_lifecycle import LifecycleNotFound, get_turn
    try:
        turn = get_turn(conversation_id, turn_id, user_id=owner)
    except LifecycleNotFound as error:
        raise ValueError(f'Turn {turn_id} does not exist in Global Router conversation '
                         f'{conversation_id}') from error
    if (not isinstance(turn, Mapping) or turn.get('conversationId') != conversation_id
            or turn.get('turnId') != turn_id):
        raise ValueError('Global Router Turn identity changed')
    return dict(turn)


def _current_request_source(task: dict, scope: dict) -> dict:
    from lib.project_dispatch.delegation import source_for_task
    from lib.project_dispatch.repository import ProjectDispatchRepository
    _, source, _ = source_for_task(ProjectDispatchRepository(scope['user_id'], scope['project_path']), task)
    if 'steerId' in source:
        raise PermissionError('Your current request is the owner\u2019s message steered into this reply '
                              f'(steer_id={source["steerId"]}); forward it with source_steer_id')
    return source


def _current_steer_source(task: dict, scope: dict, steer_id: str) -> dict:
    from lib.project_dispatch.repository import ProjectDispatchRepository, stopped_after
    from lib.turn_initiation import require_human_turn, steered_input_turn
    repository = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    if task.get('aborted') or task.get('abort_event') and task['abort_event'].is_set():
        raise PermissionError('Forwarding requires the current executing Global Router request')
    repository.validate_binding(scope['conversation_id'], scope['binding_revision'])
    turn = repository.turn_get(scope['conversation_id'], task.get('_turnId'), user_id=repository.owner)
    attempt = repository.get_attempt(task.get('_attemptId'))
    if (not isinstance(turn, dict) or turn.get('conversationId') != scope['conversation_id']
            or turn.get('turnId') != task.get('_turnId')
            or not isinstance(attempt, dict) or attempt.get('status') not in ('pending', 'running')
            or attempt.get('attemptId') != task.get('_attemptId') or attempt.get('taskId') != task.get('id')
            or attempt.get('turnId') != turn['turnId'] or attempt.get('conversationId') != turn['conversationId']):
        raise PermissionError('A steered message is forwardable only from your current reply')
    if stopped_after(repository.owner, scope['conversation_id'], attempt.get('createdAt', 0) / 1000,
                     client=repository.client):
        raise PermissionError('The current Global Router request was stopped')
    from lib.project_dispatch.continuation import current_continuation
    continued = current_continuation(task, require_account=True)
    source = continued['request']['authorizationSource'] if continued is not None else {}
    if source.get('steerId') == steer_id:
        turn = repository.turn_get(scope['conversation_id'], source['turnId'], user_id=repository.owner)
    try:
        steered = steered_input_turn(turn, steer_id)
        origin = steered['projection'].get('origin')
        if isinstance(origin, Mapping) and 'forwardedFrom' in origin:
            raise ValueError('it was itself forwarded')
        require_human_turn(steered)
    except ValueError as error:
        raise PermissionError(f'Steered message {steer_id} cannot be forwarded as the owner\u2019s own '
                              f'words: {error}') from error
    return steered


def _target_project(scope: dict, raw_path: str) -> str:
    project = normalize_project_path(raw_path.strip())
    if not os.path.isabs(project) or not os.path.isdir(project):
        raise ValueError('project_path must be an existing absolute local project directory')
    if project == scope['project_path']:
        raise ValueError('The router home is not a project; delegate home work with '
                         'delegate_project_work')
    from lib.router.watchdog.binding import is_watchdog_location
    if is_watchdog_location(scope['user_id'], project):
        raise ValueError('The Watchdog is not a project and receives no forwarded requests')
    return project


def _ensure_project_router(owner: int, project: str, config: Mapping, *,
                           folder_id: str | None = None) -> tuple[dict, bool]:
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    bindings = ProjectCoordinationRepository(owner)
    binding = bindings.read(project)
    if binding['availability'] == 'available':
        return binding, False
    settings = _rust('router.forwarding.routed_settings', {
        'config': dict(config), 'folder_id': folder_id,
    })['settings']
    return bindings.provision(project, title=PROJECT_ROUTER_TITLE, settings=settings,
                              command_id='route-to-project'), True


def _evidence_text(router_id: str, forwarded: dict, note: str | None, trigger: dict) -> str:
    return str(_rust('router.forwarding.evidence_text', {
        'router_id': router_id, 'forwarded': forwarded, 'note': note, 'trigger': trigger,
    })['text'])


def _answered_questions_in_note(note: str | None) -> list[str]:
    return _rust('router.forwarding.answered_questions_in_note', {
        'note': note if isinstance(note, str) else None,
    })['question_ids']


def _question_restatement(record: Mapping) -> str:
    return str(_rust('router.forwarding.question_restatement', {'record': dict(record)})['question'])


def _question_attribution(owner: int, project: str, router_id: str, target_id: str,
                          question_id: str, *, required: bool) -> dict | None:
    from .proactive.questions import read_question
    record = read_question(owner, question_id, coordinator_ids=(router_id, target_id))
    question = _question_restatement(record) if isinstance(record, Mapping) else ''
    if not question:
        if required:
            raise ValueError(
                f'Question {question_id} is not an owner question asked by this Global Router or the '
                f'Project Router of {project}; omit answers_question_id unless the owner\u2019s message '
                'answers one of their questions')
        logger.warning('[Router] forward note names unknown question %s; attribution omitted', question_id)
        return None
    return {'questionId': question_id, 'question': question}


def _note_question_attribution(owner: int, project: str, router_id: str, target_id: str,
                               note: str | None) -> dict | None:
    resolved = [attr for qid in _answered_questions_in_note(note)
                if (attr := _question_attribution(owner, project, router_id, target_id, qid, required=False))]
    return resolved[0] if len(resolved) == 1 else None


def _forwarded_image(image: Mapping) -> dict | None:
    from lib.attachments import canonical_image_ref
    link = ''
    for key in ('url', 'preview'):
        value = image.get(key)
        if isinstance(value, str):
            link = canonical_image_ref(value)
            if link:
                break
    if not link:
        return None
    return _rust('router.forwarding.project_forwarded_image', {
        'image': dict(image), 'link': link,
    })['image']


def forwarded_source_media(owner: int, router_id: str,
                           forwarded: Mapping) -> tuple[list[dict], list[dict]]:
    if (not isinstance(forwarded, Mapping) or forwarded.get('conversationId') != router_id
            or not isinstance(forwarded.get('turnId'), str) or not forwarded['turnId']):
        raise ValueError('Forwarded media does not come from this Global Router')
    source = _router_turn(owner, router_id, forwarded['turnId'])
    projection = source.get('projection') or {}
    if 'steerId' in forwarded:
        from lib.turn_initiation import STEER_BLOCK_PREFIX, steered_input_turn
        steer_id = forwarded['steerId']
        if not isinstance(steer_id, str) or not steer_id:
            raise ValueError('Malformed forwarded steer identity')
        steered_input_turn(source, steer_id)
        previews = [preview for record in projection.get('_userSteerInjects') or ()
                    if isinstance(record, Mapping) and record.get('commandId') == steer_id
                    and record.get('blockId') == STEER_BLOCK_PREFIX + steer_id
                    for preview in record.get('previews') or () if isinstance(preview, Mapping)]
        raw_images = [image for preview in previews for image in preview.get('images') or ()]
        raw_attachments = [item for preview in previews for item in preview.get('attachments') or ()]
    else:
        from lib.turn_initiation import require_human_turn
        require_human_turn(source, user_id=owner)
        raw_images = projection.get('images') or ()
        raw_attachments = projection.get('attachments') or ()
    images = [img for item in raw_images
              if isinstance(item, Mapping) and (img := _forwarded_image(item)) is not None]
    attachments = [dict(item) for item in raw_attachments
                   if isinstance(item, Mapping) and isinstance(item.get('attachmentId'), str)
                   and item['attachmentId'].strip()]
    return images, attachments


def forwarded_message(text: str, forwarded: dict, *, note: str | None, trigger: dict, router_id: str,
                      images: list[dict] | None = None,
                      attachments: list[dict] | None = None) -> dict:
    return _rust('router.forwarding.forwarded_message', {
        'text': text, 'forwarded': forwarded, 'note': note, 'trigger': trigger,
        'router_id': router_id, 'images': images, 'attachments': attachments,
    })['message']


def standing_instruction_source(owner: int, router_id: str, instruction_id: str, project: str, trigger: dict):
    from lib.turn_initiation import require_human_turn
    instruction = RouterInstructions(owner).read(instruction_id)
    check = _rust('router.forwarding.check_standing_instruction', {
        'instruction': instruction, 'instruction_id': instruction_id,
        'router_id': router_id, 'project': project,
    })
    if check['needs_existing_router']:
        from lib.conversations.project_coordination import ProjectCoordinationRepository
        if ProjectCoordinationRepository(owner).read(project)['availability'] != 'available':
            raise PermissionError('This standing instruction names no project; it applies only to '
                                  'projects that already have a Project Router')
    source_turn = _router_turn(owner, router_id, instruction['sourceTurnId'])
    require_human_turn(source_turn)
    if authored_text(source_turn) != instruction['text']:
        raise PermissionError('The standing instruction source Turn changed')
    if 'source_turn_id' in trigger:
        _router_turn(owner, router_id, trigger['source_turn_id'])
    forwarded = {'conversationId': router_id, 'turnId': instruction['sourceTurnId'],
                 'instructionId': instruction_id}
    command_id = forward_command_id(router_id, {'instructionId': instruction_id, **trigger}, project)
    return instruction['text'], forwarded, command_id


def deliver_forward(owner: int, project: str, text: str, forwarded: dict, *, command_id: str | None = None,
                    note: str | None, trigger: dict, router_id: str, instruction_id: str | None, config: Mapping,
                    dispatch=None, inject_mode: str = 'steer',
                    answers_question_id: str | None = None) -> dict:
    target, created = _ensure_project_router(owner, project, config)
    if instruction_id is None:
        attribution = (
            _question_attribution(owner, project, router_id, target['conversationId'],
                                  answers_question_id, required=True)
            if answers_question_id is not None
            else _note_question_attribution(owner, project, router_id, target['conversationId'], note)
        )
        if attribution:
            forwarded = {**forwarded, **attribution}
    if command_id is None:
        source = ({'instructionId': instruction_id, **trigger} if instruction_id is not None
                  else {name: forwarded[name] for name in ('turnId', 'steerId', 'excerpt') if name in forwarded})
        command_id = forward_command_id(router_id, source, project)
    images, attachments = forwarded_source_media(owner, router_id, forwarded)
    message = forwarded_message(text, forwarded, note=note, trigger=trigger, router_id=router_id,
                                images=images, attachments=attachments)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    outcome = dispatch(
        target['conversationId'], message, {}, user_id=owner, command_id=command_id,
        log_prefix='[Router]', input_actor='human', inject_mode=inject_mode)
    if not outcome.accepted:
        raise ForwardNotAccepted(outcome.disposition)
    result = {'project_path': project, 'coordinator_conversation_id': target['conversationId'],
              'binding_revision': target['revision'], 'project_router_created': created,
              'disposition': outcome.disposition, 'forwarded_from': forwarded,
              'context_disposition': None, 'command_id': command_id,
              'input_turn_id': outcome.input_turn_id or None,
              'already_forwarded': outcome.replayed}
    if instruction_id is not None:
        application = RouterInstructions(owner).record_application({
            'version': 1, 'owner': owner, 'instructionId': instruction_id,
            'applicationId': 'ra-' + _digest(command_id)[:32], 'projectPath': project,
            'coordinatorConversationId': target['conversationId'],
            'eventId': trigger.get('event_id'), 'triggerTurnId': trigger.get('source_turn_id'),
            'note': note, 'commandId': command_id,
            'disposition': outcome.disposition, 'createdAt': int(time.time() * 1000)})
        result['instruction_application_id'] = application['applicationId']
    result['next_step'] = _rust('router.forwarding.deliver_next_step', {
        'replayed': bool(outcome.replayed),
    })['next_step']
    return result


def apply_standing_instruction(owner: int, router_id: str, project: str, instruction_id: str, trigger: dict,
                               note: str, *, dispatch=None, inject_mode: str = 'steer') -> dict:
    text, forwarded, command_id = standing_instruction_source(owner, router_id, instruction_id, project, trigger)
    return deliver_forward(owner, project, text, forwarded, command_id=command_id, note=note, trigger=trigger,
                           router_id=router_id, instruction_id=instruction_id, config={}, dispatch=dispatch,
                           inject_mode=inject_mode)


def route_to_project(task: dict, scope: dict, arguments: dict, *, dispatch=None) -> dict:
    arguments = validate(dict(arguments), 'routeToProject')
    owner, router_id = scope['user_id'], scope['conversation_id']
    project = _target_project(scope, arguments['project_path'])
    plan = _rust('router.forwarding.validate_route_args', {'arguments': arguments})
    mode, trigger = plan['mode'], plan['trigger']
    if mode == 'instruction':
        return apply_standing_instruction(owner, router_id, project, arguments['instruction_id'], trigger,
                                          arguments.get('note'), dispatch=dispatch)
    if mode == 'steer':
        steer_id = arguments['source_steer_id']
        source = _owner_source(lambda: _current_steer_source(task, scope, steer_id))
        text = authored_text(source)
        forwarded = {'conversationId': router_id, 'turnId': source['turnId'], 'steerId': steer_id}
    else:
        source = _owner_source(lambda: _current_request_source(task, scope))
        if trigger['source_turn_id'] != source['turnId']:
            raise ForwardRefused('source_turn_id must be the owner\u2019s own message of your current '
                                 f'request (Turn {source["turnId"]}); other text is not their request')
        text = authored_text(_router_turn(owner, router_id, source['turnId']))
        forwarded = {'conversationId': router_id, 'turnId': source['turnId']}
    if arguments.get('owner_excerpt') is not None:
        ex = _rust('router.forwarding.extract_excerpt', {
            'text': text, 'owner_excerpt': arguments['owner_excerpt'],
        })
        text, forwarded['excerpt'] = ex['text'], ex['excerpt_sha256']
    return deliver_forward(owner, project, text, forwarded, note=arguments.get('note'), trigger=trigger,
                           router_id=router_id, instruction_id=None,
                           config=task.get('config') or {}, dispatch=dispatch,
                           answers_question_id=arguments.get('answers_question_id'))


def _owner_source(resolve):
    from lib.project_dispatch.repository import SyntheticSource
    try:
        return resolve()
    except (PermissionError, SyntheticSource) as error:
        raise ForwardRefused(f'No owner message authorizes this forward: {error}') from error


def verify_forwarded_turn(turn: Mapping, *, user_id: int) -> None:
    forwarded = _rust('router.forwarding.validate_forwarded_origin', {
        'turn': dict(turn) if isinstance(turn, Mapping) else {},
    })['forwarded']
    from lib.router.binding import global_router
    from lib.turn_initiation import require_human_turn, steered_input_turn
    router = global_router(user_id, create=False)
    if router['availability'] != 'available' or router['conversationId'] != forwarded['conversationId']:
        raise ValueError('Forwarded authorization does not come from the owner\u2019s Global Router')
    if turn.get('conversationId') == forwarded['conversationId']:
        raise ValueError('A Global Router Turn cannot be forwarded into itself')
    source = _router_turn(user_id, forwarded['conversationId'], forwarded['turnId'])
    if 'steerId' in forwarded:
        source = steered_input_turn(source, forwarded['steerId'])
    source_origin = (source.get('projection') or {}).get('origin')
    if isinstance(source_origin, Mapping) and 'forwardedFrom' in source_origin:
        raise ValueError('A forwarded request cannot be forwarded again')
    require_human_turn(source)
    text = authored_text(turn)
    source_text = authored_text(source)
    instruction = (RouterInstructions(user_id).read(forwarded['instructionId'])
                   if forwarded.get('instructionId') else None)
    _rust('router.forwarding.verify_forwarded_text', {
        'forwarded': forwarded, 'text': text, 'source_text': source_text, 'instruction': instruction,
    })


def bounce_undelivered_forward(owner: int, recipient_id: str, author: Mapping, *, block_id: str, reason: str,
                               dispatch=None) -> str | None:
    plan = _rust('router.forwarding.bounce_undelivered', {
        'author': dict(author) if isinstance(author, Mapping) else {},
        'recipient_id': recipient_id, 'block_id': block_id, 'reason': reason,
    })
    if not plan['bounce']:
        return None
    from lib.turn_initiation import INITIATOR_PEER, stamp_initiator
    message = stamp_initiator({'role': 'user', 'content': plan['content'],
                               'origin': {'initiator': 'peer', 'sourceConversationId': recipient_id}},
                              INITIATOR_PEER)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    disposition = dispatch(plan['target_conversation_id'], message, {}, user_id=owner,
                           command_id=plan['command_id'],
                           log_prefix='[Router]', inject_mode='steer').disposition
    logger.warning('[Router] forward block=%s into conv=%s undelivered (%s); sender notified: %s',
                   block_id, recipient_id, reason, disposition)
    return disposition


def owner_steer_carriers(task: dict, items: list[Mapping]) -> dict[str, str]:
    from lib.router.home import is_router_home
    from lib.turn_initiation import require_human_turn, steer_author_turn
    labelled = {}
    for item in items:
        steer_id, author = item.get('injectionId'), item.get('steerAuthor')
        if not isinstance(steer_id, str) or not steer_id or not isinstance(author, Mapping):
            continue
        origin = author.get('origin')
        try:
            if isinstance(origin, Mapping) and 'forwardedFrom' in origin:
                continue
            require_human_turn(steer_author_turn(author))
        except ValueError:
            continue
        labelled[steer_id] = STEER_LABEL.format(steer_id=steer_id) + '\n' + str(item.get('value') or '')
    if not labelled:
        return {}
    config = task.get('config') or {}
    try:
        from lib.tasks_pkg.manager import task_user_id
        owner = task_user_id(task)
        if not is_router_home(owner, config.get('canonicalProjectPath') or config.get('projectPath') or ''):
            return {}
        from .binding import global_router
        router = global_router(owner, create=False)
    except Exception:
        logger.warning('[Router] steer label lookup failed; steered text stays unlabelled', exc_info=True)
        return {}
    if router['availability'] != 'available' or router['conversationId'] != task.get('convId'):
        return {}
    return labelled


__all__ = ['ForwardNotAccepted', 'ForwardRefused', 'PROJECT_ROUTER_TITLE', 'STEER_LABEL', 'UNDELIVERED_HEADER',
           'apply_standing_instruction', 'bounce_undelivered_forward', 'deliver_forward', 'forward_command_id',
           'forwarded_source_media', 'owner_steer_carriers', 'route_to_project',
           'standing_instruction_source', 'verify_forwarded_turn']

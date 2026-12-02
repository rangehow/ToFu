"""The owner's delegation to their Global Router: act as the owner, never speak as them (Rust cutover)."""
from __future__ import annotations

import os
import secrets
import threading
import time

from lib.channels._rust_bridge import call as _rust
from lib.log import get_logger

from .contract import CONTRACT, validate

logger = get_logger(__name__)

RESTART_REASON = 'restart'
LEAD_DELEGATION_WORDS = ('多去分析一下各个负责人的轨迹，看看我们现在机制有没有什么不足之处，我的权限要全部下放给'
                         '负责人们，也就是说，负责人的能力边界要尽可能扩展开。')


def _refused(code: str, message: str):
    from lib.lifecycle_approval import DelegationRefused
    return DelegationRefused(code, message)


def router_requester(task: dict, scope: dict) -> dict:
    from lib.identity import PrincipalContext
    from .policy import is_router_scope
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    if principal.owner_user_id not in (None, scope['user_id']):
        raise PermissionError('The task principal belongs to another owner')
    return {'kind': 'global_router' if is_router_scope(scope) else 'project_lead',
            'conversationId': scope['conversation_id'],
            'bindingRevision': scope['binding_revision'], 'tenant': principal.tenant_id,
            'turnId': task.get('_turnId'), 'attemptId': task.get('_attemptId')}


def resolve_trigger(task: dict, scope: dict, arguments: dict) -> dict:
    from . import forwarding
    from .instructions import RouterInstructions, authored_text
    try:
        validate(arguments, 'ownerDelegationTrigger')
    except ValueError as error:
        named = any(arguments.get(name) is not None
                    for name in CONTRACT['$defs']['ownerDelegationTrigger']['properties'])
        raise _refused('owner_delegation_trigger_malformed' if named else 'owner_delegation_trigger_missing',
                       f'Refused before anything ran: {error}') from error
    if arguments.get('under_delegation') is True:
        try:
            _live_router_attempt(task, scope)
        except (PermissionError, ValueError) as error:
            raise _refused('owner_delegation_trigger_invalid',
                           f'Only your current executing reply acts under the delegation: {error}') from error
        return {'kind': 'owner_delegation', 'turnId': task['_turnId'], 'text': LEAD_DELEGATION_WORDS}
    instruction_id = arguments.get('instruction_id')
    steer_id = arguments.get('source_steer_id')
    turn_id = arguments.get('source_turn_id')
    event_id = arguments.get('event_id')
    owner, router_id = scope['user_id'], scope['conversation_id']
    if instruction_id is None:
        try:
            if steer_id is not None:
                steered = forwarding._current_steer_source(task, scope, steer_id)
                return {'kind': 'owner_steer', 'turnId': steered['turnId'], 'steerId': steer_id,
                        'text': authored_text(steered)}
            source = forwarding._current_request_source(task, scope)
            if turn_id != source['turnId']:
                raise PermissionError('source_turn_id must be the owner\u2019s own message of your current '
                                      f'request (Turn {source["turnId"]})')
            turn = forwarding._router_turn(owner, router_id, source['turnId'])
            return {'kind': 'owner_message', 'turnId': source['turnId'], 'text': authored_text(turn)}
        except (PermissionError, ValueError) as error:
            raise _refused('owner_delegation_trigger_invalid',
                           f'No owner request authorizes this: {error}. Act only on the owner\u2019s own '
                           'message, an owner message sent while you reply, or an active standing '
                           'instruction.') from error
    from lib.turn_initiation import require_human_turn
    try:
        _live_router_attempt(task, scope)
        instruction = RouterInstructions(owner).read(instruction_id)
        if instruction['state'] != 'active':
            raise PermissionError(f'standing instruction {instruction_id} is {instruction["state"]}')
        if instruction['routerConversationId'] != router_id:
            raise PermissionError('the standing instruction belongs to an earlier Global Router')
        source_turn = forwarding._router_turn(owner, router_id, instruction['sourceTurnId'])
        require_human_turn(source_turn)
        if authored_text(source_turn) != instruction['text']:
            raise PermissionError('the standing instruction source Turn changed')
        if turn_id is not None:
            forwarding._router_turn(owner, router_id, turn_id)
    except (PermissionError, ValueError) as error:
        raise _refused('owner_delegation_trigger_invalid',
                       f'The standing instruction cannot authorize this: {error}') from error
    trigger = {'kind': 'standing_instruction', 'turnId': instruction['sourceTurnId'],
               'instructionId': instruction_id, 'text': instruction['text']}
    trigger.update({'eventId': event_id} if event_id is not None else {'triggerTurnId': turn_id})
    return trigger


def _live_router_attempt(task: dict, scope: dict) -> None:
    from lib.project_dispatch.repository import ProjectDispatchRepository, stopped_after
    repository = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    if task.get('aborted') or task.get('abort_event') and task['abort_event'].is_set():
        raise PermissionError('Your current reply was stopped')
    repository.validate_binding(scope['conversation_id'], scope['binding_revision'])
    turn = repository.turn_get(scope['conversation_id'], task.get('_turnId'), user_id=repository.owner,
                               include_projection=False)
    attempt = repository.get_attempt(task.get('_attemptId'))
    if (not isinstance(turn, dict) or turn.get('conversationId') != scope['conversation_id']
            or turn.get('turnId') != task.get('_turnId')
            or not isinstance(attempt, dict) or attempt.get('status') not in ('pending', 'running')
            or attempt.get('attemptId') != task.get('_attemptId') or attempt.get('taskId') != task.get('id')
            or attempt.get('turnId') != turn['turnId'] or attempt.get('conversationId') != turn['conversationId']):
        raise PermissionError('Only your current executing reply can act for the owner')
    if stopped_after(repository.owner, scope['conversation_id'], attempt.get('createdAt', 0) / 1000,
                     client=repository.client):
        raise PermissionError('Your current reply was stopped')


def _restart_protection(router_conversation_id: str, interrupt: bool, *,
                        steps_refuse: bool = True) -> list[str]:
    from lib.tasks_pkg.manager import list_running_tasks
    try:
        running = list_running_tasks(exclude_conv_id=router_conversation_id)
    except Exception as error:
        raise _refused('restart_protection_unavailable',
                       'Active execution could not be verified; the server was not restarted. Retry '
                       f'when storage answers ({type(error).__name__}).') from error
    decision = _rust('router.owner_delegation.evaluate_restart_protection', {
        'running': list(running), 'interrupt': bool(interrupt), 'steps_refuse': bool(steps_refuse),
    })
    if decision['refused']:
        raise _refused(decision['code'], decision['detail'])
    return decision['conversations']


def _serving_checkout() -> str:
    return os.path.realpath(os.environ.get('TOFU_PROJECT_PATH')
                            or os.path.join(os.path.dirname(__file__), '..', '..'))


def _engine_readiness(project: str) -> str:
    from pathlib import Path
    from runtime_guards import load_deployment_configuration
    from serverctl_pkg import native_engine
    from serverctl_pkg.engine_certification import passing_record
    from tofu_dotenv import read_dotenv_values
    root = Path(project)
    environment = {**read_dotenv_values(root / '.env'), **os.environ}
    if load_deployment_configuration(environment).storage_backend != 'tofudb':
        return 'not_applicable'
    try:
        expected = native_engine.source_fingerprint(root)
        if expected is None:
            return 'not_applicable'
        try:
            deployed = native_engine.managed_engine_destination(root, environment)
            if deployed.is_file() and native_engine.build_identity(deployed)['source_sha256'] == expected:
                return 'deployed'
        except (OSError, native_engine.EnginePreparationError):
            pass
        record, problem = passing_record(root, expected, native_engine.storage_contract_sha256(root))
    except (OSError, native_engine.EnginePreparationError) as error:
        raise _refused('restart_readiness_unavailable',
                       f'Restart refused before anything ran: HEAD\u2019s storage engine identity could not be '
                       f'read ({error}).') from error
    if record is None:
        raise _refused('restart_engine_uncertified',
                       f'Restart refused before anything ran: HEAD\u2019s storage engine {expected[:12]} is not '
                       f'certified ({problem}), so the restart would wait hours for the engine gate or be '
                       'refused by the manager. Have it certified first (scripts/engine_certify.py, or the '
                       'background pre-certification), then ask again.')
    return 'certified'


def _supervisor_readiness(project: str) -> str:
    from serverctl_pkg.application_restart import DELEGATION_TIMEOUT_SECONDS
    from supervisor_protocol import (DEFERRED_RESTART_REQUEST_SECONDS, SupervisorRefreshError, refresh_supervisor,
                                     request_supervisor_json, supervisor_base_url, supervisor_generation_matches)
    try:
        health = request_supervisor_json(supervisor_base_url(), '/health', timeout=2.0)
    except SupervisorRefreshError:
        return 'unmanaged'
    if supervisor_generation_matches(health, project):
        return 'current'
    projects = health.get('projects') if isinstance(health, dict) else None
    if health.get('ok') is not True or not isinstance(projects, list) or project not in projects:
        return 'unmanaged'
    try:
        refresh_supervisor(project, timeout=DELEGATION_TIMEOUT_SECONDS - DEFERRED_RESTART_REQUEST_SECONDS)
    except SupervisorRefreshError as error:
        raise _refused('restart_supervisor_stale',
                       'Restart refused before anything ran: the server manager runs an older source generation '
                       f'and its refresh failed ({error}); the server keeps serving.') from error
    return 'refreshed'


def _restart_readiness() -> dict:
    project = _serving_checkout()
    return {'engine': _engine_readiness(project), 'supervisor': _supervisor_readiness(project)}


def _lead_bindings(owner: int) -> list[tuple[str, str]]:
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.router.watchdog.binding import is_watchdog_location
    from lib.storage import get_storage_client
    from .projects import binding_page
    leads, cursor = [], None
    repository = ProjectCoordinationRepository(owner)
    while True:
        bindings, page, cursor = binding_page(owner, cursor, get_storage_client)
        for path in page:
            if is_watchdog_location(bindings.user_id, path):
                continue
            binding = repository.read(path)
            if binding.get('availability') == 'available' and binding.get('conversationId'):
                leads.append((path, binding['conversationId']))
        if cursor is None:
            return leads


def _notify_peer_leads(owner: int, sender: str, sender_project: str, task_id: str, peers: list[dict],
                       content: str, key: str) -> list[dict]:
    from lib.conversations.project_messages import ProjectMailbox
    reached = []
    for peer in peers:
        try:
            ProjectMailbox(owner, peer['project'], peer['conversationId']).submit(
                sender, {'content': content, 'kind': 'report', 'idempotency_key': key}, task_id,
                sender_project=sender_project)
        except Exception:
            logger.warning('[Router] restart report to lead %s failed', peer.get('conversationId'), exc_info=True)
            continue
        reached.append(peer)
    return reached


def _announce_restart(task: dict, scope: dict, record: dict) -> list[dict]:
    from lib.conversations.project_identity import normalize_project_path
    owner, sender = scope['user_id'], scope['conversation_id']
    sender_project = normalize_project_path(scope['project_path'])
    try:
        peers = [{'project': path, 'conversationId': lead} for path, lead in _lead_bindings(owner)
                 if lead != sender]
    except Exception:
        logger.warning('[Router] the leads to tell of restart %s could not be listed', record['id'],
                       exc_info=True)
        peers = []
    rendered = _rust('router.owner_delegation.announce_restart_content', {
        'sender': sender, 'record': record,
    })
    reached = _notify_peer_leads(owner, sender, sender_project, task['id'], peers,
                                 rendered['content'], rendered['key'])
    gate_peers = [{'project': peer['project'], 'conversationId': peer['conversationId']} for peer in reached]
    from lib import lifecycle_approval as gate
    gate.note_restart_notice(record['id'], peers=gate_peers, requesterProject=sender_project)
    return gate_peers


def report_restart_outcome(notice: dict, outcome: dict) -> list[dict]:
    peers = notice.get('peers') or []
    if not peers or notice.get('source') != 'owner_delegation':
        return []
    sender = notice.get('recipient') or ''
    rendered = _rust('router.owner_delegation.report_restart_outcome_content', {
        'notice': notice, 'outcome': outcome,
    })
    return _notify_peer_leads(notice['owner'], sender, notice.get('requesterProject') or '',
                              'restart-notice:' + notice['restartId'], peers,
                              rendered['content'], rendered['key'])


def _start_detached(work) -> None:
    threading.Thread(target=work, name='tofu-router-restart', daemon=True).start()


def restart_server(task: dict, scope: dict, arguments: dict) -> dict:
    from lib import lifecycle_approval as gate
    arguments = validate(dict(arguments), 'restartServer')
    owner = scope['user_id']
    requester = router_requester(task, scope)
    target = {'kind': 'server'}
    reason = arguments['reason']
    action_id = gate.delegated_action_id(owner, requester, 'restart', arguments['idempotency_key'])
    prior = gate.delegated_action(owner, action_id)
    if prior is not None:
        return _restart_view(prior, replayed=True)
    gate.check_delegation(owner, requester, 'restart')
    interrupt = bool(arguments.get('interrupt_running_conversations'))
    trigger = None
    try:
        gate.check_restart_admission(owner)
        trigger = resolve_trigger(task, scope, arguments)
        _restart_protection(scope['conversation_id'], interrupt, steps_refuse=False)
        if gate.restart_cooldown_remaining() > 0:
            raise _refused('restart_cooldown', 'Another restart was accepted moments ago; nothing ran')
        readiness = _restart_readiness()
    except gate.DelegationRefused as refusal:
        gate.record_delegated_refusal(owner, requester, scope='restart', reason=reason, trigger=trigger,
                                      target=target, code=refusal.code, detail=str(refusal))
        raise
    try:
        record, replayed = gate.begin_delegated_action(
            owner, requester, scope='restart', key=arguments['idempotency_key'], reason=reason,
            trigger=trigger, target=target)
    except gate.DelegationRefused as refusal:
        if refusal.code in ('restart_in_progress', 'restart_blackout'):
            gate.record_delegated_refusal(owner, requester, scope='restart', reason=reason, trigger=trigger,
                                          target=target, code=refusal.code, detail=str(refusal))
        raise
    view = _restart_view(record, replayed=replayed)
    if not replayed:
        gate.note_restart_notice(record['id'], readiness=readiness)
        logger.info('[Router] delegated restart %s by %s %s: readiness %s', record['id'], requester['kind'],
                    requester['conversationId'], readiness)
        view['readiness'] = readiness
        view['leads_notified'] = [peer['conversationId'] for peer in _announce_restart(task, scope, record)]
        requested_at = time.time()
        _start_detached(lambda: _restart_after_acceptance(
            owner, record['id'], requester, requested_at, interrupt))
    return view


def _restart_next_step(status: str) -> str:
    return str(_rust('router.owner_delegation.restart_next_step', {'status': status})['next_step'])


def _restart_view(record: dict, *, replayed: bool) -> dict:
    return _rust('router.owner_delegation.restart_view', {
        'record': record, 'replayed': bool(replayed),
    })['view']


def _prepare(action_id: str) -> tuple[str, dict]:
    from lib.server import server_reexec
    from serverctl_pkg.native_engine import observe_preparation
    phases: list[str] = []

    def observe(progress):
        phase = progress.get('phase') if isinstance(progress, dict) else None
        if isinstance(phase, str) and phase not in phases:
            phases.append(phase)

    started = time.monotonic()
    with observe_preparation(observe):
        error = server_reexec.prepare_server_reexec_frontend()
    return error, {'ok': not error, 'phases': phases, 'seconds': round(time.monotonic() - started, 1),
                   'detail': (error or '')[:2000] or None}


def _restart_after_acceptance(owner: int, action_id: str, requester: dict, requested_at: float,
                              interrupt: bool) -> None:
    from lib import boot_identity
    from lib import lifecycle_approval as gate
    from lib.server import server_reexec
    from lib.server.restart_notice import deliver_restart_notice
    from lib.runtime.protected_steps import restart_precedence
    old_code = boot_identity.code_fingerprint()
    try:
        with restart_precedence(f'Global Router restart {action_id}') as precedence:
            error, preparation = _prepare(action_id)
            if error:
                gate.note_restart_notice(action_id, preparation=preparation, oldCode=old_code)
                gate.settle_delegated_action(owner, action_id, status='failed',
                                             code='restart_preparation_failed', detail=error)
                return
            interrupted = _restart_protection(requester['conversationId'], interrupt)
            accepted = gate.accept_delegated_restart(owner, action_id, requester, interrupted=interrupted,
                                                     old_code=old_code, preparation=preparation)
            if accepted.get('status') != 'restarting':
                return
            outcome = server_reexec.perform_server_reexec(RESTART_REASON, frontend_prevalidated=True,
                                                          requested_at=requested_at)
            failure = server_reexec.await_managed_restart_failure(outcome, requested_at)
            if outcome.handed_over and not failure:
                precedence.retain_until_exit()
            else:
                gate.settle_delegated_action(owner, action_id, status='failed',
                                             code='restart_bridge_refused', detail=failure)
    except gate.DelegationRefused as refusal:
        gate.note_restart_notice(action_id, oldCode=old_code)
        gate.settle_delegated_action(owner, action_id, status='failed', code=refusal.code,
                                     detail=str(refusal))
    except Exception as error:
        logger.exception('[Router] delegated restart %s failed', action_id)
        gate.settle_delegated_action(owner, action_id, status='failed', code='restart_failed',
                                     detail=f'{type(error).__name__}: {error}')
    finally:
        deliver_restart_notice(action_id)


def delegated_conversation_control(task: dict, scope: dict, arguments: dict, *, control):
    from lib import lifecycle_approval as gate
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.project_messages import scope as conversation_project
    from lib.identity import PrincipalContext
    action = arguments.get('action')
    explicit = arguments.get('owner_delegation')
    standing = action == 'set_model' and explicit is None
    authority = validate(
        {'reason': arguments.get('reason'), 'under_delegation': True} if standing else dict(explicit),
        'ownerDelegationAuthority')
    _rust('router.owner_delegation.validate_control_args', {'arguments': arguments})
    owner = scope['user_id']
    requester = router_requester(task, scope)
    target = {'kind': 'conversation', 'conversationId': arguments['conversation_id'],
              'turnId': arguments['turn_id'], 'attemptId': arguments['attempt_id'], 'action': action}
    cross_project = False
    target_project = ''
    if requester['kind'] == 'project_lead':
        target_project = conversation_project(owner, arguments['conversation_id'])
        cross_project = target_project != normalize_project_path(scope['project_path'])
        if cross_project:
            target['path'] = target_project
    if action == 'set_model':
        from lib.conversations.session_model import validate_request
        target['model'] = validate_request(arguments)[1]
    grant = gate.check_delegation(owner, requester, 'conversation_control')
    try:
        if standing and grant['coverage'] != 'full':
            raise _refused('owner_delegation_scope', 'A marker-free model change by a lead needs the owner’s '
                           'full delegation. A narrower grant requires an explicit owner trigger.')
        trigger = resolve_trigger(task, scope, authority)
    except gate.DelegationRefused as refusal:
        gate.record_delegated_refusal(owner, requester, scope='conversation_control',
                                      reason=authority['reason'], trigger=None, target=target,
                                      code=refusal.code, detail=str(refusal))
        raise
    record, _ = gate.begin_delegated_action(
        owner, requester, scope='conversation_control', key=arguments['idempotency_key'],
        reason=authority['reason'], trigger=trigger, target=target)
    acting = PrincipalContext.user(subject_id='owner-delegation:' + record['id'], owner_user_id=owner,
                                   tenant_id=requester['tenant'])
    command = {name: value for name, value in arguments.items() if name != 'owner_delegation'}
    try:
        result = control(task, scope, command, acting_principal=acting)
    except Exception as error:
        if record['status'] == 'accepted':
            code = getattr(error, 'code', None)
            gate.settle_delegated_action(owner, record['id'], status='failed',
                                         code=code if isinstance(code, str) else type(error).__name__,
                                         detail=str(error))
        raise
    if record['status'] != 'completed':
        gate.settle_delegated_action(owner, record['id'], status='completed')
    result = {**result, 'owner_delegation_action_id': record['id']}
    if cross_project:
        result['target_lead_notified'] = _notify_target_lead(
            task, scope, target_project, record, target, authority['reason'])
    return result


def _notify_target_lead(task: dict, scope: dict, project: str, record: dict, target: dict,
                        reason: str) -> str | None:
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.project_messages import ProjectMailbox
    owner = scope['user_id']
    binding = ProjectCoordinationRepository(owner).read(project)
    lead = binding.get('conversationId')
    if binding.get('availability') != 'available' or not lead or lead == scope['conversation_id']:
        return None
    content = str(_rust('router.owner_delegation.target_lead_notice_content', {
        'sender': scope['conversation_id'], 'record_id': record['id'], 'target': target, 'reason': reason,
    })['content'])
    ProjectMailbox(owner, project, lead).submit(
        scope['conversation_id'], {'content': content, 'kind': 'report',
                                   'idempotency_key': 'owner-delegation:' + record['id']},
        task['id'], sender_project=normalize_project_path(scope['project_path']))
    return lead


def delegated_action(task: dict, scope: dict, arguments: dict, *, scope_name: str,
                     target: dict, action, allow_project_lead: bool = False) -> tuple[dict, str]:
    from lib import lifecycle_approval as gate
    from .policy import is_router_scope
    if not allow_project_lead and not is_router_scope(scope):
        raise PermissionError('Only the owner\u2019s Global Router can act under the owner\u2019s delegation')
    owner = scope['user_id']
    requester = router_requester(task, scope)
    reason = arguments.get('reason')
    if not isinstance(reason, str) or not reason.strip():
        raise ValueError('reason is required: why the owner asked for this')
    key = arguments.get('idempotency_key') or f'{scope_name}:{secrets.token_hex(16)}'
    gate.check_delegation(owner, requester, scope_name)
    try:
        trigger = resolve_trigger(task, scope, arguments)
    except gate.DelegationRefused as refusal:
        gate.record_delegated_refusal(owner, requester, scope=scope_name, reason=reason,
                                      trigger=None, target=target, code=refusal.code, detail=str(refusal))
        raise
    record, replayed = gate.begin_delegated_action(
        owner, requester, scope=scope_name, key=key, reason=reason, trigger=trigger, target=target)
    action_id = record['id']
    if replayed:
        return {'status': record['status'], 'code': record.get('code'),
                'detail': record.get('detail'), 'replayed': True,
                'interrupted': record['status'] == 'accepted',
                'execution_started': False}, action_id
    try:
        result = action()
    except gate.DelegationRefused as refusal:
        gate.settle_delegated_action(owner, action_id, status='failed', code=refusal.code,
                                     detail=str(refusal))
        raise
    except Exception as error:
        code = getattr(error, 'code', None)
        gate.settle_delegated_action(owner, action_id, status='failed',
                                     code=code if isinstance(code, str) else type(error).__name__,
                                     detail=str(error))
        raise
    gate.settle_delegated_action(owner, action_id, status='completed')
    return (result if isinstance(result, dict) else {'result': result}), action_id


def owner_delegation_state(owner: int) -> dict:
    from lib import lifecycle_approval as gate
    from lib.router.binding import global_router
    grant = gate.delegation(owner)
    router = global_router(owner, create=False)
    return validate({'grant': grant, 'active': grant['state'] == 'granted',
                     'router': {key: router[key] for key in ('conversationId', 'revision', 'availability')},
                     'actions': gate.delegated_actions(owner)}, 'ownerDelegationState')


__all__ = ['RESTART_REASON', 'delegated_action', 'delegated_conversation_control', 'owner_delegation_state',
           'report_restart_outcome', 'resolve_trigger', 'restart_server', 'router_requester']

"""The durable portfolio review (docs/ROUTER.md R10, portfolio; Rust cutover)."""
from __future__ import annotations

import json

from lib.channels._rust_bridge import call as _rust
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger

from ..contract import CONTRACT
from .ranking import rank, start_blockers
from .registry import RouterPortfolio, digest

logger = get_logger(__name__)

REVIEW_TASK_TYPE = 'router_portfolio_review'
REVIEW_SYSTEM_KEY = 'router-portfolio-review'
DEFAULT_REVIEW_SCHEDULE = CONTRACT['$defs']['portfolioReview']['properties']['schedule']['default']
REVIEW_TASK = dict(
    system_key=REVIEW_SYSTEM_KEY, name='Portfolio review', schedule=DEFAULT_REVIEW_SCHEDULE,
    command=('Deterministic portfolio review (docs/ROUTER.md R10): closes killed or expired '
             'initiatives and starts every opportunity the owner already authorized whose '
             'resources are available.'),
    task_type=REVIEW_TASK_TYPE,
    description=('Reviews the opportunity registry and starts owner-authorized initiatives whose '
                 'resources are available; no model request. Pausing stops starts, not started work.'),
    max_runtime=300, reconcile_enabled=False)


class StartBlocked(PermissionError):
    """A structural reason (authority, dependency, duplicate, conflict) a proposal waits."""

    def __init__(self, opportunity_id: str, blockers: list[str]):
        super().__init__(f'Opportunity {opportunity_id} cannot start: {", ".join(blockers)}')
        self.blockers = blockers


def portfolio_principal(owner: int, tenant_id: str | None = None) -> PrincipalContext:
    return PrincipalContext.user(subject_id=f'router-portfolio:user:{owner}', owner_user_id=owner,
                                 tenant_id=tenant_id, scopes={'agents:scheduler'})


def _scheduler():
    from lib.scheduler.manager import get_scheduler
    return get_scheduler()


def _definition(owner: int, *, enabled: bool, principal: PrincipalContext) -> dict:
    return dict(principal=principal, enabled=enabled, **REVIEW_TASK)


def ensure_review(owner: int) -> dict:
    _scheduler().ensure_owner_task(**_definition(owner, enabled=True, principal=portfolio_principal(owner)))
    return review_state(owner)


def review_state(owner: int) -> dict:
    task_id = f'system-{require_user_id(owner, context="portfolio review")}-{REVIEW_SYSTEM_KEY}'
    task = _scheduler().get_task(task_id, user_id=owner)
    if task is None or task.get('system_key') != REVIEW_SYSTEM_KEY:
        return {'enabled': True, 'schedule': DEFAULT_REVIEW_SCHEDULE, 'taskId': None,
                'lastRun': None, 'lastResult': None}
    return {'enabled': bool(task['enabled']), 'schedule': task['schedule'], 'taskId': task['id'],
            'lastRun': task.get('last_run') or None, 'lastResult': task.get('last_result') or None}


def configure_review(owner: int, request: dict, *, principal: PrincipalContext) -> dict:
    from ..contract import validate
    request = validate(dict(request), 'portfolioReviewRequest')
    manager = _scheduler()
    current = review_state(owner)
    if current['taskId'] is None:
        manager.ensure_owner_task(**_definition(owner, enabled=request['enabled'], principal=principal))
    else:
        manager.update_task(current['taskId'], user_id=owner, enabled=request['enabled'])
    return review_state(owner)


def _instruction(owner: int, opportunity: dict, *, client=None):
    if opportunity['instructionId'] is None:
        return None
    from ..instructions import RouterInstructions
    try:
        return RouterInstructions(owner, client=client).read(opportunity['instructionId'])
    except ValueError:
        return None


def _start_note(opportunity: dict) -> str:
    return str(_rust('router.portfolio.start_note', {'opportunity': opportunity})['note'])


def _send(registry: RouterPortfolio, router: dict, opportunity: dict, dispatch, now_ms) -> dict:
    from ..forwarding import ForwardNotAccepted, _router_turn, apply_standing_instruction, deliver_forward
    from ..instructions import authored_text
    from ...turn_initiation import require_human_turn
    owner, opportunity_id = registry.owner, opportunity['opportunityId']
    trigger = opportunity['initiative']['trigger']
    approval = opportunity['approval']
    try:
        if approval['grantedTurnId']:
            source = _router_turn(owner, router['conversationId'], approval['grantedTurnId'])
            require_human_turn(source)
            result = deliver_forward(
                owner, opportunity['projectPath'], authored_text(source),
                {'conversationId': router['conversationId'], 'turnId': approval['grantedTurnId']},
                command_id='portfolio-forward:' + digest([owner, trigger]), note=_start_note(opportunity),
                trigger={}, router_id=router['conversationId'], instruction_id=None, config={},
                dispatch=dispatch, inject_mode='queue')
        else:
            result = apply_standing_instruction(
                owner, router['conversationId'], opportunity['projectPath'], opportunity['instructionId'],
                {'event_id': trigger}, _start_note(opportunity), dispatch=dispatch, inject_mode='queue')
    except ForwardNotAccepted as refusal:
        released = registry.release(opportunity_id, deferral={
            'reason': 'start_failed', 'detail': str(refusal)[:2000], 'observedAt': now_ms(),
            'retryAt': None, 'observed': {'disposition': refusal.disposition, 'trigger': trigger}})
        return {'opportunity': released, 'dispatch': None, 'deferral': released['deferral']}
    request = None
    if result['input_turn_id']:
        request = {'conversationId': result['coordinator_conversation_id'],
                   'bindingRevision': result['binding_revision'], 'inputTurnId': result['input_turn_id']}
    return {'opportunity': registry.dispatched(opportunity_id, command_id=result['command_id'],
                                              disposition=result['disposition'], request=request),
            'dispatch': result, 'deferral': None}


def start_opportunity(owner: int, opportunity_id: str, *, started_by: str, review_id: str | None,
                      ranking: list[dict] | None = None, dispatch=None, client=None, clock=None,
                      capacity=None) -> dict:
    from datetime import datetime
    from ..binding import global_router
    from .capacity import resource_deferral
    registry = RouterPortfolio(owner, client=client, clock=clock)
    opportunity = registry.read(opportunity_id)
    router = global_router(owner, create=False, client=client)
    if router['availability'] != 'available':
        raise StartBlocked(opportunity_id, ['router_unavailable'])

    def now_ms() -> int:
        return int((clock or datetime.now)().timestamp() * 1000)

    if opportunity['state'] == 'started':
        if opportunity['initiative']['disposition'] is not None:
            raise ValueError(f'Opportunity {opportunity_id} is already dispatched; settle it instead')
        return _send(registry, router, opportunity, dispatch, now_ms)
    if opportunity['state'] != 'proposed':
        raise ValueError(f'Opportunity {opportunity_id} is {opportunity["state"]}; closed work is never restarted')
    current = registry.open()
    ranked = ranking if ranking is not None else rank(current)
    position = next((index for index, entry in enumerate(ranked)
                     if entry['opportunity']['opportunityId'] == opportunity_id), None)
    if position is None:
        raise ValueError(f'Opportunity {opportunity_id} is not a ranked proposal')
    blockers = start_blockers(opportunity, instruction=_instruction(owner, opportunity, client=client),
                              router_conversation_id=router['conversationId'],
                              dependency_state=registry.state_of,
                              active=[value for value in current if value['state'] == 'started'],
                              ahead=[entry['opportunity'] for entry in ranked[:position]])
    if blockers:
        raise StartBlocked(opportunity_id, blockers)
    held = opportunity['deferral']
    if held is not None and held['retryAt'] is not None and held['retryAt'] > now_ms():
        return {'opportunity': opportunity, 'dispatch': None, 'deferral': held}
    deferral, resources = resource_deferral(owner, opportunity, ports=capacity)
    if deferral is not None:
        return {'opportunity': registry.defer(opportunity_id, deferral=deferral), 'dispatch': None,
                'deferral': deferral}
    admission = _rust('router.portfolio.build_admission', {
        'opportunity': opportunity, 'entry': ranked[position], 'position': position,
        'ranked_len': len(ranked), 'resources': resources,
    })['admission']
    opportunity = registry.begin(opportunity_id, started_by=started_by, review_id=review_id, admission=admission)
    return _send(registry, router, opportunity, dispatch, now_ms)


def run_portfolio_review(task: dict, *, client=None, clock=None, dispatch=None, capacity=None) -> tuple[bool, str]:
    from ..proactive.held import quiet_hours_active
    from datetime import datetime
    owner = require_user_id(task.get('user_id'), context='portfolio review')
    registry = RouterPortfolio(owner, client=client, clock=clock)
    closed = registry.close_expired()
    if quiet_hours_active((clock or datetime.now)()):
        return True, f'Quiet hours: no initiative starts. Closed {len(closed)} expired initiative(s).'
    review_id = str(task.get('id') or 'portfolio-review')
    options = dict(review_id=review_id, dispatch=dispatch, client=client, clock=clock, capacity=capacity)
    started, retried, deferred, waiting = [], [], [], []
    for value in registry.open():
        if value['state'] == 'started' and value['initiative']['disposition'] is None:
            try:
                start_opportunity(owner, value['opportunityId'], started_by=value['initiative']['startedBy'],
                                  **options)
                retried.append(value['opportunityId'])
            except Exception as error:
                logger.warning('[Portfolio] retry of %s failed: %s', value['opportunityId'], error)
    ranked = rank(registry.open())
    for entry in ranked:
        opportunity = entry['opportunity']
        row = {'opportunityId': opportunity['opportunityId'], 'title': opportunity['title']}
        try:
            result = start_opportunity(owner, opportunity['opportunityId'], started_by='review', ranking=ranked,
                                       **options)
        except StartBlocked as blocked:
            waiting.append({**row, 'blockers': blocked.blockers})
            continue
        except Exception as error:
            logger.warning('[Portfolio] start of %s failed: %s', opportunity['opportunityId'], error)
            waiting.append({**row, 'blockers': [f'start_unconfirmed:{type(error).__name__}']})
            continue
        if result['deferral'] is not None:
            deferred.append({**row, 'reason': result['deferral']['reason'],
                             'retryAt': result['deferral']['retryAt']})
            continue
        initiative = result['opportunity']['initiative']
        started.append({**row, 'projectPath': opportunity['projectPath'],
                        'expectedOutcome': initiative['promise'], 'admission': initiative['admission'],
                        'disposition': initiative['disposition']})
    summary = {'closed': [value['opportunityId'] for value in closed], 'started': started,
               'retried': retried, 'deferred': deferred, 'waiting': waiting}
    return True, json.dumps(summary, ensure_ascii=False)


__all__ = ['DEFAULT_REVIEW_SCHEDULE', 'REVIEW_SYSTEM_KEY', 'REVIEW_TASK', 'REVIEW_TASK_TYPE', 'StartBlocked',
           'configure_review', 'ensure_review', 'portfolio_principal', 'review_state',
           'run_portfolio_review', 'start_opportunity']

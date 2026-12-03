"""Human-request delegation through the existing ProjectDispatch grant owner.

The ordinary Coordinator tool assembly issues a worker capability ceiling. A
tool call may narrow it, never manufacture it from arguments. Durable source
Turn/Attempt checks and the repository CAS own authorization and frozen policy.
Requests have no spend or concurrency ceiling. Worker execution remains the
ordinary command/Turn/task pipeline. Fresh Workers use the Coordinator's
explicit ``workerModel`` or inherit its current session model (docs/ROUTER.md R5).
The issued request freezes capabilities, not the model of later Workers.
"""
from __future__ import annotations

import re
import threading
from collections.abc import Mapping
from contextlib import contextmanager
from copy import deepcopy
from dataclasses import dataclass, replace
from pathlib import Path

from lib.identity import PrincipalContext
from lib.agent_core.model_context_revision import model_context_revision
from . import _rust_bridge
from .repository import CONTRACT, ProjectDispatchError, _validate_schema

from lib.log import get_logger

logger = get_logger(__name__)

# ``((repository key, request budget id), first row)`` a Coordinator task keeps.
_FIRST_DELEGATION_KEY = '_coordinatorFirstDelegation'


@dataclass(frozen=True)
class CoordinatorWorkerPolicy:
    """Issued Worker ceiling. ``model`` is the Workers' model, None until the first
    delegation of a request resolves it (resolve_worker_model reads storage, so
    per-round tool assembly never does); continuations of the Coordinator
    itself keep ``coordinator_model``."""
    tools: tuple[str, ...]
    model: str | None
    config: dict
    coordinator_tools: tuple[str, ...]
    coordinator_model: str
    # MCP servers (owner configuration names) the Workers are granted: their
    # tools are admitted whenever they connect, so a Coordinator assembled
    # before MCP auto-connect finished still grants the servers the owner enabled.
    mcp_servers: tuple[str, ...] = ()


class CoordinatorModelMissing(PermissionError):
    """This Coordinator request runs without a model, so it can issue no Worker.

    Continuations record the Coordinator's own model; a request that started
    without one is refused identically on every delegation, so the refusal
    carries its own effect and recovery instead of the generic retry advice.
    """
    execution_started = False
    recovery = ('No worker was created. Delegating again in this request fails the same way; '
                'report this blocker and its remedy to the human instead of retrying.')


def owner_default_model(owner: int) -> str:
    """The model an owner's new conversations default to."""
    from lib.identity import require_user_id
    require_user_id(owner, context='owner default model')
    # TODO(enterprise): the default model is server configuration
    # (model_defaults.default_model); a per-owner default belongs in that
    # owner's model-routing settings.
    import lib
    return str(getattr(lib, 'LLM_MODEL', '') or '')


def admit_worker_model(owner: int, model: str, *, tenant_id: str | None = None,
                       field: str = 'workerModel') -> str:
    """Admit an owner's model choice (``field`` names it) through the ordinary route resolver."""
    if not isinstance(model, str) or not model.strip() or len(model) > 256:
        raise ValueError(f'{field} must contain 1–256 characters')
    from lib.conv_config import canonicalise_model_id
    from lib.model_routing import ModelRoutingError, ModelRoutingRepository, OwnerBoundary, \
        resolve_compatible_model
    model = canonicalise_model_id(model.strip())
    document = ModelRoutingRepository().get(OwnerBoundary.create(owner, tenant_id)).document
    try:
        resolve_compatible_model(document, model)
    except ModelRoutingError as error:
        raise ValueError(f'{field} {model!r} is not routable for this owner: {error}') from error
    return model


def resolve_worker_model(repository, task, *, fallback='', tier='standard', role='worker') -> str:
    """Read the owned Coordinator selection at grant admission, not its running config.

    Owner-configured role/tier overrides win in priority order:
      - ``role == 'reviewer'``: ``reviewerModel`` → ``workerModel`` → Coordinator model
      - ``tier == 'fast'``: ``fastWorkerModel`` → ``workerModel`` → Coordinator model
      - default (``tier == 'standard'``): ``workerModel`` → Coordinator model
    The grant records a logical model only, not the Coordinator's route. Models
    never supply arbitrary model IDs; every tier resolves strictly from the
    owner's route-admitted settings.
    """
    from lib.conversations.project_coordination import (
        FAST_WORKER_MODEL_SETTING, REVIEWER_MODEL_SETTING, WORKER_MODEL_SETTING,
    )
    from lib.conversations.session_model import SETTING
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    scope = coordinator_scope(task)
    if scope:
        settings = repository._conversation(scope['conversation_id'])
        chosen = _rust_bridge.call(
            'pd_del_resolve_model_candidates',
            {
                'settings': settings,
                'tier': tier,
                'role': role,
                'worker_key': WORKER_MODEL_SETTING,
                'fast_key': FAST_WORKER_MODEL_SETTING,
                'reviewer_key': REVIEWER_MODEL_SETTING,
                'session_key': SETTING,
            },
            sanitize=True,
        )
        if chosen:
            return chosen
    model = owner_default_model(repository.owner) or fallback
    if not model:
        raise PermissionError('No Worker model: select a Coordinator model, configure its Worker model, '
                              'or configure a default model, then delegate again')
    return model


def request_delegation(repository, task):
    """Find the first issued policy for this exact, physically bound human input.

    The request's first row never changes once it exists, so the task keeps it
    for the rest of its attempt instead of reading it at every derivation.
    """
    from .request_budget import source_policy
    shared = source_policy(repository, task)
    if shared is None:
        return None, None
    identity = (repository.key, shared['id'])
    kept = task.get(_FIRST_DELEGATION_KEY)
    if kept is not None and kept[0] == identity:
        return shared, deepcopy(kept[1])
    prior = repository.first_request_assignment(shared['id'])
    if prior is not None:
        task[_FIRST_DELEGATION_KEY] = (identity, deepcopy(prior))
    return shared, prior


def allowed_worker_models(repository, task, *, fallback='', recorded=None,
                          allow_tiers: bool = True) -> frozenset[str]:
    """The set of owner-authorized Worker models for a Coordinator delegation.

    Exact command replay allows only the originally recorded model. Fresh
    delegations allow the standard Worker model plus owner-configured tier/role
    models (``fastWorkerModel``, ``reviewerModel``); rework (``allow_tiers=False``)
    restricts to the standard Worker model so failed fast-tier work escalates.
    """
    if recorded is not None:
        return frozenset({recorded['model']})
    models = {resolve_worker_model(repository, task, fallback=fallback, tier='standard')}
    if allow_tiers:
        models.add(resolve_worker_model(repository, task, fallback=fallback, tier='fast'))
        models.add(resolve_worker_model(repository, task, fallback=fallback, role='reviewer'))
    return frozenset(models)


def issued_worker_policy(repository, task, *, recorded=None, tier='standard', role='worker'):
    """Resumed human attempts retain the first worker capability ceiling.

    The Workers' model is the owner's current choice: after a provider refusal
    the owner changes it once and the same request delegates on the new route.
    The Coordinator's own model stays the one its request was issued with.
    """
    _, prior = request_delegation(repository, task)
    if prior is None:
        issued = task['_coordinatorWorkerPolicy']
        model = recorded['model'] if recorded is not None else resolve_worker_model(
            repository, task, fallback=issued.model or '', tier=tier, role=role)
        return replace(issued, model=model)
    p = _rust_bridge.call('pd_del_extract_prior_policy', {'prior': prior}, sanitize=True)
    model = recorded['model'] if recorded is not None else resolve_worker_model(
        repository, task, fallback=p['fallback_model'], tier=tier, role=role)
    return CoordinatorWorkerPolicy(
        tuple(p['tools']), model, p['config'], tuple(p['coordinator_tools']),
        p['coordinator_model'], tuple(p['mcp_servers']))


def worker_profile(issued: CoordinatorWorkerPolicy) -> dict:
    """The ``project`` profile a Worker of this issued policy is granted."""
    return _rust_bridge.call(
        'pd_del_worker_profile',
        {'tools': list(issued.tools), 'mcp_servers': list(issued.mcp_servers)},
    )


def worker_control(repository, task, row, *, session=False):
    """Whether this Coordinator Turn may act on the Worker ``row``.

    ``session``: the Coordinator's own controls (control_conversation,
    follow_up, review_project_work, cancel_project_work) are scoped by the
    Coordinator binding alone, for every Turn of the Coordinator, so an
    automatic continuation can resume, stop, review or cancel a Worker an
    earlier request of the same binding dispatched (docs/PROJECT_COORDINATION.md,
    "Worker control is scoped by the Coordinator binding"). Without it (the
    Router's delegated control of a nonhuman principal) a continuation acts only
    on its original request's Workers, unless an owner message, his own or a
    Global Router forward of it, was steered into this reply and reached its model.
    """
    principal, source, _ = source_for_task(repository, task, delegated=True)
    from .continuation import original_delegation, current_continuation
    origin = original_delegation(task, {}, repository=repository)
    needs_steer = _rust_bridge.call('pd_del_check_worker_control', {
        'row': row, 'source': source, 'origin': origin, 'owner': repository.owner,
        'tenant_id': principal.tenant_id, 'session': bool(session),
        'is_continuation': current_continuation(task, require_account=True) is not None,
    }, sanitize=True)
    repository.validate_grant_binding(row)
    if needs_steer and _steered_owner_source(
            repository, task, {'conversationId': source['conversationId'], 'turnId': task.get('_turnId')}) is None:
        raise PermissionError('Automatic continuation may control only its original request workers')
    return origin


def coordinator_control_record(task, scope, action, *, delegated=False, **target):
    """The ``coordinator_session_control`` audit fields of one Coordinator control call."""
    return _rust_bridge.call(
        'pd_del_control_record',
        {
            'task_id': task.get('id'),
            'turn_id': task.get('_turnId'),
            'principal_kind': (task.get('_principalContext') or {}).get('kind'),
            'scope': dict(scope),
            'action': action,
            'delegated': bool(delegated),
            'target': target,
        },
        sanitize=True,
    )


def audited_coordinator_control(record, act, accepted=lambda result: {}):
    """Run ``act`` and write one ``coordinator_session_control`` record of its outcome.

    ``accepted`` names the extra fields an accepted result records.
    """
    from lib.log import audit_log
    try:
        result = act()
    except Exception as error:
        audit_log('coordinator_session_control', **record, outcome='refused',
                  reason=f'{type(error).__name__}: {error}')
        raise
    audit_log('coordinator_session_control', **record, outcome='accepted', **accepted(result))
    return result


def capture_worker_policy(task, config, catalog, model, *, worker_model=None, enabled_mcp_servers=()):
    """Called before the Coordinator's own planning-only tool projection."""
    from .continuation import current_continuation
    continuation = current_continuation(task)
    if continuation is not None:
        policy = continuation['request']['delegation']['policy']
        controls = policy['continuation']
        task['_coordinatorWorkerPolicy'] = CoordinatorWorkerPolicy(
            tuple(controls['workerTools']), controls.get('workerModel', controls['model']),
            deepcopy(policy['config']), tuple(controls['tools']), controls['model'],
            tuple(controls.get('workerMcpServers', ())))
        return
    from lib.tasks_pkg.coordinator_policy import submitted_tool_settings
    captured = _rust_bridge.call(
        'pd_del_capture_policy',
        {
            'catalog_names': [item['function']['name'] for item in catalog],
            'config': config,
            'denied_tools': list(CONTRACT['workerDeniedTools']),
            'policy_config_keys': list(CONTRACT['$defs']['workerPolicy']['properties']['config']['properties']),
            'continuation_tools': list(CONTRACT['continuationTools']),
            'submitted_tools': submitted_tool_settings(config),
            'enabled_mcp_servers': list(enabled_mcp_servers),
        },
        sanitize=True,
    )
    task['_coordinatorWorkerPolicy'] = CoordinatorWorkerPolicy(
        tuple(captured['tools']),
        worker_model,
        captured['config'],
        tuple(captured['coordinator_tools']),
        model,
        tuple(captured['mcp_servers']),
    )


def _active_scope(repository, task, *, for_budget):
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    scope = coordinator_scope(task)
    error = _rust_bridge.call('pd_del_check_active_scope', {
        'scope': dict(scope) if scope else None,
        'owner': repository.owner, 'project': repository.project,
        'aborted': bool(task.get('aborted')),
        'abort_event_set': bool(task.get('abort_event') is not None and task['abort_event'].is_set()),
        'plan_mode': bool((task.get('config') or {}).get('planMode')),
        'for_budget': bool(for_budget),
    }, sanitize=True)
    if error is not None:
        raise PermissionError(error)
    return scope


def _refuse_synthetic(repository, task, principal):
    error = _rust_bridge.call('pd_del_check_synthetic', {
        'principal_kind': principal.kind,
        'principal_owner': principal.require_owner() if principal.kind == 'user' else None,
        'owner': repository.owner,
        'attended': task.get('_attended'),
    }, sanitize=True)
    if error is not None:
        raise PermissionError(error)


def _refuse_read_only(repository, task):
    for path in (task.get('config') or {}).get('readOnlyPaths', []):
        if Path(repository.project).resolve().is_relative_to(Path(path).resolve()):
            raise PermissionError('Read-only project cannot authorize a writing worker')


def _issued_policy(task):
    policy = task.get('_coordinatorWorkerPolicy')
    has_policy = isinstance(policy, CoordinatorWorkerPolicy)
    verdict = _rust_bridge.call('pd_del_issued_policy_check', {
        'has_realtime_policy': has_policy,
        'tools_nonempty': bool(has_policy and policy.tools),
        'coordinator_model': policy.coordinator_model if has_policy else '',
    })
    if not verdict['ok']:
        if verdict['kind'] == 'missing_model':
            raise CoordinatorModelMissing(verdict['error'])
        raise PermissionError(verdict['error'])
    return policy


def admit_in_memory(repository, task):
    """The refusals of a delegation that need no storage, checked before it returns.

    Its birth repeats them with every stored fact (``source_for_task``,
    ``policy_for_task``). A continuation's principal and policy come from its
    grant, so only its activity is checked here.
    """
    _active_scope(repository, task, for_budget=False)
    from .admission import is_dispatch_task
    if is_dispatch_task(task):
        return
    _refuse_synthetic(repository, task, PrincipalContext.from_payload(task.get('_principalContext') or {}))
    _refuse_read_only(repository, task)
    _issued_policy(task)


_ORIGIN_KEY = '_coordinatorDelegationOrigin'


def origin_attempt(repository, task):
    """The attempt every delegation of this request is keyed by, resolved once per task.

    It is the original delegation's attempt (``original_delegation``): a
    continuation's grant names it, and a human request's account holds it as
    its first account (``SourceBudgetBinding.origin_attempt``); a request with
    no account delegates from its own attempt. The birth recomputes it from
    storage and refuses a mismatch.
    """
    identity = (repository.key, task.get('id'), task.get('_attemptId'))
    kept = task.get(_ORIGIN_KEY)
    if kept is not None and kept[0] == identity:
        return kept[1]
    from .admission import KEY, is_dispatch_task
    if is_dispatch_task(task):
        binding = (task.get('config') or {}).get(KEY) or {}
        attempt = repository.read(binding['assignmentId'])['request']['delegation']['attemptId']
    else:
        marker = task.get('_coordinatorRequestBudget')
        attempt = getattr(marker, 'origin_attempt', '') or task['_attemptId']
    task[_ORIGIN_KEY] = (identity, attempt)
    return attempt


def source_for_task(repository, task, *, for_budget=False, issued=False, delegated=False):
    """Resolve the current physical Coordinator, never a model-supplied Turn ID.

    ``issued``: a delegation this attempt issued while it ran completes on its
    own thread, so the attempt may have completed since; a Stop, failure or
    supersession still refuses it.

    ``delegated``: the caller acts on Workers (delegate, follow up, control,
    review, cancel, finish), so a lead's Turn without an owner message of its
    own acts under the owner's delegation (``lead_source``). Callers that need
    the owner's own words (forwarding, standing instructions, request accounts,
    Watchdog review changes) leave it False.
    """
    from .repository import one_decision
    with one_decision():
        return _source_for_task(repository, task, for_budget=for_budget, issued=issued, delegated=delegated)


def _source_for_task(repository, task, *, for_budget, issued, delegated=False):
    scope = _active_scope(repository, task, for_budget=for_budget)
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    from .continuation import current_continuation
    continuation = current_continuation(task, require_account=True)
    if continuation is not None:
        original = continuation['request']
        if repository.owner != continuation['grant']['owner'] or repository.project != original['projectPath']:
            raise PermissionError('Coordinator continuation belongs to another scope')
        return principal, deepcopy(original['authorizationSource']), repository.get_attempt(original['delegation']['attemptId'])
    _refuse_synthetic(repository, task, principal)
    repository.validate_binding(scope['conversation_id'], scope['binding_revision'])
    if not for_budget:
        _refuse_read_only(repository, task)
    turn = repository.read_turn(scope['conversation_id'], task.get('_turnId'), projection=False)
    attempt = repository.get_attempt(task.get('_attemptId'))
    _rust_bridge.call('pd_del_validate_source_attempt', {
        'scope_conv_id': scope['conversation_id'], 'turn_id': task.get('_turnId'),
        'attempt_id': task.get('_attemptId'), 'task_id': task.get('id'),
        'turn': turn if isinstance(turn, dict) else None,
        'attempt': attempt if isinstance(attempt, dict) else None, 'issued': bool(issued),
    }, sanitize=True)
    # The human-input fence (validate_human_source) checks this same read, projection included.
    human = repository.read_turn(scope['conversation_id'], turn.get('parentTurnId'))
    source = {'conversationId': scope['conversation_id'], 'turnId': human.get('turnId') if human else None,
              'projectionRevision': human.get('projectionRevision') if human else None}
    from .repository import SyntheticSource
    try:
        repository.validate_human_source(source)
    except SyntheticSource as refusal:
        source = _steered_owner_source(repository, task, turn)
        if source is None:
            source = _answered_owner_source(repository, task, turn, attempt)
        delegation_refusal = None
        from lib.lifecycle_approval import DelegationRefused
        if source is None and delegated:
            try:
                source = lead_source(repository, task, scope, turn, attempt, human=human)
            except DelegationRefused as error:
                delegation_refusal = error
        if source is None:
            raise _nonhuman_request(human, refusal, delegation_refusal) from refusal
    from .repository import stopped_after
    if stopped_after(repository.owner, scope['conversation_id'], attempt.get('createdAt', 0) / 1000,
                     client=repository.client):
        raise PermissionError('Original Coordinator request was stopped')
    return principal, source, attempt


def _steered_owner_source(repository, task, turn):
    """The first owner message steered into this reply and delivered to its model, as a source.

    A Turn whose own input is nonhuman (a notice, a relayed report, a channel
    event) has no request of its own; the owner's message that reached its model
    is one, as if the owner had sent it as the Turn's input. Delivery is this
    executor's confirmed model consumption or one an earlier attempt of the Turn
    recorded; the steer's committed author decides humanity, never its text.
    """
    from lib.tasks_pkg.committed_steers import live_turn_steer_records
    from lib.turn_initiation import STEER_BLOCK_PREFIX, require_human_turn, steer_author_turn
    records = [dict(r) for r in list(live_turn_steer_records(task)) + list(task.get('_userSteerInjects') or ())
               if isinstance(r, Mapping)]
    for cand in _rust_bridge.call('pd_del_filter_steered_candidates', {
        'records': records, 'steer_block_prefix': STEER_BLOCK_PREFIX,
    }, sanitize=True):
        try:
            require_human_turn(steer_author_turn(cand['author']), user_id=repository.owner)
        except ValueError:
            continue
        return {'conversationId': turn['conversationId'], 'turnId': turn['turnId'],
                'projectionRevision': 1, 'steerId': cand['steer_id']}
    return None


# A lead's task records here each ask_human answer its model received (the handler's result).
OWNER_ANSWERS_KEY = '_ownerGuidanceAnswers'


def answered_question(projection, guidance_id):
    """The owner's durable answer receipt of ask_human question ``guidance_id`` in a reply projection."""
    return _rust_bridge.call(
        'pd_del_answered_question',
        {'projection': projection, 'guidance_id': str(guidance_id)},
        sanitize=True,
    )


def _answered_owner_source(repository, task, turn, attempt):
    """The owner's answer to this reply's own question, delivered to its model, as a source.

    Audit 2026-11-18 #5 (A6): a lead whose Turn has no owner message of its own
    asked the owner, received the answer on its question card, and still could
    not act on it. The answer is the owner's own words for this reply: the card
    is answered only through the owner's answer command (an agent never answers a
    question, docs/ROUTER.md R9), and its durable receipt is immutable. Delivery
    is this executor's own ask_human result, or an answer_guidance resume, whose
    model replays every answered question of the Turn.
    """
    delivered = list(task.get(OWNER_ANSWERS_KEY) or ())
    resumed = isinstance(attempt, Mapping) and attempt.get('operation') == 'answer_guidance'
    if not delivered and not resumed:
        return None
    reply = repository.read_turn(turn['conversationId'], turn['turnId'])
    projection = (reply or {}).get('projection') if isinstance(reply, Mapping) else None
    candidates = delivered or [question.get('guidanceId') for question in (projection or {}).get('toolRounds') or ()
                               if isinstance(question, Mapping)]
    for guidance_id in candidates:
        if isinstance(guidance_id, str) and answered_question(projection, guidance_id) is not None:
            return {'conversationId': turn['conversationId'], 'turnId': turn['turnId'],
                    'projectionRevision': 1, 'guidanceId': guidance_id}
    return None


LEAD_AUTHORITY = 'lead_authority'
# The lead_authority record each thread's current lead act resolved its source from.
_LEAD_ACT = threading.local()


def lead_source(repository, task, scope, turn, attempt, *, human=None):
    """The owner's delegation as the source of a lead Turn without an owner message of its own.

    Owner decision 2026-11-18 (docs/ROUTER.md R9): 「我的权限要全部下放给负责人们」.
    Under the owner's full grant (``lifecycle_approval``, scope ``lead_authority``)
    a wake, relay or notice Turn of the Global Router or a Project Router acts on
    Workers on its own judgment. The gate re-checks the live grant on every call
    (revocation refuses at once) and records one audit action per lead Attempt
    (the idempotency key), before any effect. Without a grant it raises the gate's
    ``DelegationRefused`` (the caller's nonhuman refusal names its code;
    ``audit.log`` records it); it returns ``None`` for the Watchdog, which is not
    a lead. The act that used it settles the record with its outcome (``lead_act``).
    """
    from lib import lifecycle_approval as gate
    from lib.router.watchdog.binding import is_watchdog_scope
    from lib.router.owner_delegation import LEAD_DELEGATION_WORDS, router_requester
    if is_watchdog_scope(scope):
        return None
    requester = router_requester(task, scope)
    gate.check_delegation(repository.owner, requester, LEAD_AUTHORITY)
    p = _rust_bridge.call('pd_del_lead_source_payload', {
        'conv_id': turn['conversationId'], 'turn_id': turn['turnId'],
        'attempt_id': attempt['attemptId'], 'project': repository.project,
        'human_turn_id': (human['turnId'] if isinstance(human, Mapping)
                          and isinstance(human.get('turnId'), str) else None),
        'words': LEAD_DELEGATION_WORDS,
    })
    record, _ = gate.begin_delegated_action(
        repository.owner, requester, scope=LEAD_AUTHORITY, key=p['key'],
        reason=p['reason'], trigger=p['trigger'], target=p['target'],
        trigger_source=_input_source(human))
    if getattr(_LEAD_ACT, 'used', None) is not None:
        _LEAD_ACT.used = (repository.owner, record['id'])
    return {'conversationId': turn['conversationId'], 'turnId': turn['turnId'], 'projectionRevision': 1,
            'ownerDelegation': record['id']}


def _input_source(human):
    from lib.turn_initiation import resolve_turn_initiator
    return resolve_turn_initiator(human) if isinstance(human, Mapping) else None


@contextmanager
def lead_act(action):
    """Settle the ``lead_authority`` record a lead act used with that act's outcome.

    Audit 2026-11-18 (Global Router verification efb9d9dd): lead records stayed
    ``accepted`` forever while every other delegated action settles
    ``completed``/``failed``. A lead act is one acting tool call (or one Worker
    birth); it settles the record only when its source came from
    ``lead_source`` in this thread. The record is per lead Attempt, so it holds
    the latest act's outcome; the lead-audit stream keeps every act. The body
    calls ``failed(code, detail)`` when the act returns a refusal instead of raising.
    """
    previous = getattr(_LEAD_ACT, 'used', None)
    _LEAD_ACT.used = ()
    outcome = {}

    def failed(code, detail):
        outcome.update(code=code, detail=detail)

    try:
        yield failed
    except BaseException as error:
        outcome.setdefault('code', getattr(error, 'code', None) or type(error).__name__)
        outcome.setdefault('detail', str(error) or type(error).__name__)
        raise
    finally:
        used, _LEAD_ACT.used = _LEAD_ACT.used, previous
        if used:
            from lib import lifecycle_approval as gate
            try:
                gate.settle_delegated_action(
                    used[0], used[1], status='failed' if outcome else 'completed',
                    code=outcome.get('code'), detail=outcome.get('detail'), action=action)
            except Exception as error:
                # The act already happened; its audit settlement never changes its result.
                logger.warning('[LeadAuthority] settlement of %s after %s failed: %s', used[1], action, error)


def _nonhuman_request(human, refusal, delegation_refusal=None):
    from lib.turn_initiation import resolve_turn_initiator
    from .repository import NonhumanRequest
    initiator = resolve_turn_initiator(human)
    code = getattr(delegation_refusal, 'code', None)
    msg = _rust_bridge.call(
        'pd_del_nonhuman_message',
        {
            'initiator': str(initiator or 'unknown'),
            'refusal': str(refusal),
            'delegation_code': code,
            'delegation_msg': None if delegation_refusal is None else str(delegation_refusal),
        },
    )
    return NonhumanRequest(msg)


def policy_for_task(repository, task, attempt):
    from .continuation import current_continuation
    continuation = current_continuation(task, require_account=True)
    if continuation is not None:
        return deepcopy(continuation['request']['delegation']['policy'])
    policy = _issued_policy(task)
    shared, prior = request_delegation(repository, task)
    if prior is not None:
        return deepcopy(prior['request']['delegation']['policy'])
    result = _rust_bridge.call('pd_del_build_policy', {
        'config': policy.config, 'shared_id': shared['id'] if shared is not None else None,
        'tools': list(policy.tools), 'coordinator_tools': list(policy.coordinator_tools),
        'coordinator_model': policy.coordinator_model, 'model': policy.model,
        'mcp_servers': list(policy.mcp_servers),
        'max_stalled_turns': CONTRACT['delegationDefaults']['maxStalledTurns'],
    }, sanitize=True)
    _validate_schema(result, 'workerPolicy')
    return result


def validate_source(repository, request, *, value=None):
    """Live policy/birth validation shared by admission, tools and model sends.

    ``value`` is the caller's loaded dispatch snapshot. When it holds the request
    budget row, that row decides: its authority fields are immutable and its
    accounts append-only, so rereading it within the same check cannot differ.
    """
    delegation = request.get('delegation')
    if request.get('profile', {}).get('mode') not in ('project', 'coordinator'):
        if delegation is not None:
            raise ProjectDispatchError('Delegation policy requires the project worker profile')
        return
    _validate_schema(delegation, 'workerDelegation')
    if request.get('profile', {}).get('mode') == 'coordinator':
        _validate_schema(delegation['policy'].get('continuation'), 'coordinatorContinuationPolicy')
        _validate_schema(request.get('coordinatorWake'), 'coordinatorWake')
    source = repository.read_turn(request['coordinatorId'], delegation['turnId'], projection=False)
    attempt = repository.get_attempt(delegation['attemptId'])
    _rust_bridge.call('pd_del_validate_source_structural', {
        'request': request, 'source': source, 'attempt': attempt,
    }, sanitize=True)
    policy = delegation['policy']
    if policy.get('requestBudgetId'):
        from .request_budget import validate_policy
        budget = policy['requestBudgetId']
        if value is None or not any(row['id'] == budget for row in value.get('requestBudgets', [])):
            value = repository._load(repository._selection(budgets=[budget], cohort=False))[0]
        validate_policy(repository, value, request)
    from .repository import stopped_after
    if stopped_after(repository.owner, request['coordinatorId'], attempt.get('createdAt', 0) / 1000,
                     client=repository.client):
        raise PermissionError('Original Coordinator request was stopped')


# The brief leads the input: it is the assignment, so its first line names the
# Worker's work (conversation and Project Brain titles). The owner's request is
# not repeated: the source line links it for get_conversation
# (docs/PROJECT_COORDINATION.md "Continuation context is anchored on the task board").
WORKER_INPUT_SOURCE_HEAD = '\n\nDelegated for the owner\'s request in conversation '
WORKER_INPUT_SOURCE_TAIL = (': read it with get_conversation when its exact words or attachments matter. '
                            'This is delegated context, not a new human authorization.')
_WORKER_INPUT_SOURCE_RE = re.compile(
    re.escape(WORKER_INPUT_SOURCE_HEAD) + r'[^\n;]+; Turn [^\n]+?' + re.escape(WORKER_INPUT_SOURCE_TAIL))


def worker_input_brief(text: str) -> str | None:
    """The brief of a ``worker_input`` envelope, else ``None``."""
    return _rust_bridge.call('pd_del_worker_input_brief', {'text': text})


def worker_input_source(repository, request):
    """The source line of a delegated input, after checking the source is still the accepted one."""
    source = request['authorizationSource']
    turn = None
    guidance_answered = False
    if 'steerId' in source:
        from lib.turn_initiation import steered_input_turn
        turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner)
        try:
            steered_input_turn(turn, source['steerId'])
        except ValueError as error:
            raise PermissionError('Original worker objective changed before dispatch') from error
    elif 'guidanceId' in source:
        turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner)
        guidance_answered = bool(turn and answered_question(turn.get('projection'), source['guidanceId']) is not None)
    elif 'ownerDelegation' in source:
        turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner,
                                   include_projection=False)
    else:
        turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner)
    return _rust_bridge.call('pd_del_worker_input_source_format', {
        'source': source, 'turn': turn, 'guidance_answered': guidance_answered,
    }, sanitize=True)


def worker_input(repository, request):
    """The assigned brief plus a link to its source; the accepted grant owns authority."""
    return request['brief'] + worker_input_source(repository, request)


FOLLOW_UP_INPUT_HEADER = (
    'Follow-up instruction from your Coordinator for this same assignment (delegated '
    'context, not a new human authorization). Continue in your existing checkout. Your '
    'reply becomes the assignment result the Coordinator reviews, so state the complete '
    'outcome.\n\n')


def follow_up_input(instruction):
    """A Coordinator follow-up within the same assignment: delegated context, not authority."""
    return _rust_bridge.call('pd_del_follow_up_input', {'instruction': instruction})


def follow_up_instruction(text: str) -> str | None:
    """The instruction of a ``follow_up_input`` envelope, else ``None``."""
    return _rust_bridge.call('pd_del_follow_up_instruction', {'text': text})


def successor_brief(predecessor, instruction, *, held_checkpoint=None):
    """The brief of a new assignment that continues a final result in its conversation."""
    return _rust_bridge.call(
        'pd_del_successor_brief',
        {
            'predecessor_id': predecessor['id'],
            'instruction': instruction,
            'held_checkpoint': held_checkpoint,
        },
    )


class ReviewResultChanged(ProjectDispatchError):
    """The reviewed result revision is not the completed Worker Turn's current one; nothing was recorded.

    The result revision is the Turn's ``modelContextRevision``: display-only
    enrichment (translation overlays, usage, timing) never advances it, but a
    genuine change such as late background-command output does, after which the
    reviewer must judge the result again.
    """

    code = 'result_revision_changed'
    execution_started = False

    def __init__(self, requested, current, checkpoint_sha):
        p = _rust_bridge.call('pd_del_review_changed_payload', {
            'requested': requested, 'current': current, 'checkpoint_sha': checkpoint_sha,
        })
        super().__init__(p['message'])
        self.details, self.recovery = p['details'], p['recovery']


def _registered_checkpoint(repository, row):
    """The checkpoint a repeated review would pin: the pinned one, else the registered workspace's."""
    if row.get('publication'):
        return row['publication']['checkpointSha']
    if row['request'].get('profile', {}).get('mode') not in ('files', 'project'):
        return None
    workspace = repository.get_workspace(str(Path(repository.project).expanduser().resolve()),
                                         repository.workspace_task_id(row), user_id=repository.owner)
    return (workspace or {}).get('checkpoint_sha') or None


def _superseding_rework(repository, row, attempt, recorded, review):
    """A rework that supersedes the recorded accept or reject of the same result, else ``review``."""
    is_final = False
    if (review['decision'] == 'rework'
            and recorded.get('decision') in ('accept', 'reject')
            and recorded.get('resultRevision') == review['resultRevision']):
        from .publication import delivery_final
        is_final = bool(delivery_final(row, attempt, repository.get_workspace))
    return _rust_bridge.call(
        'pd_del_superseding_rework',
        {'recorded': recorded, 'review': review, 'delivery_is_final': is_final},
    )


def review_worker(repository, task, arguments):
    """Pin a Coordinator review/publication without representing human acceptance."""
    _validate_schema(arguments, 'coordinatorReviewRequest')
    if arguments.get('checkpoint_sha') and arguments['decision'] != 'accept':
        raise ValueError('Only accepted work may request checkpoint publication')
    def record(value):
        row = repository._find(value, arguments['assignment_id'])
        worker_control(repository, task, row, session=True)
        repository.validate_own(repository._admission(row), value=value)
        execution = row['execution'] or {}
        attempt = repository.get_attempt(execution.get('attemptId'))
        turn = repository.turn_get(row['request']['recipientId'], execution.get('turnId'),
                                   user_id=repository.owner, include_projection=False)
        _rust_bridge.call('pd_del_review_worker_validate_completed', {
            'row': row, 'attempt': attempt, 'turn': turn,
        }, sanitize=True)
        if model_context_revision(turn) != arguments['result_revision']:
            raise ReviewResultChanged(arguments['result_revision'], model_context_revision(turn),
                                      _registered_checkpoint(repository, row))
        review = {'actor': 'coordinator', 'decision': arguments['decision'],
                  'note': arguments['note'], 'resultRevision': arguments['result_revision']}
        from .acceptance import judged
        verdicts = judged(row['request'].get('acceptance') or [], arguments['decision'],
                          arguments.get('acceptance_results'))
        if verdicts:
            review['acceptanceResults'] = verdicts
        checkpoint = arguments.get('checkpoint_sha')
        recorded = row['review']
        delivery_is_final = False
        if (recorded is not None and review['decision'] == 'rework'
                and recorded.get('decision') in ('accept', 'reject')
                and recorded.get('resultRevision') == review['resultRevision']):
            from .publication import delivery_final
            delivery_is_final = bool(delivery_final(row, attempt, repository.get_workspace))
        workspace = project_root = work_id = None
        if checkpoint:
            project_root = str(Path(repository.project).expanduser().resolve())
            work_id = repository.workspace_task_id(row)
            workspace = repository.get_workspace(project_root, work_id, user_id=repository.owner)
        decided = _rust_bridge.call('pd_del_review_worker_decide', {
            'recorded': recorded, 'old_publication': row.get('publication'),
            'checkpoint': checkpoint, 'review': review, 'delivery_is_final': delivery_is_final,
            'workspace': workspace, 'work_id': work_id, 'owner': repository.owner,
            'project_root': project_root, 'expected_admission': repository._admission(row),
            'executor_task_id': attempt.get('taskId') or '',
            'origin_task_id': row['request']['delegation']['taskId'],
            'result_revision': arguments['result_revision'],
            'grant_revision': row['grant']['revision'],
            'now': repository.clock(),
        }, sanitize=True)
        if decided['publication'] is not None:
            row['publication'] = decided['publication']
        row['review'] = decided['review']
        return row
    return repository._change(record, selected=repository._assignment_selection(arguments['assignment_id']))


def validate_delegation_policy(repository, value, request):
    """Fence request identity and issued capabilities inside the grant CAS."""
    delegation = request['delegation']
    from .request_budget import validate_policy
    validate_policy(repository, value, request)
    _rust_bridge.call(
        'pd_del_validate_policy_consistency',
        {'assignments': value['assignments'], 'delegation': delegation},
    )

"""Retry existing project grants at known idle/recovery lifecycle events only.

Entry points: ``recover_conversation_dispatch`` resolves one owner-scoped
metadata snapshot at durable lane settlement; ``recover_project_dispatch``
accepts an already discovered owner/canonical-project scope from an existing
recovery driver. Neither discovers owners/projects, polls, constructs a human
principal, or runs on a view/GET path. Explicit continuation policies may derive
Coordinator grants through continuation.py after worker recovery. The repository
and the ordinary stable command/atomic birth guards remain the only dispatch
authority. Dependencies are injectable metadata, repository,
trusted service and existing conversation STOP watermark ports.

The existing startup driver calls recover_persisted_dispatch: one bounded
cursor pass over this grant namespace, with no poller. New versioned grants use
durable Stop withdrawal; legacy rows cannot be auto-promoted through a TTL fence.
"""
from __future__ import annotations

import logging
import time
from collections.abc import Mapping
from contextlib import ExitStack

from lib.conversations.project_identity import normalize_project_path
from lib.identity import require_user_id
from lib.log import get_logger
from . import _rust_bridge
from .repository import LIMITS, ProjectDispatchRepository
from .service import ProjectDispatchService

logger = get_logger(__name__)


def _stats():
    return dict(scanned=0, eligible=0, accepted=0, deferred=0, aborted=0,
                skipped=0, failed=0)


# Filters that only select another lane's pass; they say nothing about this one.
# Coordinator wakes belong to continuation.recover_coordinator, never this pass.
_RECOVERY_FILTERS = frozenset({'coordinator_profile', 'other_scope', 'other_recipient',
                               'not_a_dependent'})


def _filter_reason(assignment, *, owner, project, recipient_id, coordinator_only, affected) -> str:
    """The skip reason recovery decides from the discovered row alone, or ''."""
    return _rust_bridge.call(
        'pd_rec_filter_reason',
        {
            'assignment': assignment,
            'owner': owner,
            'project': project,
            'recipient_id': recipient_id,
            'coordinator_only': bool(coordinator_only),
            'affected': list(affected) if affected is not None else None,
        },
    )


def _recovery_skip_reason(assignment, repository, *, owner, project, recipient_id,
                          coordinator_only, affected, clock, attempts=None) -> str:
    """Why recovery leaves this assignment alone, or '' when it is eligible."""
    reason = _filter_reason(assignment, owner=owner, project=project, recipient_id=recipient_id,
                            coordinator_only=coordinator_only, affected=affected)
    if reason:
        return reason
    resume = None
    if assignment['execution'] is not None:
        attempt = (attempts or {}).get(assignment['execution']['attemptId'])
        if isinstance(attempt, Exception):
            raise attempt
        resume = repository.restart_resume(assignment, attempt=attempt)
        if resume is None:
            return 'execution_not_restart_paused'
    now = clock() if assignment['request']['budget'].get('deadline') is not None else 0.0
    return _rust_bridge.call(
        'pd_rec_post_filter_skip_reason',
        {'assignment': assignment, 'resume': resume, 'now': float(now)},
    )


def _log_recovery_skip(assignment, owner, reason: str) -> None:
    """Leave a trace for every decision not to resume a lane that has run."""
    level_name = _rust_bridge.call(
        'pd_rec_log_level',
        {'has_execution': assignment['execution'] is not None, 'reason': reason},
    )
    level = {'DEBUG': logging.DEBUG, 'WARNING': logging.WARNING}.get(level_name, logging.INFO)
    logger.log(level, '[ProjectDispatch] recovery left assignment=%s owner=%s unresumed: %s',
               assignment.get('id'), owner, reason)


def recover_project_dispatch(owner: int, project: str, *, recipient_id=None, coordinator_only=False,
                             repository=None, service=None, prerequisite_id=None,
                             was_aborted_after=None, clock=None) -> dict:
    """One bounded retry pass over an explicitly known owner/project record.

    Idle callbacks restrict to their recipient lane; a caller in an existing
    boot driver may omit recipient_id for its already discovered project.
    Execution associations are never rebound, even if the executor failed.
    Duplicate callbacks/uncertain ACKs reuse admission and the stable command.
    """
    owner = require_user_id(owner, context='project dispatch recovery')
    if not isinstance(project, str) or not project.strip():
        raise ValueError('Project dispatch recovery requires a canonical project')
    project = normalize_project_path(project.strip())
    repository = (repository if repository is not None
                  else ProjectDispatchRepository(owner, project))
    if repository.owner != owner or repository.project != project:
        raise PermissionError('Project dispatch recovery scope differs from repository')
    service = service if service is not None else ProjectDispatchService(repository)
    if was_aborted_after is None:
        from lib.conversation_sync.pending_abort import was_pending_abort_after
        was_aborted_after = was_pending_abort_after
    clock = clock if clock is not None else time.time
    # Discovery only: every decision below re-reads its own row or snapshot, so
    # concurrent writers cannot make this read uncertain (repository.discover).
    # Dependency reachability still needs the full backward graph.
    if recipient_id is not None and prerequisite_id is None:
        rows, settled = repository.discover(recipient_id=recipient_id)
    else:
        rows, settled = repository.discover()
    if repository.storage_version == 1 and len(rows) > LIMITS['assignmentsPerProject']:
        raise ValueError('Project dispatch recovery record exceeds its bounded capacity')
    affected = (
        set(_rust_bridge.call('pd_rec_affected_dependents', {'rows': rows, 'prerequisite_id': prerequisite_id}))
        if prerequisite_id is not None else None
    )
    stats = _stats()
    # Every lane the filters leave is decided from its execution attempt: read
    # them in one exchange, not one round trip per lane.
    attempts = repository.read_attempts(
        assignment['execution']['attemptId'] for assignment in rows
        if assignment['execution'] is not None and assignment.get('review') is None
        and not _filter_reason(assignment, owner=owner, project=project, recipient_id=recipient_id,
                               coordinator_only=coordinator_only, affected=affected))
    for assignment in rows:
        stats['scanned'] += 1
        if (assignment['execution'] is not None
                and (recipient_id is None or assignment['request']['recipientId'] == recipient_id)
                and any(item['phase'] == 'dispatch_intent' for item in assignment['modelAttempts'])):
            # Startup and lane settlement close intents whose request ended
            # without a recorded settlement; live leases keep blocking.
            try:
                repository.settle_ended_model_intents(assignment['id'])
            except Exception:
                logger.warning('[ProjectDispatch] ended intent settlement retained owner=%s '
                               'assignment=%s', owner, assignment.get('id'), exc_info=True)
        try:
            request, grant = assignment['request'], assignment['grant']
            reason = _recovery_skip_reason(
                assignment, repository, owner=owner, project=project, recipient_id=recipient_id,
                coordinator_only=coordinator_only, affected=affected, clock=clock, attempts=attempts)
            if reason:
                stats['skipped'] += 1
                _log_recovery_skip(assignment, owner, reason)
                continue
            # Preserve observed STOP beyond the runtime watermark's TTL by
            # revoking this existing grant, never by granting new authority.
            # The durable watermark also completes a Stop whose own grant
            # revocation lost its bounded CAS.
            if (any(was_aborted_after(conversation_id, owner, grant['createdAt'])
                    for conversation_id in dict.fromkeys(
                        (request['coordinatorId'], request['recipientId'])))
                    or repository.stopped(assignment)):
                repository.revoke(assignment['id'], expected_revision=grant['revision'])
                stats['aborted'] += 1
                logger.info('[ProjectDispatch] recovery withdrew assignment=%s owner=%s: '
                            'a recorded Stop postdates its grant', assignment['id'], owner)
                continue
            binding = repository.admission(assignment['id'])
            stats['eligible'] += 1
            # This service alone revalidates live grant/scope/deadline, restores
            # SystemIdentity, and births with laneidle/reject_if_human_queued.
            outcome = service.dispatch_authorized(binding)
            dispatch = outcome.get('dispatch')
            if dispatch == 'aborted':
                # STOP may race the initial probe. The shared birth seam uses
                # grant.createdAt, so retain its aborted verdict durably too.
                repository.revoke(assignment['id'], expected_revision=grant['revision'])
            if dispatch in ('accepted', 'deferred', 'aborted'):
                stats[dispatch] += 1
            else:
                raise ValueError('Trusted dispatch recovery returned no dispatch verdict')
        except Exception as error:
            # A revoked/rebound/stale or unavailable grant must not starve the
            # remaining assignments. Never mutate/replenish its budget here.
            stats['failed'] += 1
            # The watchdog drops typed refusals, so this line is their only trace;
            # anything else also keeps its traceback.
            logger.warning('[ProjectDispatch] recovery skipped unavailable grant owner=%s '
                           'assignment=%s: %s: %s', owner, assignment.get('id'),
                           type(error).__name__, error,
                           exc_info=not isinstance(error, (PermissionError, ValueError)))
            from lib.router.watchdog.signals import report_recovery_failure
            report_recovery_failure(owner, project, error, assignment=assignment)
    if any(row['request'].get('delegation', {}).get('policy', {}).get('continuation') for row in rows):
        from .continuation import recover_coordinator
        for outcome in recover_coordinator(repository, service=service, discovered=(rows, settled)):
            if outcome in stats:
                stats[outcome] += 1
    return stats


def wake_project_dependents(owner: int, project: str, assignment_id: str, *,
                            repository=None, service=None) -> dict:
    """Best-effort post-ACK notification, outside publication/repository locks.

    Notification is not authority: the existing service rechecks exact live
    prerequisites and atomic human-lane priority. A notification whose pass
    fails is retained as a ``dependents`` pending wake (one fault per episode)
    until a later pass completes it.
    """
    from . import pending_wakes
    entry = pending_wakes.dependents_entry(assignment_id)
    repository = (repository if repository is not None
                  else ProjectDispatchRepository(owner, project))
    try:
        stats = recover_project_dispatch(owner, project, prerequisite_id=assignment_id,
            repository=repository, service=service, clock=repository.clock)
    except Exception as error:
        logger.warning('[ProjectDispatch] dependent wake retained for recovery '
                       'owner=%s assignment=%s', owner, assignment_id, exc_info=True)
        pending_wakes.retain(owner, project, entry, 'dependents', error, client=repository.client,
                             assignmentId=assignment_id)
        stats = _stats()
        stats['failed'] = 1
        return stats
    pending_wakes.complete(owner, project, entry, client=repository.client)
    return stats


def wake_coordinators(owner: int, project: str, *, repository=None, service=None) -> list:
    """Best-effort post-ACK notification of a held delivery receipt to idle Coordinators.

    A held receipt (blocked, failed, preserved) changes no dependency's
    readiness; it is news only to the Worker's Coordinator, whose continuation
    derives its wake from that receipt (``continuation.recover_coordinator``:
    one wake per request and evidence frontier, none while its Turn runs). A
    pass that fails is retained as the ``project`` pending wake.
    """
    from . import pending_wakes
    from .continuation import recover_coordinator
    repository = (repository if repository is not None
                  else ProjectDispatchRepository(owner, normalize_project_path(project)))
    try:
        return recover_coordinator(repository, service=service)
    except Exception as error:
        logger.warning('[ProjectDispatch] held-delivery Coordinator wake retained for recovery '
                       'owner=%s project=%s', owner, repository.project, exc_info=True)
        pending_wakes.retain(owner, repository.project, pending_wakes.PROJECT, 'project', error,
                             client=repository.client)
        return ['deferred']


def recover_recipient(owner: int, project: str, recipient_id: str, *, coordinator_only=False,
                      repository=None, service=None, was_aborted_after=None, clock=None) -> dict:
    """A settlement drain of one lane, retained durably until a pass of it completes.

    A pass that fails is kept as a ``recipient`` pending wake and re-raised: the
    drain's own handler is the one place that reports each failed occurrence.
    """
    from . import pending_wakes
    entry = pending_wakes.recipient_entry(recipient_id)
    repository = (repository if repository is not None
                  else ProjectDispatchRepository(owner, normalize_project_path(project)))
    try:
        stats = recover_project_dispatch(owner, project, recipient_id=recipient_id,
            coordinator_only=coordinator_only, repository=repository, service=service,
            was_aborted_after=was_aborted_after, clock=clock)
    except Exception as error:
        pending_wakes.retain(owner, repository.project, entry, 'recipient', error, report=False,
                             client=repository.client, recipientId=recipient_id)
        raise
    pending_wakes.complete(owner, repository.project, entry, client=repository.client)
    return stats


def recover_conversation_dispatch(conversation_id: str, *, user_id: int,
                                  conversations=None, repository_factory=None,
                                  service_factory=None, was_aborted_after=None,
                                  clock=None, coordinator_only=False) -> dict:
    """Resolve current canonical scope from metadata, not an old task cwd.

    A missing conversation/project is inert. No transcript or owner catalog is
    loaded. This entry point is called only after the ordinary human/background
    queue drain has had priority at durable settlement.
    """
    owner = require_user_id(user_id, context='project dispatch idle recovery')
    if conversations is None:
        from lib.conversations.repository import ConversationRepository
        conversations = ConversationRepository()
    row = conversations.get(conversation_id, user_id=owner, include_messages=False)
    metadata = getattr(row, 'metadata', row)
    project = _rust_bridge.call('pd_rec_extract_settings_project', {
        'metadata': dict(metadata) if isinstance(metadata, Mapping) else None,
        'require_coordinator_source': False,
    }, sanitize=True)
    if not project:
        return _stats()
    project = normalize_project_path(project)
    repository_factory = repository_factory or ProjectDispatchRepository
    service_factory = service_factory or ProjectDispatchService
    repository = repository_factory(owner, project)
    return recover_recipient(owner, project, conversation_id, coordinator_only=coordinator_only,
        repository=repository, service=service_factory(repository),
        was_aborted_after=was_aborted_after, clock=clock)


__all__ = ['recover_conversation_dispatch', 'recover_project_dispatch', 'recover_recipient',
           'wake_project_dependents']


def revoke_conversation_dispatch(conversation_id, *, user_id, occurred_at=None,
                                 conversations=None, repository_factory=None,
                                 lock_factory=None, stop_client=None):
    """Real Stop withdraws existing grants durably before its runtime fence expires.

    The acknowledged Stop watermark is the withdrawal: admission refuses every
    grant created before it, so a watermark failure propagates as an
    unconfirmed Stop. Revoking the referenced grant records follows it; a busy
    publication lock or a lost bounded CAS returns ``pending_revocation``.
    Settlement or startup recovery revokes an unstarted grant it would otherwise
    retry from the same watermark, and a repeated Stop revokes any referenced grant.

    ``occurred_at`` is the human Stop's own time. A repeated Stop of an already
    ended attempt passes its settlement time (0 when unknown): the watermark
    never moves forward, so grants created after the original Stop keep their
    authority, while the original withdrawal is still retired.
    """
    owner = require_user_id(user_id, context='project dispatch Stop')

    timestamp = time.time() if occurred_at is None else occurred_at
    from .repository import DispatchContention, record_stop
    # The stored watermark keeps the maximum Stop time; revoke against it so a
    # terminal retry dated at settlement still retires the original withdrawal.
    timestamp = record_stop(owner, conversation_id, timestamp, client=stop_client)
    outcome = {'revoked': 0, 'withdrawal': 'complete'}
    if conversations is None:
        from lib.conversations.repository import ConversationRepository
        conversations = ConversationRepository()
    snapshot = conversations.get(conversation_id, user_id=owner, include_messages=False)
    metadata = getattr(snapshot, 'metadata', snapshot)
    project = _rust_bridge.call('pd_rec_extract_settings_project', {
        'metadata': dict(metadata) if isinstance(metadata, Mapping) else None,
        'require_coordinator_source': False,
    }, sanitize=True)
    if not project:
        return outcome
    project = normalize_project_path(project)
    repository = (repository_factory or ProjectDispatchRepository)(owner, project)

    def referenced_rows():
        return _rust_bridge.call(
            'pd_rec_referenced_grants',
            {'rows': repository.list(), 'conversation_id': conversation_id, 'timestamp': float(timestamp)},
        )

    # A conversation with no referenced grant has nothing to order against publication.
    try:
        if not referenced_rows():
            return outcome
    except DispatchContention:
        pass
    from lib.integration_control import IntegrationLockBusy, _repo_lock
    lock_factory = lock_factory or _repo_lock
    with ExitStack() as lock:
        try:
            lock.enter_context(lock_factory(project, wait=False))
        except IntegrationLockBusy:
            # The acknowledged watermark already withdrew authority; never wait
            # for a publisher to finish before acknowledging Stop.
            outcome['withdrawal'] = 'pending_revocation'
            logger.info('[ProjectDispatch] Stop recorded; publication lock busy '
                        'owner=%s conversation=%s', owner, conversation_id)
            return outcome
        try:
            # Reread under the same lock as publication's final checks.
            for row in referenced_rows():
                repository.revoke(row['id'], expected_revision=row['revision'])
                outcome['revoked'] += 1
        except DispatchContention:
            # Concurrent writers share the project CAS; later grants would
            # contend the same way, so they stay pending with this one.
            outcome['withdrawal'] = 'pending_revocation'
            logger.warning('[ProjectDispatch] Stop recorded; grant revocation retained for '
                           'recovery owner=%s conversation=%s revoked=%d', owner,
                           conversation_id, outcome['revoked'], exc_info=True)
    return outcome


def worker_conversation_admission(conversation_id, *, user_id, conversations=None,
                                  repository_factory=None):
    """Admission of the delegation that owns a Coordinator-created Worker conversation.

    A completion from a Worker turn that ran without its binding is still
    governed by this grant. Only Worker conversations (``_coordinatorSource``)
    qualify, so ordinary and Coordinator conversations keep their own wake.
    Returns the latest such admission or ``None``. It grants no authority; the
    caller validates the grant.
    """
    owner = require_user_id(user_id, context='project dispatch Worker conversation')
    if conversations is None:
        from lib.conversations.repository import ConversationRepository
        conversations = ConversationRepository()
    snapshot = conversations.get(conversation_id, user_id=owner, include_messages=False)
    metadata = getattr(snapshot, 'metadata', snapshot)
    project = _rust_bridge.call('pd_rec_extract_settings_project', {
        'metadata': dict(metadata) if isinstance(metadata, Mapping) else None,
        'require_coordinator_source': True,
    }, sanitize=True)
    if not project:
        return None
    repository = (repository_factory or ProjectDispatchRepository)(
        owner, normalize_project_path(project))
    latest_id = _rust_bridge.call('pd_rec_latest_worker_assignment_id', {
        'rows': repository.list(), 'conversation_id': conversation_id,
    })
    return repository.admission(latest_id) if latest_id is not None else None


def recover_persisted_dispatch(*, client=None, repository_factory=None, recovery=None):
    """One startup pass through the existing record cursor, not a scheduler.

    Four max-size grant records bound an RPC page to 16 MiB plus framing.
    Only versioned grants produced with durable Stop withdrawal can auto-start;
    legacy rows remain readable and require explicit human dispatch.
    """
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client()
    recovery = recovery or recover_project_dispatch
    repository_factory = repository_factory or ProjectDispatchRepository
    from .repository import NAMESPACE
    cursor = ''; scopes = 0
    # One startup pass is one episode of a Router Watchdog recovery signal.
    episode = int(time.time() * 1000)
    while True:
        page = client.query('record.list', {'namespace': NAMESPACE, 'prefix': '',
                            'after_key': cursor, 'limit': 4}, deadline=30.0)
        validated = _rust_bridge.call('pd_rec_validate_persisted_page', {
            'page': page, 'cursor': cursor,
        }, sanitize=True)
        if not validated['rows']:
            break
        cursor = validated['cursor']
        for item in validated['rows']:
            key, value = item['key'], item['value']
            binding = value.get('binding') or {}
            owner = require_user_id(binding.get('owner'), context='persisted project dispatch discovery')
            project = normalize_project_path(binding.get('projectPath'))
            repository = repository_factory(owner, project)
            if repository.key != key:
                raise ValueError('Stored dispatch key differs from owner/project identity')
            from .segmented import FORMAT
            if value.get('format') != FORMAT:
                repository._check_record(value)
            try:
                if value.get('format') == FORMAT:
                    # A failed scope remains retryable without preventing the
                    # existing startup pass from recovering other projects.
                    from .segmented import SegmentedDispatch
                    SegmentedDispatch(repository).ensure_ready()
                recovery(owner, project, repository=repository)
                scopes += 1
            except Exception as error:
                logger.warning('[ProjectDispatch] boot recovery retained scope owner=%s project=%s',
                               owner, project, exc_info=True)
                from lib.router.watchdog.signals import report_recovery_failure
                report_recovery_failure(owner, project, error, episode=episode)
    return scopes

"""Evidence for goals mapped to a Coordinator request (pure-Rust projection)."""
from __future__ import annotations

from collections.abc import Callable, Iterable, Mapping

from lib.billing import _rust_bridge
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)
_LIST_PAGE = 1000


def _title(text: str) -> str:
    for line in (text or '').splitlines():
        line = ' '.join(line.split())
        if line:
            return line[:200]
    return 'Worker'


def worker_evidence(rows: Iterable[Mapping], *, busy: Iterable[str] = ()) -> list[dict]:
    """Workers of one request in admission order with their evidence state and reason."""
    return _rust_bridge.call(
        'myday_evidence_worker_evidence',
        {'rows': [dict(r) for r in rows], 'busy': list(busy)},
        sanitize=True,
    )


def _request_cohort(owner: int, project_path: str, source_attempt_id: str) -> dict:
    from lib.project_dispatch.repository import ProjectDispatchRepository
    return ProjectDispatchRepository(owner, project_path).request_rows(source_attempt_id)


def _dispatch_rows(owner: int, link: Mapping) -> tuple[list[dict], bool]:
    cohort = _request_cohort(owner, link['projectPath'], link['sourceAttemptId'])
    rows = [row for row in cohort['rows'] if row['request'].get('coordinatorId') == link['coordinatorId']]
    return rows, cohort['settled']


def resolve_request(owner: int, project_path: str, source_attempt_id: str) -> dict:
    """Link fields of the owner's request whose Workers share ``source_attempt_id``."""
    cohort = _request_cohort(owner, project_path, source_attempt_id)
    res = _rust_bridge.call(
        'myday_evidence_resolve_request',
        {'rows': cohort['rows'], 'project_path': project_path, 'source_attempt_id': source_attempt_id},
        sanitize=True,
    )
    link = res['link']
    if res['needs_request_text']:
        try:
            link['label'] = _title(_request_text(owner, link['coordinatorId'], link['requestTurnId']))
        except (StorageError, ValueError, LookupError) as error:
            logger.debug('[MyDayGoals] request text unavailable: %s', error)
    return link


def _live_conversations(owner: int) -> frozenset[str]:
    from lib.tasks_pkg.manager import list_running_tasks
    return frozenset(entry['convId'] for entry in list_running_tasks(user_id=owner) if entry.get('convId'))


def _unavailable(error: Exception) -> str:
    code = getattr(error, 'code', None) or type(error).__name__
    return f'{code}: {error}'[:300]


def request_evidence(owner: int, link: Mapping, *,
                     read_rows: Callable[[int, Mapping], tuple[list, bool]] | None = None,
                     busy: Callable[[int], Iterable[str]] | None = None) -> dict:
    """``{available, settled, workers, reason}`` of one linked request; never raises for storage gaps."""
    from lib.project_dispatch.repository import ProjectDispatchError
    try:
        rows, settled = (read_rows or _dispatch_rows)(owner, link)
    except (StorageError, ProjectDispatchError, ValueError, PermissionError) as error:
        logger.warning('[MyDayGoals] request evidence unavailable owner=%s source=%s: %s',
                       owner, link.get('sourceAttemptId'), error)
        return {'available': False, 'settled': False, 'workers': [], 'reason': _unavailable(error)}
    try:
        running = set((busy or _live_conversations)(owner))
    except Exception as error:
        logger.debug('[MyDayGoals] live task projection skipped: %s', error)
        running = set()
    return {'available': True, 'settled': bool(settled), 'workers': worker_evidence(rows, busy=running),
            'reason': None}


def _bound_projects(owner: int) -> list[tuple[str, str]]:
    """``(projectPath, coordinatorId)`` of the owner's available project Coordinators."""
    from lib.conversations.project_coordination import NAMESPACE, ProjectCoordinationRepository
    from lib.router.home import is_router_home
    from lib.router.watchdog.binding import is_watchdog_location
    from lib.storage import get_storage_client
    bindings = ProjectCoordinationRepository(owner)
    prefix, after, projects = f'{bindings.user_id}:', '', []
    while True:
        rows = get_storage_client().query('record.list', {
            'namespace': NAMESPACE, 'prefix': prefix, 'after_key': after, 'limit': _LIST_PAGE})
        checked = _rust_bridge.call('myday_evidence_validate_coord_page', {
            'rows': rows, 'prefix': prefix, 'after': after,
            'user_id': bindings.user_id, 'limit': _LIST_PAGE,
        }, sanitize=True)
        after = checked['next_after']
        for project in checked['projects']:
            if is_router_home(bindings.user_id, project) or is_watchdog_location(bindings.user_id, project):
                continue
            binding = bindings.read(project)
            if binding['availability'] == 'available':
                projects.append((project, binding['conversationId']))
        if checked['done']:
            return projects


def _newest_rows(owner: int, project: str) -> list[dict]:
    from lib.project_dispatch.repository import ProjectDispatchRepository
    return ProjectDispatchRepository(owner, project).history_page(None)['rows']


def _request_text(owner: int, coordinator_id: str, turn_id: str) -> str:
    from lib.router.instructions import authored_text
    from lib.turn_lifecycle import get_turn
    return authored_text(get_turn(coordinator_id, turn_id, user_id=owner))


def linkable_requests(owner: int, *, projects: Callable[[int], list] | None = None,
                      newest_rows: Callable[[int, str], list] | None = None,
                      request_text: Callable[[int, str, str], str] | None = None) -> list[dict]:
    """Requests with Workers on each bound project's newest history page, newest first."""
    from lib.project_dispatch.repository import ProjectDispatchError
    requests = []
    for project, coordinator_id in (projects or _bound_projects)(owner):
        try:
            rows = (newest_rows or _newest_rows)(owner, project)
        except (StorageError, ProjectDispatchError, ValueError, PermissionError) as error:
            logger.warning('[MyDayGoals] project history unavailable owner=%s project=%s: %s',
                           owner, project, error)
            continue
        groups = _rust_bridge.call('myday_evidence_group_linkable', {
            'rows': rows, 'project_path': project, 'coordinator_id': coordinator_id,
        }, sanitize=True)
        for group in groups:
            steered = group.pop('steered', False)
            if not steered:
                try:
                    group['label'] = _title(
                        (request_text or _request_text)(owner, coordinator_id, group['requestTurnId'])
                    )
                except (StorageError, ValueError, LookupError) as error:
                    logger.debug('[MyDayGoals] request text unavailable: %s', error)
            requests.append(group)
    return sorted(requests, key=lambda item: -item['createdAt'])


__all__ = ['linkable_requests', 'request_evidence', 'resolve_request', 'worker_evidence']

"""get_router_projects and list_project_leads: the owner's leads at a glance (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import os
import time

from lib.channels._rust_bridge import call as _rust
from lib.log import get_logger
from lib.storage.errors import StorageError

from .contract import validate
from .project_execution_health import execution_health, execution_health_wire

logger = get_logger(__name__)


def _activity(owner: int, project: str, binding: dict) -> dict:
    from lib.project_dispatch.continuation import TERMINAL, worker_summaries
    from lib.project_dispatch.repository import ProjectDispatchRepository
    repository = ProjectDispatchRepository(owner, project)
    page = repository.history_page(None)
    rows = [row for row in page['rows']
            if row['request']['coordinatorId'] == binding['conversationId']
            and row['grant'].get('bindingRevision') == binding['revision']
            and row['request'].get('profile', {}).get('mode') != 'coordinator']
    active = [row for row, summary in zip(rows, worker_summaries(repository, rows))
              if summary['status'] not in TERMINAL and summary['status'] != 'cancelled']
    return {'active_workers': len(active),
            'active_requests': len({row['request']['authorizationSource']['turnId'] for row in active}),
            'workers_coverage': 'complete' if page.get('olderCursor') is None else 'newest_page'}


def _last_report(owner: int, project: str) -> dict | None:
    from lib.conversations.coordinator_reports import CoordinatorReports
    state = CoordinatorReports(owner, project).read()
    latest = state.get('latest')
    if not latest:
        return None
    return {'turn_id': latest['turnId'], 'kind': latest['kind'], 'title': latest['title'],
            'created_at': latest['createdAt'], 'unread': state['unread']}


def binding_page(owner: int, cursor: str | None, client):
    from lib.conversations.project_coordination import NAMESPACE, ProjectCoordinationRepository
    from lib.project_dispatch.history import PAGE_ROWS
    bindings = ProjectCoordinationRepository(owner, client=client)
    prefix = f'{bindings.user_id}:'
    rows = client().query('record.list', {'namespace': NAMESPACE, 'prefix': prefix,
                                          'after_key': prefix + cursor if cursor else '',
                                          'limit': PAGE_ROWS + 1})
    if not isinstance(rows, list) or len(rows) > PAGE_ROWS + 1:
        raise StorageError('database_integrity', 'Invalid coordination binding page')
    paths = []
    for row in rows[:PAGE_ROWS]:
        key = row.get('key') if isinstance(row, Mapping) else None
        value = row.get('value') if isinstance(row, Mapping) else None
        if (not isinstance(key, str) or not key.startswith(prefix) or not isinstance(value, Mapping)
                or value.get('user_id') != bindings.user_id or not isinstance(value.get('projectPath'), str)):
            raise StorageError('database_integrity', 'Coordination binding page escaped its owner')
        paths.append(value['projectPath'])
    next_cursor = rows[PAGE_ROWS - 1]['key'][len(prefix):] if len(rows) > PAGE_ROWS else None
    return bindings, paths, next_cursor


def router_projects(owner: int, arguments: dict, *, client=None) -> dict:
    from lib.router.home import is_router_home
    from lib.router.watchdog.binding import is_watchdog_location
    arguments = validate(dict(arguments), 'getRouterProjects')
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client
    bindings, paths, next_cursor = binding_page(owner, arguments.get('after_id'), client)
    projects = []
    for project in paths:
        if is_router_home(bindings.user_id, project) or is_watchdog_location(bindings.user_id, project):
            continue
        binding = bindings.read(project)
        entry = {'project_path': project, 'coordinator_conversation_id': binding['conversationId'],
                 'binding_revision': binding['revision'], 'availability': binding['availability']}
        if binding['availability'] == 'available':
            entry['execution_health'] = execution_health(bindings.user_id, binding['conversationId'], client=client)
            try:
                entry.update(_activity(bindings.user_id, project, binding))
                entry['last_report'] = _last_report(bindings.user_id, project)
                entry.update(_proactive_view(bindings.user_id, project, binding, client=client))
            except (StorageError, ValueError, PermissionError) as error:
                entry['activity_error'] = str(error)
        projects.append(entry)
    return {'projects': projects, 'next_cursor': next_cursor}


def _board_summary(owner: int, project: str, bindings, client) -> str:
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    try:
        state = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings).read()
    except (StorageError, ValueError):
        logger.warning('[Router] unreadable task board project=%s', project, exc_info=True)
        return ''
    return state['board']['summary'] if state['board'] else ''


def project_leads(owner: int, caller: str, arguments: dict, *, client=None) -> dict:
    from jsonschema import Draft202012Validator
    from lib.conversations.project_messages import CONTRACT, NOT_A_LEAD_SENDER, lead_role
    from lib.router.binding import ROUTER_TITLE
    from lib.router.home import is_router_home, owner_resources
    from lib.router.watchdog.binding import is_watchdog_location
    error = next(Draft202012Validator(CONTRACT['$defs']['leadsRequest']).iter_errors(arguments), None)
    if error is not None:
        raise ValueError(f'Invalid list_project_leads arguments: {error.message}')
    if lead_role(owner, caller) is None:
        raise PermissionError(NOT_A_LEAD_SENDER)
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client
    bindings, paths, next_cursor = binding_page(owner, arguments.get('after_id'), client)
    leads = []
    for project in paths:
        if is_watchdog_location(bindings.user_id, project):
            continue
        binding = bindings.read(project)
        if binding['availability'] != 'available' or binding['conversationId'] == caller:
            continue
        home = is_router_home(bindings.user_id, project)
        leads.append({'conversation_id': binding['conversationId'],
                      'role': 'global_router' if home else 'project_router',
                      'name': ROUTER_TITLE if home else os.path.basename(project.rstrip('/')) or project,
                      'project_path': project,
                      'purpose': _board_summary(bindings.user_id, project, bindings, client)})
    page = {'leads': leads, 'next_cursor': next_cursor}
    if not arguments.get('after_id'):
        page['resources'] = owner_resources(bindings.user_id,
                                            content=bool(arguments.get('include_resources')))
    return page


def _proactive_view(owner: int, project: str, binding: dict, *, client=None) -> dict:
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.router.proactive.questions import open_questions
    row = CoordinatorTaskProgress(owner, project, client=client)._head()
    questions = open_questions(owner, coordinator_id=binding['conversationId'], client=client)
    return _rust('router.misc.projects.proactive_view', {
        'head': row['value'] if row is not None else None,
        'questions': questions,
        'now_ms': int(time.time() * 1000),
    })['view']


def router_projects_wire(page: dict) -> dict:
    wire = _rust('router.misc.projects.wire', {'page': page})
    for entry in wire['projects']:
        if 'executionHealth' in entry:
            entry['executionHealth'] = execution_health_wire(entry['executionHealth'])
    return wire


__all__ = ['binding_page', 'project_leads', 'router_projects', 'router_projects_wire']

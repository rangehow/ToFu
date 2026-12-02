"""Digest: a deterministic daily summary for the owner, zero model requests (Rust cutover)."""
from __future__ import annotations

from datetime import datetime

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger

from .digest_messages import (
    LANGUAGE_UNAVAILABLE, UiLanguageUnavailable, error_titles, messages,
    normalize_language, resolve_ui_language,
)

logger = get_logger(__name__)

try:
    import tofu_scheduler as _native
except ImportError:  # source checkout / pure install: Rust CLI bridge below.
    _native = None


def _project_name(path) -> str:
    if _native is not None:
        return _native.digest_project_name(path)
    return str(_rust('router.digest.project_name', {'path': path})['name'])


def _stamp(milliseconds) -> str:
    if _native is not None:
        return _native.digest_stamp(milliseconds)
    return str(_rust('router.digest.stamp', {'milliseconds': milliseconds})['stamp'])


def _window_since(value) -> str:
    return str(_rust('router.digest.window_since', {'value': value})['window'])


def _fault_section(signals, copy, titles):
    """Open faults grouped by error kind, naming every affected role and conversation."""
    return _rust('router.digest.fault_section', {
        'signals': list(signals),
        'copy': dict(copy),
        'titles': dict(titles),
    })['section']


def assemble_digest(owner, *, client=None, now=None, task=None, language=None):
    """Build the digest text from durable records. Returns (text, counts) or (None, {})."""
    owner = require_user_id(owner, context='digest')
    from lib.router.proactive.questions import open_questions
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.router.projects import router_projects

    now = now or datetime.now()
    now_ms = int(now.timestamp() * 1000)
    language = normalize_language(language or resolve_ui_language(owner, client=client))
    projects = {'projects': []}

    questions = open_questions(owner, client=client)

    overdue = []
    try:
        projects = router_projects(owner, {}, client=client)
        for entry in projects.get('projects', []):
            if entry.get('availability') != 'available':
                continue
            progress = CoordinatorTaskProgress(owner, entry['project_path'], client=client)
            row = progress._head()
            if row is None:
                continue
            head = row['value']
            for receipt in head.get('commitments', []):
                if receipt['state'] == 'open' and receipt['dueAt'] < now_ms and 'wake' in receipt:
                    overdue.append({'title': receipt['title'], 'project': entry['project_path'],
                                    'dueAt': receipt['dueAt'], 'slips': receipt.get('slips', 0)})
    except Exception:
        logger.warning('[Digest] commitment scan failed', exc_info=True)

    faults, titles = [], {}
    try:
        from lib.router.watchdog.signals import FaultSignals
        from lib.router.watchdog.binding import router_watchdog
        watchdog = router_watchdog(owner, create=False, client=client)
        if watchdog['availability'] == 'available':
            faults = list(FaultSignals(owner, client=client).iter_open())
            if faults:
                titles = error_titles(language)
    except Exception:
        logger.debug('[Digest] fault scan unavailable', exc_info=True)

    proj_list = projects.get('projects', [])
    deliveries = []
    try:
        deliveries = (_native.digest_select_deliveries(proj_list) if _native is not None
                      else _rust('router.digest.select_deliveries', {'projects': proj_list})['deliveries'])
    except Exception as error:
        logger.debug('[Digest] verified-delivery scan unavailable: %s', error)

    silent = []
    try:
        silent = (_native.digest_select_silent(proj_list) if _native is not None
                  else _rust('router.digest.select_silent', {'projects': proj_list})['silent'])
    except Exception as error:
        logger.debug('[Digest] active-but-silent scan unavailable: %s', error)

    portfolio_section, portfolio_counts = None, {}
    try:
        from lib.router.portfolio.view import portfolio_digest
        previous_run = (task or {}).get('last_run')
        portfolio_section, portfolio_counts = portfolio_digest(
            owner, client=client, since=previous_run, language=language)
    except Exception:
        logger.debug('[Digest] portfolio section unavailable', exc_info=True)

    rendered = _rust('router.digest.render', {
        'language': language,
        'now_ms': now_ms,
        'stamp': now.strftime('%Y-%m-%d %H:%M'),
        'date': now.strftime('%Y-%m-%d'),
        'previous_run': (task or {}).get('last_run'),
        'questions': questions,
        'overdue': overdue,
        'faults': faults,
        'error_titles': titles,
        'deliveries': deliveries,
        'silent': silent,
        'portfolio_section': portfolio_section,
        'portfolio_counts': portfolio_counts,
    })
    return rendered['text'], rendered['counts']


def _push_command_chats(owner, client):
    """Every enabled channel's command chat: enabling an account chooses a push channel."""
    from lib.channels.model import CHANNEL_TRAITS
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner) if client is None else ChannelStore(owner, client=client)
    chats = []
    for channel, traits in CHANNEL_TRAITS.items():
        if not traits.get('commandChat'):
            continue
        account = store.account(channel) or {}
        if account.get('enabled') and account.get('identity') and account.get('commandChat'):
            chats.append((channel, str(traits.get('label') or channel), str(account['commandChat'])))
    return chats


def _digest_dependencies(task, *, client, now):
    def owner():
        return require_user_id(task.get('user_id'), context='digest')

    def assemble(owner_id):
        return assemble_digest(owner_id, client=client, now=now, task=task)

    def day():
        return (now or datetime.now()).strftime('%Y-%m-%d')

    stores = {}

    def channel_store(owner_id):
        if client is None:
            return None
        if owner_id not in stores:
            from lib.channels.store import ChannelStore
            stores[owner_id] = ChannelStore(owner_id, client=client)
        return stores[owner_id]

    def enqueue(owner_id, command_chat, text, key, origin, authority):
        from lib.channels.outbox import enqueue as _enqueue
        return _enqueue(owner_id, command_chat, text,
                        idempotency_key=key, origin=origin,
                        authority=authority, store=channel_store(owner_id),
                        require_command_chat=True)

    def outbox_state(item):
        from lib.channels.model import OutboxItem
        state = dict.get(item.__dict__, 'state') if type(item) is OutboxItem else None
        return state if type(state) is str else None

    def enqueue_error_detail(error):
        from lib.channels.model import ChannelError
        code = dict.get(error.__dict__, 'code') if type(error) is ChannelError else None
        return ('idempotency_conflict'
                if type(code) is str and code == 'idempotency_conflict'
                else 'error')

    def global_router(owner_id):
        from lib.router.binding import global_router as _gr
        return _gr(owner_id, create=False, client=client)

    def router_home(owner_id):
        from lib.router.home import router_home_path
        return router_home_path(owner_id)

    def publish(scope, payload):
        from lib.conversations.coordinator_reports import CoordinatorReports
        return CoordinatorReports(owner(), scope['projectPath'], client=client).publish(scope, payload)

    return {
        'owner': owner,
        'assemble': assemble,
        'day': day,
        'command_chats': lambda owner_id: _push_command_chats(owner_id, client),
        'enqueue': enqueue,
        'outbox_state': outbox_state,
        'enqueue_error_detail': enqueue_error_detail,
        'log_enqueue_failure': lambda ch, exc_info: logger.warning(
            '[Digest] outbox enqueue failed channel=%s', ch, exc_info=exc_info),
        'global_router': global_router,
        'router_home': router_home,
        'publish': publish,
        'title_for_language': lambda language: messages(language)['title'],
    }


def run_digest(task, *, client=None, now=None):
    """Scheduler handler for the daily digest. Returns (ok, result)."""
    try:
        if _native is not None and isinstance(task, dict):
            return _native.run_digest_task(
                task, _digest_dependencies(task, client=client, now=now))
        return _python_run_digest(task, client=client, now=now)
    except UiLanguageUnavailable as error:
        owner = require_user_id(task.get('user_id'), context='digest')
        logger.warning('[Digest] skipped owner=%s: UI language unavailable code=%s',
                       owner, error.code)
        return True, (f'Digest skipped: {LANGUAGE_UNAVAILABLE} ({error.code}); '
                      'no digest was sent.')


def _python_run_digest(task, *, client=None, now=None):
    """Scheduler handler for the daily digest. Returns (ok, result)."""
    owner = require_user_id(task.get('user_id'), context='digest')
    text, counts = assemble_digest(owner, client=client, now=now, task=task)
    if text is None:
        return True, 'Nothing to digest; skipped.'
    day = (now or datetime.now()).strftime('%Y-%m-%d')
    from lib.channels.outbox import enqueue
    from lib.channels.model import ChannelError, OutboxItem
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner, client=client) if client is not None else None
    entries = []
    for channel, label, command_chat in _push_command_chats(owner, client):
        try:
            item = enqueue(owner, command_chat, text,
                           idempotency_key=f'digest:{owner}:{day}:{channel}',
                           origin={'initiator': 'system', 'kind': 'digest'},
                           authority='owner', store=store,
                           require_command_chat=True)
        except Exception as error:
            logger.warning('[Digest] outbox enqueue failed channel=%s', channel, exc_info=True)
            code = dict.get(error.__dict__, 'code') if type(error) is ChannelError else None
            detail = 'idempotency_conflict' if type(code) is str and code == 'idempotency_conflict' else 'error'
            entries.append({'label': label, 'ok': False, 'error_detail': detail})
            continue
        state = dict.get(item.__dict__, 'state') if type(item) is OutboxItem else None
        entries.append({'label': label, 'ok': True, 'state': state if type(state) is str else None})
    summary = _rust('router.digest.format_outbox_results', {'entries': entries})
    if summary['returned']:
        return True, (f"{summary['prefix']}Digest outbox results: {summary['details']}; "
                      f'these states do not prove recipient delivery: {counts}')
    reason = summary['reason']
    from lib.router.binding import global_router
    from lib.conversations.coordinator_reports import CoordinatorReports
    from lib.router.home import router_home_path
    router = global_router(owner, create=False, client=client)
    if router['availability'] != 'available':
        return False, f'{reason}; in-app fallback unavailable (Global Router unavailable).'
    home = router_home_path(owner)
    reports = CoordinatorReports(owner, home, client=client)
    scope = {'owner': owner, 'projectPath': home,
             'coordinatorId': router['conversationId'], 'bindingRevision': router['revision']}
    reports.publish(scope, {'kind': 'progress',
                            'title': f'{messages(counts.get("language"))["title"]} {day}',
                            'message': text, 'idempotency_key': f'digest:{owner}:{day}'})
    return True, f'{reason}; in-app report publish returned: {counts}'


__all__ = ['assemble_digest', 'run_digest']

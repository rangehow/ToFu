"""Digest: a deterministic daily summary for the owner, zero model requests.

Owner: docs/ROUTER.md R10 reporting rules. At the owner's digest time (default
21:00), assemble from durable records: open decisions (blocking first, then
oldest), overdue commitments, open faults, verified deliveries since the last
digest, projects active but silent, and daily figures. Skipped when empty.
Attempts to enqueue to enabled command chats (大象, 微信, …); if no enqueue
returns, attempts an in-app report Turn in the Global Router conversation.

Every section names concrete subjects (count, project, conversation, first-seen
or due time) and uses the owner's UI language for its own copy; the internal
producer key and error-kind enum never reach the owner.

Entry points: assemble_digest, run_digest.
Dependencies: router.proactive.questions, conversations.coordinator_progress,
router.watchdog.signals, channels.store, channels.outbox,
conversations.coordinator_reports, router.proactive.digest_messages.
"""
from __future__ import annotations

from datetime import datetime

from lib.identity import require_user_id
from lib.log import get_logger

from .digest_messages import (
    LANGUAGE_UNAVAILABLE, UiLanguageUnavailable, error_titles, messages,
    normalize_language, resolve_ui_language,
)

logger = get_logger(__name__)

try:
    import tofu_scheduler as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None


def _project_name(path) -> str:
    if _native is not None:
        return _native.digest_project_name(path)
    return _python_project_name(path)


def _python_project_name(path) -> str:
    return str(path or '').rstrip('/').rsplit('/', 1)[-1]


def _stamp(milliseconds) -> str:
    if _native is not None:
        return _native.digest_stamp(milliseconds)
    return _python_stamp(milliseconds)


def _python_stamp(milliseconds) -> str:
    if not milliseconds:
        return '—'
    try:
        return datetime.fromtimestamp(int(milliseconds) / 1000).strftime('%m-%d %H:%M')
    except (TypeError, ValueError, OSError):
        return '—'


def _window_since(value) -> str:
    try:
        return datetime.fromisoformat(str(value)).strftime('%Y-%m-%d %H:%M')
    except (TypeError, ValueError):
        return str(value)


def _fault_section(signals, copy, titles):
    """Open faults grouped by error kind, naming every affected role and conversation."""
    groups = {}
    for signal in signals:
        error = signal.get('error') or {}
        kind = str(error.get('kind') or '')
        subject = signal.get('subject') or {}
        conversation = str(subject.get('conversationId') or '')
        role = str(subject.get('role') or '')
        project = str(subject.get('projectPath') or '')
        created = int(signal.get('createdAt') or 0)
        group = groups.setdefault(
            kind, {'count': 0, 'subjects': {}, 'first': created, 'projects': set()})
        group['count'] += 1
        identity = (conversation, role)
        group['subjects'][identity] = group['subjects'].get(identity, 0) + 1
        if created and (not group['first'] or created < group['first']):
            group['first'] = created
        # The Router's and Watchdog's own homes are not projects.
        if project and role not in ('global_router', 'watchdog'):
            group['projects'].add(_project_name(project))
    if not groups:
        return None
    lines = [copy['faults_title'].format(count=len(signals))]
    for kind, group in sorted(groups.items(),
                              key=lambda item: (-item[1]['count'], item[0])):
        title = titles.get(f'err.k.{kind}.title') or copy['unknown_fault'].format(kind=kind)
        lines.append(copy['fault_group'].format(title=title, count=group['count']))
        subjects = []
        for (conversation, role), count in sorted(
                group['subjects'].items(), key=lambda item: (-item[1], item[0])):
            label = copy.get('role_' + role, copy['role_task']) if role else copy['role_task']
            subjects.append(copy['fault_conversation'].format(
                conversation=conversation or copy['unknown_subject'],
                role=label, count=count))
        lines.append(copy['fault_subjects'].format(
            subjects=copy['list_separator'].join(subjects),
            first=_stamp(group['first'])))
        if group['projects']:
            lines.append(copy['fault_projects'].format(
                projects=copy['list_separator'].join(sorted(group['projects']))))
    return '\n'.join(lines)


def assemble_digest(owner, *, client=None, now=None, task=None, language=None):
    """Build the digest text from durable records. Returns (text, counts) or (None, {})."""
    owner = require_user_id(owner, context='digest')
    from lib.router.proactive.questions import open_questions
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.router.projects import router_projects

    now = now or datetime.now()
    now_ms = int(now.timestamp() * 1000)
    language = normalize_language(language or resolve_ui_language(owner, client=client))
    copy = messages(language)
    sections = []
    projects = {'projects': []}

    # 1. Open decisions (blocking first, then oldest).
    questions = open_questions(owner, client=client)
    if questions:
        blocking = [q for q in questions if q.get('blocking')]
        nonblocking = [q for q in questions if not q.get('blocking')]
        ordered = blocking + nonblocking
        lines = [copy['questions_title'].format(count=len(questions))]
        for q in ordered:
            age_h = int((now_ms - int(q.get('createdAt') or 0)) / 3_600_000)
            age = (copy['age_hours'].format(count=max(age_h, 0)) if age_h < 48
                   else copy['age_days'].format(count=age_h // 24))
            marker = '⏸ ' if q.get('blocking') else ''
            lines.append(copy['question_line'].format(
                marker=marker, question=q.get('question') or '', age=age))
            if q.get('coordinatorId'):
                lines.append(copy['question_source'].format(
                    conversation=q['coordinatorId']))
            if q.get('default'):
                lines.append(copy['question_default'].format(default=q['default']))
        sections.append('\n'.join(lines))

    # 2. Overdue commitments.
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
                if receipt['state'] != 'open':
                    continue
                if receipt['dueAt'] < now_ms and 'wake' in receipt:
                    overdue.append({'title': receipt['title'], 'project': entry['project_path'],
                                    'dueAt': receipt['dueAt'], 'slips': receipt.get('slips', 0)})
    except Exception:
        logger.warning('[Digest] commitment scan failed', exc_info=True)
    if overdue:
        lines = [copy['overdue_title'].format(count=len(overdue))]
        for item in overdue:
            project = (copy['project_suffix'].format(project=_project_name(item['project']))
                       if item['project'] else '')
            slips = (copy['commitment_slips'].format(count=item['slips'])
                     if item['slips'] else '')
            lines.append(copy['commitment_line'].format(
                title=item['title'], project=project,
                due=_stamp(item['dueAt']), slips=slips))
        sections.append('\n'.join(lines))

    # 3. Open faults (Watchdog signals), across every open-signal page.
    faults = []
    try:
        from lib.router.watchdog.signals import FaultSignals
        from lib.router.watchdog.binding import router_watchdog
        watchdog = router_watchdog(owner, create=False, client=client)
        if watchdog['availability'] == 'available':
            faults = list(FaultSignals(owner, client=client).iter_open())
            if faults:
                sections.append(_fault_section(
                    faults, copy, error_titles(language)))
    except Exception:
        logger.debug('[Digest] fault scan unavailable', exc_info=True)

    # 4. Verified deliveries since the last digest.
    deliveries = []
    try:
        if _native is not None:
            deliveries = _native.digest_select_deliveries(
                projects.get('projects', []))
        else:
            for entry in projects.get('projects', []):
                last_report = entry.get('last_report')
                if last_report and last_report.get('kind') == 'delivery' and last_report.get('unread'):
                    deliveries.append({'title': last_report['title'], 'project': entry['project_path']})
    except Exception as error:
        logger.debug('[Digest] verified-delivery scan unavailable: %s', error)
    if deliveries:
        lines = [copy['deliveries_title'].format(count=len(deliveries))]
        for item in deliveries:
            project = (copy['project_suffix'].format(project=_project_name(item['project']))
                       if item['project'] else '')
            lines.append(copy['delivery_line'].format(title=item['title'], project=project))
        sections.append('\n'.join(lines))

    # 5. Projects active but silent (no report in the last 24h).
    silent = []
    try:
        if _native is not None:
            silent = _native.digest_select_silent(
                projects.get('projects', []))
        else:
            for entry in projects.get('projects', []):
                if entry.get('active_workers', 0) > 0 and not entry.get('last_report'):
                    silent.append(_project_name(entry['project_path']))
    except Exception as error:
        logger.debug('[Digest] active-but-silent scan unavailable: %s', error)
    if silent:
        sections.append(copy['silent_title'].format(
            projects=copy['list_separator'].join(silent)))

    # 6. Portfolio value: approvals only the owner can give, starts with their
    # promised outcomes, and measured (or negative) results since the last digest.
    try:
        from lib.router.portfolio.view import portfolio_digest
        previous_run = (task or {}).get('last_run')
        section, portfolio_counts = portfolio_digest(
            owner, client=client, since=previous_run, language=language)
        if section:
            sections.append(section)
    except Exception:
        logger.debug('[Digest] portfolio section unavailable', exc_info=True)
        portfolio_counts = {}

    if not sections:
        return None, {}
    stamp = now.strftime('%Y-%m-%d %H:%M')
    previous = (task or {}).get('last_run')
    window = (copy['window_since'].format(since=_window_since(previous), now=stamp)
              if previous else copy['window_day'].format(date=now.strftime('%Y-%m-%d')))
    text = f'📋 {copy["title"]} — {stamp}\n{window}\n\n' + '\n\n'.join(sections)
    counts = {'questions': len(questions), 'overdue': len(overdue), 'faults': len(faults),
              'deliveries': len(deliveries), 'silent_projects': len(silent),
              'language': language,
              **{f'portfolio_{key}': value for key, value in portfolio_counts.items()}}
    return text, counts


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
        # Admission uses the same owner-scoped store configuration as the target
        # lookup, so an injected authority is never split across two stores.
        if client is None:
            return None
        if owner_id not in stores:
            from lib.channels.store import ChannelStore
            stores[owner_id] = ChannelStore(owner_id, client=client)
        return stores[owner_id]

    def command_chats(owner_id):
        return _push_command_chats(owner_id, client)

    def enqueue(owner_id, command_chat, text, key, origin, authority):
        from lib.channels.outbox import enqueue
        return enqueue(owner_id, command_chat, text,
                       idempotency_key=key, origin=origin,
                       authority=authority, store=channel_store(owner_id),
                       require_command_chat=True)

    def outbox_state(item):
        from lib.channels.model import OutboxItem
        state = (dict.get(item.__dict__, 'state')
                 if type(item) is OutboxItem else None)
        return state if type(state) is str else None

    def enqueue_error_detail(error):
        from lib.channels.model import ChannelError
        code = (dict.get(error.__dict__, 'code')
                if type(error) is ChannelError else None)
        return ('idempotency_conflict'
                if type(code) is str and code == 'idempotency_conflict'
                else 'error')

    def log_enqueue_failure(channel, exc_info):
        logger.warning('[Digest] outbox enqueue failed channel=%s',
                       channel, exc_info=exc_info)

    def global_router(owner_id):
        from lib.router.binding import global_router
        return global_router(owner_id, create=False, client=client)

    def router_home(owner_id):
        from lib.router.home import router_home_path
        return router_home_path(owner_id)

    def publish(scope, payload):
        from lib.conversations.coordinator_reports import CoordinatorReports
        reports = CoordinatorReports(owner(), scope['projectPath'], client=client)
        return reports.publish(scope, payload)

    def title_for_language(language):
        return messages(language)['title']

    return {
        'owner': owner,
        'assemble': assemble,
        'day': day,
        'command_chats': command_chats,
        'enqueue': enqueue,
        'outbox_state': outbox_state,
        'enqueue_error_detail': enqueue_error_detail,
        'log_enqueue_failure': log_enqueue_failure,
        'global_router': global_router,
        'router_home': router_home,
        'publish': publish,
        'title_for_language': title_for_language,
    }


def run_digest(task, *, client=None, now=None):
    """Scheduler handler for the daily digest. Returns (ok, result)."""
    try:
        if _native is not None and isinstance(task, dict):
            return _native.run_digest_task(
                task, _digest_dependencies(task, client=client, now=now))
        return _python_run_digest(task, client=client, now=now)
    except UiLanguageUnavailable as error:
        # The stored language is unknown, so sending any copy would fabricate
        # the owner's choice. Skip this run before any channel or fallback
        # work and leave the reason in the durable scheduler result.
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
    # The outbox call and fallback condition are unchanged: a returned item
    # prevents fallback, even when its durable state reports failure.
    day = (now or datetime.now()).strftime('%Y-%m-%d')
    from lib.channels.outbox import enqueue
    from lib.channels.model import ChannelError, OutboxItem
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner, client=client) if client is not None else None
    returned, failed, observed = [], [], []
    for channel, label, command_chat in _push_command_chats(owner, client):
        try:
            item = enqueue(owner, command_chat, text,
                           idempotency_key=f'digest:{owner}:{day}:{channel}',
                           origin={'initiator': 'system', 'kind': 'digest'},
                           authority='owner', store=store,
                           require_command_chat=True)
        except Exception as error:
            logger.warning('[Digest] outbox enqueue failed channel=%s', channel, exc_info=True)
            # Only inspect the known exception's plain data; do not execute
            # arbitrary properties on a caller-supplied exception or result.
            code = dict.get(error.__dict__, 'code') if type(error) is ChannelError else None
            detail = 'idempotency_conflict' if type(code) is str and code == 'idempotency_conflict' else 'error'
            observed.append(f'{label}=enqueue failed ({detail}; commit/delivery unknown)')
            failed.append(label)
            continue
        returned.append(label)
        state = dict.get(item.__dict__, 'state') if type(item) is OutboxItem else None
        if type(state) is not str:
            state = None
        if state == 'sent':
            display = 'marked sent'
        elif state in ('draft', 'queued', 'sending', 'unknown', 'failed', 'discarded'):
            display = state
        else:
            display = 'status unavailable'
        observed.append(f'{label}={display}')
        if state in ('failed', 'discarded'):
            failed.append(label)
    details = ', '.join(observed)
    if returned:
        prefix = 'FAILED: ' if failed else ''
        return True, (f'{prefix}Digest outbox results: {details}; '
                      f'these states do not prove recipient delivery: {counts}')
    reason = (f'FAILED: Digest enqueue results: {details}' if failed
              else 'No available command chat')
    # In-app fallback: a report Turn in the Global Router conversation.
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

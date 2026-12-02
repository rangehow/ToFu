"""Lead deliverables: a paged, read-time projection of what a lead conversation delivered.

Item derivation, projection scanning, summarization, query validation,
finalization, and cursor pagination run single-path in Rust via
``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

import json
from pathlib import Path

from lib.conversations import _rust_bridge as _rb
from lib.conversations.lead_turn_facts import LeadTurnFacts
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)

_CONTRACT = json.loads((Path(__file__).resolve().parents[2]
                        / 'contracts/project_coordination_v1.schema.json').read_text())
_DEFS = _CONTRACT['$defs']
PAGE_SIZE = _DEFS['deliverablePage']['properties']['items']['maxItems']
_TITLE_MAX = _DEFS['deliverableItem']['properties']['title']['maxLength']
_SUMMARY_MAX = _DEFS['deliverableItem']['properties']['summary']['maxLength']
OTHER_TASKS = 'other'
DELIVERABLE_SOURCES = frozenset({'response_file', 'rich_response', 'longform-report'})
REPORT_TURN_PREFIX = 'coordinator_report.'
REPORT_KINDS = frozenset(_DEFS['deliverableItem']['properties']['reportKind']['enum'])


def _digest(item_id):
    return _rb.call('deliverables', {'action': 'item_digest', 'item_id': item_id})


def notify(owner, conversation_id, project_path):
    """Hint that ``conversation_id`` has a new deliverable; never raises to the producer."""
    if not project_path:
        return
    try:
        from lib.agent_core.push import push_event
        from lib.conversations.project_identity import normalize_project_path, project_channel_key
        push_event('project', project_channel_key(project_path),
                   {'projectKey': normalize_project_path(project_path), 'kind': 'lead_deliverable',
                    'conversationId': conversation_id}, user_id=owner)
    except Exception:
        logger.debug('lead deliverable push unavailable', exc_info=True)


def _source(conversation_id, turn):
    return _rb.invoke('deliverables', 'source_ref', conversation_id=conversation_id, turn=turn)


def report_kind(turn):
    """The report kind of a canonical report Turn, else ''."""
    return _rb.invoke('deliverables', 'report_kind', turn=turn, report_kinds=sorted(REPORT_KINDS))


def report_item(turn, *, project_path, files=(), tasks=()):
    """The item of one canonical report Turn (content is ``title\\n\\nmessage``)."""
    return _rb.invoke('deliverables', 'report_item',
        turn=turn, project_path=project_path or '', files=list(files), tasks=list(tasks),
        report_kinds=sorted(REPORT_KINDS), title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX),
    )


def report_receipts(projection):
    """``{report turnId: {'files': [reportFile], 'tasks': [deliverableTaskRef]}}``."""
    return _rb.invoke('deliverables', 'report_receipts', projection=projection)


def artifact_item(artifact, *, project_path='', source=None):
    """The item of one published artifact row, or None when its source is no deliverable."""
    return _rb.invoke('deliverables', 'artifact_item',
        artifact=artifact, project_path=project_path or '', source=source, title_max=int(_TITLE_MAX),
    )


def turn_facts(turn):
    """What the projection reads of one main-lane Turn (``lead_turn_facts`` keeps these per Turn)."""
    facts = {'turnId': turn['turnId'], 'ordinal': turn.get('ordinal'), 'revision': turn.get('projectionRevision')}
    if report_kind(turn):
        projection = turn.get('projection') or {}
        facts['report'] = {**{key: turn[key] for key in ('turnId', 'ordinal', 'kind', 'actor', 'createdAt')
                              if key in turn},
                           'projection': {key: projection[key] for key in ('content', 'translatedContent')
                                          if key in projection}}
        return facts
    from lib.router.relay import notice_references
    scanned = _rb.invoke('deliverables', 'scan_turn_projection', value=turn.get('projection'))
    facts['receipts'] = report_receipts(turn.get('projection'))
    facts['artifactIds'] = scanned['artifact_ids']
    facts['relays'] = [reference for text in scanned['texts'] for reference in notice_references(text)]
    return facts


TURN_FACTS = LeadTurnFacts(turn_facts)


def own_task_keys(item, project_path):
    """The keys of the tasks ``item`` names when they are of the lead's own project, else []."""
    return _rb.invoke('deliverables', 'own_task_keys', item=item, project_path=project_path or '')


def completion_item(task, *, project_path):
    """The automatic work report of one completed board task (a ``progressHistoryTask``)."""
    return _rb.invoke('deliverables', 'completion_item',
        task=task, project_path=project_path or '', title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX),
    )


def _summarize_items(items, board_tasks, project_path):
    res = _rb.invoke('deliverables', 'summarize_items',
        items=list(items), board_tasks=list(board_tasks), project_path=project_path or '',
    )
    return res['groups'], res['other_count']


class DeliverablesPage:
    """One owner's read of one lead conversation's deliverables, newest first."""

    def __init__(self, owner, conversation_id, *, owned=None, turns=None, artifacts=None, get_turn=None,
                 board_tasks=None, links=None):
        self.owner = require_user_id(owner, context='lead deliverables')
        if not isinstance(conversation_id, str) or not 0 < len(conversation_id) <= 256:
            raise ValueError('conversationId is required')
        self.conversation_id = conversation_id
        self.owned = owned
        self.turns = turns
        self.artifacts = artifacts
        self.get_turn = get_turn
        self.board_tasks = board_tasks
        self.links = links

    def _task_ports(self, project_path):
        if not project_path:
            return [], {}
        board_tasks, links = self.board_tasks, self.links
        if board_tasks is None:
            from lib.conversations.coordinator_task_history import CoordinatorTaskHistory

            def board_tasks(conversation_id):
                return CoordinatorTaskHistory(self.owner, project_path).tasks(conversation_id)
        if links is None:
            from lib.conversations.coordinator_report_links import report_links

            def links(conversation_id):
                return report_links(self.owner, project_path, conversation_id)
        return board_tasks(self.conversation_id), links(self.conversation_id)

    def _ports(self):
        owned, artifacts, get_turn = self.owned, self.artifacts, self.get_turn
        if owned is None:
            from lib.response_assets import owned_conversation as owned
        if self.turns is None:
            def facts_of(conversation_id):
                return TURN_FACTS.read(self.owner, conversation_id)
        else:
            def facts_of(conversation_id):
                return [turn_facts(turn) for turn in self.turns(conversation_id)]
        if artifacts is None:
            from lib.artifacts.core import list_artifacts as artifacts
        if get_turn is None:
            from lib.turn_lifecycle import get_turn as read_turn

            def get_turn(conversation_id, turn_id):
                return read_turn(conversation_id, turn_id, user_id=self.owner)
        return owned, facts_of, artifacts, get_turn

    def _relayed(self, references, get_turn, seen):
        for reference in references:
            if reference['turnId'] in seen:
                continue
            try:
                turn = get_turn(reference['coordinatorId'], reference['turnId'])
            except (LookupError, PermissionError):
                turn = None
            if (turn and report_kind(turn) and turn.get('kind') == REPORT_TURN_PREFIX + reference['kind']
                    and turn.get('conversationId') == reference['coordinatorId']):
                seen.add(reference['turnId'])
                yield report_item(turn, project_path=reference['projectPath'], files=reference['files'],
                                  tasks=reference['tasks'])

    def project(self, project_path=''):
        """Every deliverable of the conversation, newest first, and the lead's board tasks."""
        owned, facts_of, artifacts, get_turn = self._ports()
        owned(self.conversation_id, self.owner)
        items, turn_of_artifact, reports, receipts = [], {}, set(), {}
        for facts in facts_of(self.conversation_id):
            report = facts.get('report')
            if report is not None:
                reports.add(report['turnId'])
                items.append(report_item({**report, 'conversationId': self.conversation_id},
                                         project_path=project_path))
                continue
            for report_id, receipt in facts['receipts'].items():
                receipts.setdefault(report_id, receipt)
            for artifact_id in facts['artifactIds']:
                turn_of_artifact[artifact_id] = {'turnId': facts['turnId'], 'ordinal': facts.get('ordinal')}
            items.extend(self._relayed(facts['relays'], get_turn, reports))
        board_tasks, links = self._task_ports(project_path)
        artifact_rows = list(artifacts(self.conversation_id))
        finalized = _rb.invoke('deliverables', 'finalize_deliverables_projection',
            conversation_id=self.conversation_id, project_path=project_path or '', items=items,
            receipts=receipts, links=links, board_tasks=board_tasks, artifacts=artifact_rows,
            turn_of_artifact=turn_of_artifact, title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX),
        )
        return finalized, board_tasks

    def read(self, cursor=None, *, project_path='', task=None):
        """One page newest first; ``task`` filters to one task key or ``OTHER_TASKS``."""
        after = _rb.invoke('deliverables', 'validate_deliverables_query', task=task, cursor=cursor)
        items, board_tasks = self.project(project_path)
        return _rb.invoke('deliverables', 'paginate_deliverables',
            conversation_id=self.conversation_id, project_path=project_path or '', items=items,
            board_tasks=board_tasks, task_filter=task, after=after, page_size=int(PAGE_SIZE),
        )

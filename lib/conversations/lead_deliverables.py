"""Lead deliverables: a paged, read-time projection backed by Rust domain ops."""
from __future__ import annotations

import json
from pathlib import Path

from lib.conversations import _rust_bridge as _rb
from lib.conversations.lead_turn_facts import LeadTurnFacts
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)
_CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts/project_coordination_v1.schema.json').read_text())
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
    return _rb.invoke('deliverables', 'report_kind', turn=turn, report_kinds=sorted(REPORT_KINDS))


def report_item(turn, *, project_path, files=(), tasks=()):
    return _rb.invoke('deliverables', 'report_item', turn=turn, project_path=project_path or '',
        files=list(files), tasks=list(tasks), report_kinds=sorted(REPORT_KINDS),
        title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX))


def report_receipts(projection):
    return _rb.invoke('deliverables', 'report_receipts', projection=projection)


def artifact_item(artifact, *, project_path='', source=None):
    return _rb.invoke('deliverables', 'artifact_item', artifact=artifact, project_path=project_path or '',
                      source=source, title_max=int(_TITLE_MAX))


def turn_facts(turn):
    facts = {'turnId': turn['turnId'], 'ordinal': turn.get('ordinal'), 'revision': turn.get('projectionRevision')}
    if report_kind(turn):
        proj = turn.get('projection') or {}
        facts['report'] = {**{k: turn[k] for k in ('turnId', 'ordinal', 'kind', 'actor', 'createdAt') if k in turn},
                           'projection': {k: proj[k] for k in ('content', 'translatedContent') if k in proj}}
        return facts
    from lib.router.relay import notice_references
    scanned = _rb.invoke('deliverables', 'scan_turn_projection', value=turn.get('projection'))
    facts['receipts'] = report_receipts(turn.get('projection'))
    facts['artifactIds'] = scanned['artifact_ids']
    facts['relays'] = [ref for text in scanned['texts'] for ref in notice_references(text)]
    return facts


TURN_FACTS = LeadTurnFacts(turn_facts)


def own_task_keys(item, project_path):
    return _rb.invoke('deliverables', 'own_task_keys', item=item, project_path=project_path or '')


def completion_item(task, *, project_path):
    return _rb.invoke('deliverables', 'completion_item', task=task, project_path=project_path or '',
                      title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX))


def _summarize_items(items, board_tasks, project_path):
    res = _rb.invoke('deliverables', 'summarize_items', items=list(items), board_tasks=list(board_tasks),
                     project_path=project_path or '')
    return res['groups'], res['other_count']


class DeliverablesPage:
    def __init__(self, owner, conversation_id, *, owned=None, turns=None, artifacts=None, get_turn=None,
                 board_tasks=None, links=None):
        self.owner = require_user_id(owner, context='lead deliverables')
        if not isinstance(conversation_id, str) or not 0 < len(conversation_id) <= 256:
            raise ValueError('conversationId is required')
        self.conversation_id = conversation_id
        self.owned, self.turns, self.artifacts, self.get_turn = owned, turns, artifacts, get_turn
        self.board_tasks, self.links = board_tasks, links

    def _task_ports(self, project_path):
        if not project_path:
            return [], {}
        bt, lnk = self.board_tasks, self.links
        if bt is None:
            from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
            bt = lambda cid: CoordinatorTaskHistory(self.owner, project_path).tasks(cid)
        if lnk is None:
            from lib.conversations.coordinator_report_links import report_links
            lnk = lambda cid: report_links(self.owner, project_path, cid)
        return bt(self.conversation_id), lnk(self.conversation_id)

    def _ports(self):
        owned, artifacts, get_turn = self.owned, self.artifacts, self.get_turn
        if owned is None:
            from lib.response_assets import owned_conversation as owned
        facts_of = ((lambda cid: TURN_FACTS.read(self.owner, cid)) if self.turns is None
                    else (lambda cid: [turn_facts(t) for t in self.turns(cid)]))
        if artifacts is None:
            from lib.artifacts.core import list_artifacts as artifacts
        if get_turn is None:
            from lib.turn_lifecycle import get_turn as read_turn
            get_turn = lambda cid, tid: read_turn(cid, tid, user_id=self.owner)
        return owned, facts_of, artifacts, get_turn

    def _relayed(self, references, get_turn, seen):
        for ref in references:
            if ref['turnId'] in seen:
                continue
            try:
                turn = get_turn(ref['coordinatorId'], ref['turnId'])
            except (LookupError, PermissionError):
                turn = None
            if turn and report_kind(turn) and turn.get('kind') == REPORT_TURN_PREFIX + ref['kind'] and turn.get('conversationId') == ref['coordinatorId']:
                seen.add(ref['turnId'])
                yield report_item(turn, project_path=ref['projectPath'], files=ref['files'], tasks=ref['tasks'])

    def project(self, project_path=''):
        owned, facts_of, artifacts, get_turn = self._ports()
        owned(self.conversation_id, self.owner)
        items, turn_of_art, reports, receipts = [], {}, set(), {}
        for f in facts_of(self.conversation_id):
            if (rep := f.get('report')) is not None:
                reports.add(rep['turnId'])
                items.append(report_item({**rep, 'conversationId': self.conversation_id}, project_path=project_path))
                continue
            for rid, rec in f['receipts'].items():
                receipts.setdefault(rid, rec)
            for aid in f['artifactIds']:
                turn_of_art[aid] = {'turnId': f['turnId'], 'ordinal': f.get('ordinal')}
            items.extend(self._relayed(f['relays'], get_turn, reports))
        board_tasks, links = self._task_ports(project_path)
        fin = _rb.invoke('deliverables', 'finalize_deliverables_projection',
            conversation_id=self.conversation_id, project_path=project_path or '', items=items,
            receipts=receipts, links=links, board_tasks=board_tasks, artifacts=list(artifacts(self.conversation_id)),
            turn_of_artifact=turn_of_art, title_max=int(_TITLE_MAX), summary_max=int(_SUMMARY_MAX))
        return fin, board_tasks

    def read(self, cursor=None, *, project_path='', task=None):
        after = _rb.invoke('deliverables', 'validate_deliverables_query', task=task, cursor=cursor)
        items, board_tasks = self.project(project_path)
        return _rb.invoke('deliverables', 'paginate_deliverables', conversation_id=self.conversation_id,
            project_path=project_path or '', items=items, board_tasks=board_tasks,
            task_filter=task, after=after, page_size=int(PAGE_SIZE))

"""Owner questions: a durable index of questions the owner has not answered (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import threading
import time
import uuid

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)

NAMESPACE = 'router.proactive.questions.v1'
LIST_PAGE_ROWS = 1000


def _key(owner, coordinator_id, guidance_id):
    return f'{owner}:{coordinator_id}:{guidance_id}'


def _client(client=None):
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client
    return client


def _rows(client, prefix):
    after = ''
    while True:
        page = client().query('record.list', {
            'namespace': NAMESPACE, 'prefix': prefix, 'after_key': after, 'limit': LIST_PAGE_ROWS})
        if not isinstance(page, list):
            return
        for row in page:
            if (isinstance(row, dict) and str(row.get('key', '')).startswith(prefix)
                    and isinstance(row.get('value'), dict)):
                yield row
        if len(page) < LIST_PAGE_ROWS:
            return
        after = page[-1]['key']


def _update(client, row, change):
    key = row['key']
    while True:
        updated = change(row['value'])
        if updated is None:
            return row
        digest = _rust('router.misc.questions.update_digest', {'value': updated})['digest16']
        try:
            stored = client(write=True).command('record.put', {
                'namespace': NAMESPACE, 'key': key, 'value': updated, 'expected_version': row['version'],
            }, f"owner-question:{key}:{row['version']}:{digest}")
        except StorageError as error:
            if error.code != 'database_conflict':
                raise
        else:
            version = stored.get('version') if isinstance(stored, dict) else None
            if type(version) is int:
                return {'key': key, 'value': updated, 'version': version}
        current = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if current is None:
            return None
        row = {'key': key, 'value': current['value'], 'version': current['version']}


def _recorded(client, row, change):
    try:
        return _update(client, row, change)
    except StorageError as error:
        logger.warning('[OwnerQuestions] index write failed for %s: %s', row['key'], error)
        return None


def _metadata(conversation_id, turn_id, *, user_id):
    from lib.turn_lifecycle import LifecycleNotFound, get_turn
    try:
        return get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False)
    except LifecycleNotFound:
        return None


def _reads(turn_get, lane_turns, turn_meta):
    if turn_get is None:
        from lib.turn_lifecycle import get_turn as turn_get
    if lane_turns is None:
        from lib.turn_lifecycle import lane_turns_newest_first as lane_turns
    return turn_get, lane_turns, turn_meta or _metadata


def _position(turn):
    return {'laneId': turn.get('laneId') or 'main', 'ordinal': int(turn['ordinal'])}


def _answered(value, ordinal):
    answer = {'answeredAt': int(time.time() * 1000)}
    if type(ordinal) is int:
        answer['answeredOrdinal'] = ordinal
    return {**value, **answer}


def record_question(owner, question, *, client=None, turn_get=None, lane_turns=None, turn_meta=None, scans=None):
    owner = require_user_id(owner, context='owner questions')
    client = _client(client)
    _turn_get, lane_turns, turn_meta = _reads(turn_get, lane_turns, turn_meta)
    key = _key(owner, question['coordinatorId'], question['guidanceId'])
    value = _rust('router.misc.questions.build_record', {
        'owner': owner, 'question': question, 'now_ms': int(time.time() * 1000),
    })['record']
    try:
        existing = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if existing is not None:
            return existing['value']
        try:
            turn = turn_meta(question['coordinatorId'], question['turnId'], user_id=owner)
        except Exception:
            logger.warning('[OwnerQuestions] question Turn unreadable at record time: %s',
                           question['guidanceId'], exc_info=True)
            turn = None
        if turn is not None and turn.get('ordinal') is not None:
            value.update(_position(turn))
        stored = client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': key, 'value': value, 'expected_version': 0,
        }, 'owner-question:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        return value
    if 'ordinal' in value and not value['blocking']:
        version = stored.get('version') if isinstance(stored, dict) else None
        row = {'key': key, 'value': value, 'version': version} if type(version) is int else None
        if row is None:
            current = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
            row = None if current is None else {'key': key, 'value': current['value'], 'version': current['version']}
        if row is not None:
            _decide_unrecorded(owner, client, [(value['coordinatorId'], value['laneId'], value['ordinal'], row)],
                               lane_turns=lane_turns, turn_meta=turn_meta,
                               scans=LANE_SCANS if scans is None else scans)
    return value


def _answerable_by_human_turn(value, conversation_id, lane_id, ordinal):
    return bool(_rust('router.misc.questions.answerable_by_human', {
        'value': value, 'conversation_id': conversation_id, 'lane_id': lane_id, 'ordinal': ordinal,
    })['answerable'])


def read_question(owner, guidance_id, *, coordinator_ids, client=None):
    owner = require_user_id(owner, context='owner questions')
    if not isinstance(guidance_id, str) or not guidance_id:
        return None
    client = _client(client)
    for coordinator_id in coordinator_ids:
        if not isinstance(coordinator_id, str) or not coordinator_id:
            continue
        current = client().query('record.get', {
            'namespace': NAMESPACE, 'key': _key(owner, coordinator_id, guidance_id)})
        value = current.get('value') if isinstance(current, Mapping) else None
        if isinstance(value, Mapping) and value.get('guidanceId') == guidance_id:
            return dict(value)
    return None


def answer_lane_questions(owner, conversation_id, *, lane_id, ordinal, client=None):
    owner = require_user_id(owner, context='owner questions')
    client = _client(client)
    answered = []
    for row in _rows(client, f'{owner}:{conversation_id}:'):
        if not _answerable_by_human_turn(row['value'], conversation_id, lane_id, ordinal):
            continue
        stored = _recorded(client, row, lambda value: _answered(value, ordinal)
                           if _answerable_by_human_turn(value, conversation_id, lane_id, ordinal) else None)
        if stored is not None and stored['value'].get('answeredOrdinal') == ordinal:
            answered.append(row['value']['guidanceId'])
    return answered


@dataclass(frozen=True)
class LaneScan:
    anchor_id: str
    anchor_ordinal: int
    floor: int
    human_id: str | None


class LaneScans:
    def __init__(self):
        self._lock = threading.Lock()
        self._scans: dict[tuple, LaneScan] = {}

    def get(self, key):
        with self._lock:
            return self._scans.get(key)

    def put(self, key, scan):
        with self._lock:
            self._scans[key] = scan


LANE_SCANS = LaneScans()


def _card(owner, question, turn_get):
    try:
        turn = turn_get(question['coordinatorId'], question['turnId'], user_id=owner)
    except Exception as error:
        logger.debug('[Questions] answered-turn read failed for %s: %s', question['turnId'], error)
        return False, None
    if turn is None:
        return False, None
    if _rust('router.misc.questions.card_answered', {
        'turn': turn, 'guidance_id': question['guidanceId'],
    })['answered']:
        return True, turn
    return False, turn if turn.get('ordinal') is not None else None


def _human_unchanged(owner, conversation_id, lane_id, scan, turn_meta):
    turn = turn_meta(conversation_id, scan.human_id, user_id=owner)
    return (turn is not None and turn.get('actor') == 'human' and turn.get('ordinal') == scan.floor
            and (turn.get('laneId') or 'main') == lane_id)


def _answered_ordinals(owner, conversation_id, lane_id, ordinals, *, lane_turns, turn_meta, scans):
    key = (owner, conversation_id, lane_id)
    scan = scans.get(key)
    pending = sorted(set(ordinals), reverse=True)
    answered = {}
    anchor = None
    floor, human_id = -1, None
    rows = lane_turns(conversation_id, lane_id, user_id=owner)
    while rows is not None:
        walk, rows = rows, None
        for row, _attempt in walk:
            ordinal = int(row['ordinal'])
            if anchor is None:
                anchor = (row['turnId'], ordinal)
            while pending and pending[0] >= ordinal:
                pending.pop(0)
            if row.get('actor') == 'human':
                answered.update(dict.fromkeys(pending, ordinal))
                floor, human_id = ordinal, row['turnId']
                break
            if not pending:
                floor = ordinal - 1
                break
            if scan is not None and row['turnId'] == scan.anchor_id and ordinal == scan.anchor_ordinal:
                pending = [value for value in pending if value < scan.floor]
                floor, human_id = scan.floor, scan.human_id
                if pending and human_id is not None and _human_unchanged(
                        owner, conversation_id, lane_id, scan, turn_meta):
                    answered.update(dict.fromkeys(pending, scan.floor))
                elif pending:
                    floor, human_id = -1, None
                    rows = lane_turns(conversation_id, lane_id, user_id=owner, before_ordinal=scan.floor + 1)
                scan = None
                break
    if anchor is not None:
        scans.put(key, LaneScan(anchor[0], anchor[1], floor, human_id))
    return answered


def _decide_unrecorded(owner, client, members, *, lane_turns, turn_meta, scans):
    conversation_id, lane_id = members[0][0], members[0][1]
    try:
        answers = _answered_ordinals(owner, conversation_id, lane_id, [ordinal for _c, _l, ordinal, _r in members],
                                     lane_turns=lane_turns, turn_meta=turn_meta, scans=scans)
    except Exception:
        logger.warning('[OwnerQuestions] answer read failed for %s lane %s', conversation_id, lane_id,
                       exc_info=True)
        return [row['value'] for _c, _l, _o, row in members]
    still_open = []
    for _c, _l, ordinal, row in members:
        if ordinal in answers:
            _recorded(client, row, lambda value, by=answers[ordinal]: None if value.get('answeredAt')
                      else _answered(value, by))
            continue
        stored = _recorded(client, row, lambda value: None if (
            value.get('answeredAt') or value.get('answersRecorded') or type(value.get('ordinal')) is not int)
            else {**value, 'answersRecorded': True})
        if stored is None or not stored['value'].get('answeredAt'):
            still_open.append(row['value'] if stored is None else stored['value'])
    return still_open


def open_questions(owner, *, coordinator_id=None, client=None, turn_get=None, lane_turns=None,
                   turn_meta=None, scans=None):
    owner = require_user_id(owner, context='owner questions')
    client = _client(client)
    turn_get, lane_turns, turn_meta = _reads(turn_get, lane_turns, turn_meta)
    prefix = f'{owner}:{coordinator_id}:' if coordinator_id else f'{owner}:'
    found, lanes = [], {}
    for row in _rows(client, prefix):
        value = row['value']
        if (value.get('answeredAt') or value.get('withdrawnAt')
                or (coordinator_id and value.get('coordinatorId') != coordinator_id)):
            continue
        if value.get('answersRecorded') and not value.get('blocking'):
            found.append(value)
            continue
        answered, turn = _card(owner, value, turn_get)
        if answered:
            by = turn.get('ordinal')
            _recorded(client, row, lambda current, by=by: None if current.get('answeredAt')
                      else _answered(current, by))
            continue
        if turn is None:
            found.append(value)
            continue
        position = _position(turn)
        if value.get('blocking'):
            found.append({**value, **position})
            continue
        stored = _recorded(client, row, lambda current: None if current.get('answeredAt') or all(
            current.get(name) == position[name] for name in position) else {**current, **position})
        if stored is None:
            found.append({**value, **position})
        elif stored['value'].get('answeredAt'):
            continue
        elif stored['value'].get('answersRecorded'):
            found.append(stored['value'])
        else:
            lanes.setdefault((value['coordinatorId'], position['laneId']), []).append(
                (value['coordinatorId'], position['laneId'], position['ordinal'], stored))
    for members in lanes.values():
        found += _decide_unrecorded(owner, client, members, lane_turns=lane_turns, turn_meta=turn_meta,
                                    scans=LANE_SCANS if scans is None else scans)
    found.sort(key=lambda value: value.get('createdAt', 0))
    return found


class QuestionNotWithdrawable(LookupError):
    """The question is not this lead's open owner question."""


def _mark_card(owner, question, field, mark, *, live_rounds, turn_get, update_projection):
    from lib.turn_lifecycle import LIVE_ATTEMPT_STATUSES, LifecycleConflict, LifecycleNotFound
    from lib.conversation_sync.settled_rows import is_settled
    for index, round_entry in enumerate(live_rounds or ()):
        if isinstance(round_entry, dict) and round_entry.get('guidanceId') == question['guidanceId']:
            if is_settled(round_entry):
                live_rounds[index] = {**round_entry, field: dict(mark)}
            else:
                round_entry[field] = dict(mark)
            return 'live'
    while True:
        try:
            turn = turn_get(question['coordinatorId'], question['turnId'], user_id=owner)
        except LifecycleNotFound:
            return 'unmarked'
        if turn is None or turn.get('status') in LIVE_ATTEMPT_STATUSES:
            return 'unmarked'
        projection = dict(turn.get('projection') or {})
        rounds = [dict(entry) if isinstance(entry, dict) else entry for entry in projection.get('toolRounds') or []]
        card = next((entry for entry in rounds if isinstance(entry, dict)
                     and entry.get('guidanceId') == question['guidanceId']), None)
        if card is None or card.get('guidanceResponse') or card.get('guidanceSuperseded'):
            return 'unmarked'
        if card.get(field):
            return 'card'
        card[field] = dict(mark)
        projection['toolRounds'] = rounds
        try:
            update_projection(question['coordinatorId'], question['turnId'], projection=projection,
                              expected_projection_revision=int(turn.get('projectionRevision') or 0),
                              user_id=owner)
        except LifecycleConflict as error:
            if error.code == 'turn_in_progress':
                return 'unmarked'
            continue
        return 'card'


def withdraw_question(owner, coordinator_id, guidance_id, *, reason, live_rounds=None, client=None,
                      turn_get=None, update_projection=None):
    owner = require_user_id(owner, context='owner questions')
    client = _client(client)
    reason = str(reason or '').strip()
    if not reason:
        raise QuestionNotWithdrawable('a reason is required: say what settled the question')
    if turn_get is None:
        from lib.turn_lifecycle import get_turn as turn_get
    if update_projection is None:
        from lib.turn_lifecycle import update_turn_projection as update_projection
    key = _key(owner, coordinator_id, guidance_id)
    current = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
    if current is None:
        raise QuestionNotWithdrawable(
            f'{guidance_id} is not an owner question of this conversation; a lead withdraws only its own')
    row = {'key': key, 'value': current['value'], 'version': current['version']}
    if row['value'].get('answeredAt'):
        raise QuestionNotWithdrawable(
            f'{guidance_id} is already answered in the question index; '
            'index status alone is not evidence of an explicit owner choice or approval')
    answered, turn = _card(owner, row['value'], turn_get)
    if answered:
        answered_ordinal = turn.get('ordinal')
        _recorded(client, row, lambda value, by=answered_ordinal: None if value.get('answeredAt')
                  else _answered(value, by))
        raise QuestionNotWithdrawable(
            f'{guidance_id} is already answered on its card (response or supersession); '
            'inspect the card for decision evidence')
    withdrawal = {'reason': reason, 'at': int(time.time() * 1000)}
    stored = _update(client, row, lambda value: None if value.get('answeredAt') or value.get('withdrawnAt')
                     else {**value, 'withdrawnAt': withdrawal['at'], 'withdrawnReason': reason})
    if stored is None:
        raise QuestionNotWithdrawable(f'{guidance_id} is not an owner question of this conversation')
    value = stored['value']
    if value.get('answeredAt'):
        raise QuestionNotWithdrawable(
            f'{guidance_id} is already answered in the question index; '
            'index status alone is not evidence of an explicit owner choice or approval')
    withdrawal = {'reason': value['withdrawnReason'], 'at': value['withdrawnAt']}
    card = _mark_card(owner, value, 'guidanceWithdrawn', withdrawal, live_rounds=live_rounds, turn_get=turn_get,
                      update_projection=update_projection)
    return value, card


class QuestionNotConfirmable(LookupError):
    """The question cannot be settled on its default."""


def confirm_default(owner, coordinator_id, guidance_id, *, client=None, turn_get=None, update_projection=None):
    owner = require_user_id(owner, context='owner questions')
    client = _client(client)
    if turn_get is None:
        from lib.turn_lifecycle import get_turn as turn_get
    if update_projection is None:
        from lib.turn_lifecycle import update_turn_projection as update_projection
    key = _key(owner, coordinator_id, guidance_id)
    current = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
    if current is None:
        raise QuestionNotConfirmable(f'{guidance_id} is not an owner question of {coordinator_id}')
    row = {'key': key, 'value': current['value'], 'version': current['version']}

    def refusal(value):
        return _rust('router.misc.questions.confirm_default_refusal', {
            'value': value, 'guidance_id': guidance_id,
        })['refusal']

    if (reason := refusal(row['value'])) is not None:
        raise QuestionNotConfirmable(reason)
    if not row['value'].get('defaultAcceptedAt'):
        answered, turn = _card(owner, row['value'], turn_get)
        if answered:
            answered_ordinal = turn.get('ordinal')
            _recorded(client, row, lambda value, by=answered_ordinal: None if value.get('answeredAt')
                      else _answered(value, by))
            raise QuestionNotConfirmable(
                f'{guidance_id} is already answered on its card (response or supersession); '
                'inspect the card for decision evidence')
    at = int(time.time() * 1000)
    stored = _update(client, row, lambda value: None if value.get('answeredAt') or value.get('withdrawnAt')
                     else {**value, 'answeredAt': at, 'defaultAcceptedAt': at, 'defaultAcceptedBy': owner})
    if stored is None:
        raise QuestionNotConfirmable(f'{guidance_id} is not an owner question of {coordinator_id}')
    value = stored['value']
    if (reason := refusal(value)) is not None or not value.get('defaultAcceptedAt'):
        raise QuestionNotConfirmable(reason or f'{guidance_id} is already answered; that answer stands')
    mark = {'at': value['defaultAcceptedAt'], 'by': value['defaultAcceptedBy']}
    card = _mark_card(owner, value, 'guidanceDefaultAccepted', mark, live_rounds=None, turn_get=turn_get,
                      update_projection=update_projection)
    _project_hint(owner, value)
    return value, card


def _project_hint(owner, value):
    try:
        from lib.agent_core.push import push_event
        from lib.conversations.project_identity import normalize_project_path, project_channel_key
        push_event('project', project_channel_key(value['projectPath']),
                   {'projectKey': normalize_project_path(value['projectPath']), 'kind': 'owner_question',
                    'conversationId': value['coordinatorId']}, user_id=owner)
    except Exception:
        logger.debug('[OwnerQuestions] project hint unavailable', exc_info=True)


__all__ = ['NAMESPACE', 'LANE_SCANS', 'LaneScan', 'LaneScans', 'QuestionNotConfirmable', 'QuestionNotWithdrawable',
           'answer_lane_questions', 'confirm_default', 'open_questions', 'read_question', 'record_question',
           'withdraw_question']

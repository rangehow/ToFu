"""Conversations a restart interrupted resume from their checkpoint by themselves."""
from __future__ import annotations

import logging
import time
import uuid
from collections.abc import Mapping
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
RESTART_PAUSED_NAMESPACE = 'conversation.restart_paused.v1'
RESUME_OPERATIONS = ('continue', 'checkpoint_resume')
INPUT_ACTORS = frozenset({'human', 'critic', 'virtual_user'})
DISPOSITIONS = ('resumed', 'already_continued', 'handed_off', 'superseded', 'not_interrupted', 'lost')
_RECORD_LIST_LIMIT = 1000
_PASS_FINISHED = False
_LAST_RESULTS: list[dict] = []
_BOOT_RECOVERED: list[dict] = []
_PREVIOUS_SHUTDOWN: dict | None = None
_POST_SOURCE_REASONS = frozenset({
    'this Turn waits for the owner\u2019s answer (answer_guidance)',
    'its settlement offers no continue/checkpoint resume; regenerate would replay completed operations',
})


def unknown_effects_to_review(turn: Mapping | None) -> list[dict]:
    return _rb.invoke('restart_session', 'unknown_effects_to_review',
                      turn=dict(turn) if isinstance(turn, Mapping) else turn)


def describe_unknown_effects(effects) -> str:
    return _rb.invoke('restart_session', 'describe_unknown_effects',
                      effects=[dict(i) if isinstance(i, Mapping) else i for i in (effects or ())])


def lane_tail_verdict(turn: Mapping, later_turns, *, interrupted_at=None) -> dict:
    return _rb.invoke('restart_session', 'lane_tail_verdict',
        later_turns=[dict(r) if isinstance(r, Mapping) else r for r in later_turns],
        interrupted_at=interrupted_at if isinstance(interrupted_at, (int, float)) and not isinstance(interrupted_at, bool) else None)


def pass_finished() -> bool:
    return _PASS_FINISHED


def last_results() -> list[dict]:
    return deepcopy(_LAST_RESULTS)


def set_boot_recovered(recovery_result, *, previous_shutdown=None) -> None:
    global _BOOT_RECOVERED, _PREVIOUS_SHUTDOWN
    if isinstance(recovery_result, Mapping):
        _BOOT_RECOVERED = [dict(i) for i in recovery_result.get('recoveredTasks') or () if isinstance(i, Mapping)]
    _PREVIOUS_SHUTDOWN = dict(previous_shutdown) if isinstance(previous_shutdown, Mapping) else None


def resume_recovered_turn(owner: int, conversation_id: str, turn_id: str, attempt_id: str) -> dict:
    if stand_down := _stand_down(_PREVIOUS_SHUTDOWN):
        return _result(owner, conversation_id, 'not_resumed', stand_down, turnId=turn_id, attemptId=attempt_id)
    return resume_conversation(owner, conversation_id, turn_id=turn_id, attempt_id=attempt_id)


def _client(write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=True) if write else get_storage_client()


def record_quiesced_conversations(tasks) -> None:
    from lib import boot_identity
    from lib.identity import require_user_id
    entries = []
    for task in tasks or ():
        try:
            owner = require_user_id(task.get('_userId'), context='restart quiesce record')
        except (TypeError, ValueError):
            continue
        ident = [task.get(n) for n in ('convId', '_turnId', '_attemptId')]
        if all(isinstance(v, str) and v for v in ident):
            entries.append({'owner': owner, 'conversationId': ident[0], 'turnId': ident[1], 'attemptId': ident[2]})
    if not entries:
        return
    key = f'{boot_identity.BOOT_ID}:{uuid.uuid4().hex[:12]}'
    try:
        _client(write=True).command('record.put', {
            'namespace': RESTART_PAUSED_NAMESPACE, 'key': key, 'expected_version': 0,
            'value': {'version': 1, 'bootId': boot_identity.BOOT_ID, 'recordedAt': time.time(),
                      'conversations': entries}}, 'restart-paused:' + key)
    except Exception:
        logger.warning('[RestartResume] quiesced conversations were not recorded; boot recovery and restart notices still name them', exc_info=True)


def _quiesce_records() -> list[dict]:
    from lib import boot_identity
    records, after = [], ''
    while True:
        rows = _client().query('record.list', {'namespace': RESTART_PAUSED_NAMESPACE, 'prefix': '',
                                               'after_key': after, 'limit': _RECORD_LIST_LIMIT})
        rows = rows if isinstance(rows, list) else []
        for row in rows:
            val = row.get('value') if isinstance(row, Mapping) else None
            if isinstance(val, Mapping) and val.get('bootId') != boot_identity.BOOT_ID and isinstance(val.get('conversations'), list):
                records.append({'key': row['key'], 'version': row['version'],
                                'conversations': [i for i in val['conversations'] if isinstance(i, Mapping)]})
        if len(rows) < _RECORD_LIST_LIMIT:
            return records
        after = rows[-1]['key']


def _delete_record(record: dict) -> None:
    from lib.storage.errors import StorageError
    try:
        _client(write=True).command('record.delete', {'namespace': RESTART_PAUSED_NAMESPACE, 'key': record['key'],
            'expected_version': record['version']}, 'restart-paused-done:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise


def _task_owner(task_id: str) -> int | None:
    row = _client().query('record.get', {'namespace': 'task_results', 'key': task_id})
    val = row.get('value') if isinstance(row, Mapping) else None
    text = str(val.get('user_id') or '') if isinstance(val, Mapping) else ''
    return int(text) if text.isdigit() and int(text) > 0 else None


def _candidates(records: list[dict], boot_recovered: list[dict]) -> list[dict]:
    from lib import boot_identity, lifecycle_approval as gate
    named = [{'owner': int(i['owner']), 'conversationId': str(i['conversationId']),
              'turnId': i.get('turnId') or None, 'attemptId': i.get('attemptId') or None}
             for r in records for i in r['conversations'] if i.get('owner') and i.get('conversationId')]
    for i in boot_recovered:
        if i.get('taskId') and i.get('conversationId') and (owner := _task_owner(str(i['taskId']))) is not None:
            named.append({'owner': owner, 'conversationId': str(i['conversationId'])})
    for n in gate.restart_notices():
        acc = n.get('acceptedAt')
        if isinstance(acc, (int, float)) and acc < boot_identity.BOOT_TS:
            named.extend({'owner': int(n['owner']), 'conversationId': str(c)} for c in n.get('interrupted') or ())
    return _rb.call('restart_session', {'action': 'merge_restart_candidates', 'named': named})


def _pause(previous_shutdown) -> dict | None:
    return _rb.invoke('restart_session', 'pause_reason',
                      previous_shutdown=dict(previous_shutdown) if isinstance(previous_shutdown, Mapping) else None)


def _stand_down(previous_shutdown) -> str:
    pause = _pause(previous_shutdown)
    return pause['reason'] if pause else ''


def automatic_resume_pause() -> dict | None:
    return _pause(_PREVIOUS_SHUTDOWN)


def _result(owner, conversation_id, outcome, reason='', *, disposition=None, **fields) -> dict:
    return _rb.invoke('restart_session', 'restart_result_row',
        owner=owner, conversation_id=str(conversation_id), outcome=str(outcome), reason=str(reason),
        disposition=disposition, turn_id=fields.get('turnId'), attempt_id=fields.get('attemptId'),
        operation=fields.get('operation'), superseded_by=fields.get('supersededBy'))


def _lane_tail(owner: int, conversation_id: str) -> dict | None:
    from lib import turn_lifecycle as turns
    from lib.swarm.restart_recovery import read_recovery_turns
    headers = read_recovery_turns(conversation_id, user_id=owner, lane_id='main', limit=1).get('turns') or []
    return turns.get_turn(conversation_id, headers[-1]['turnId'], user_id=owner, include_projection=False) if headers else None


def _appended(turn: Mapping) -> bool:
    return turn.get('kind') == 'ingested' or (turn.get('settlement') or {}).get('cause') == 'ingested'


def _later_turns(owner: int, conversation_id: str, turn: Mapping) -> list[dict]:
    from lib import turn_lifecycle as turns
    later = []
    for row, _ in turns.lane_turns_newest_first(conversation_id, turn.get('laneId') or 'main', user_id=owner):
        if row.get('turnId') == turn.get('turnId') or row.get('ordinal', -1) <= turn.get('ordinal', -1):
            break
        later.append(row)
    return later[::-1]


def read_lane_tail_verdict(owner: int, conversation_id: str, turn: Mapping, *, interrupted_at=None) -> dict:
    return lane_tail_verdict(turn, _later_turns(owner, conversation_id, turn), interrupted_at=interrupted_at)


def newest_work_turn(owner: int, conversation_id: str) -> tuple[dict | None, list[dict]]:
    from lib import turn_lifecycle as turns
    later = []
    for row, att in turns.lane_turns_newest_first(conversation_id, 'main', user_id=owner):
        if row.get('actor') not in INPUT_ACTORS and not _appended(row) and not (att or {}).get('queueBinding'):
            return row, later[::-1]
        later.append(row)
    return None, later[::-1]


def _interrupted_turn(owner: int, conversation_id: str, turn_id: str | None) -> tuple[dict | None, list[dict]]:
    from lib import turn_lifecycle as turns
    if turn_id:
        try:
            turn = turns.get_turn(conversation_id, turn_id, user_id=owner, include_projection=False)
        except turns.LifecycleNotFound:
            return None, []
        return turn, _later_turns(owner, conversation_id, turn)
    return newest_work_turn(owner, conversation_id)


def _superseded(verdict: Mapping) -> str:
    return f'superseded by {"queued" if verdict["queued"] else "newer"} input {verdict["supersededBy"]}'


def _reply_state(later: list[dict], input_id: str) -> str:
    return _rb.invoke('restart_session', 'reply_state', later=later, input_id=str(input_id))


def _resume_accepted_turn(owner: int, conversation_id: str, turn: Mapping, option: Mapping,
                          config: Mapping, *, command_id: str, log_prefix: str) -> dict:
    from lib.conversation_sync.execution_identity import restore_execution_identity
    from lib.conversation_sync.runtime import conversation_turn_commands
    principal, _ = restore_execution_identity({**config, '_turnOwnerUserId': owner})
    body = {'commandId': command_id, 'operation': option['operation'],
            'expectedProjectionRevision': turn['projectionRevision'],
            'config': {k: deepcopy(v) for k, v in config.items() if not k.startswith('_')}}
    if option.get('anchor') is not None:
        body['resumeAnchor'] = deepcopy(option['anchor'])
    result = conversation_turn_commands.create_attempt(
        conversation_id, turn['turnId'], owner, body, request_started_at=time.time(), principal=principal).value
    resumed = (result.get('attempt') or {}).get('attemptId')
    logger.info('%s %s resumed in place (%s, attempt %s%s)', log_prefix, conversation_id,
                option['operation'], resumed, ', replayed' if result.get('idempotentReplay') else '')
    return _result(owner, conversation_id, 'resumed', turnId=turn['turnId'], attemptId=resumed, operation=option['operation'])


def resume_conversation(owner: int, conversation_id: str, *, turn_id: str | None = None, attempt_id: str | None = None) -> dict:
    from lib import turn_lifecycle as turns
    from lib.project_dispatch.admission import turn_dispatch
    skip = lambda reason, outcome='not_resumed', **kw: _result(owner, conversation_id, outcome, reason, **kw)
    turn, later = _interrupted_turn(owner, conversation_id, turn_id)
    if turn is None:
        return skip('its interrupted Turn no longer exists' if turn_id else 'no Turn on its main lane',
                    disposition='not_interrupted', turnId=turn_id, attemptId=attempt_id)
    pre1 = _rb.invoke('conversations_ext', 'resume_conversation_precheck',
        owner=owner, conversation_id=str(conversation_id), turn=turn, later=later, attempt=None, expected_attempt_id=attempt_id)
    if not pre1['ok']:
        return pre1['result']
    attempt = turns.get_attempt(turn['currentAttemptId'], user_id=owner, include_execution_config=True)
    pre2 = _rb.invoke('conversations_ext', 'resume_conversation_precheck',
        owner=owner, conversation_id=str(conversation_id), turn=turn, later=later, attempt=attempt, expected_attempt_id=attempt_id)
    if not pre2['ok']:
        return pre2['result']
    option, config = pre2['option'], attempt.get('config')
    ids = {'turnId': turn.get('turnId'), 'attemptId': turn.get('currentAttemptId')}
    if turn_dispatch(conversation_id, turn, config, user_id=owner) is not None:
        return skip('a project dispatch grant runs it; project dispatch recovery continues it', disposition='handed_off', **ids)
    if pre2.get('post_dispatch_skip') is not None:
        return pre2['post_dispatch_skip']
    return _resume_accepted_turn(owner, conversation_id, turn, option, config,
                                 command_id='restart-resume:' + turn['currentAttemptId'], log_prefix='[RestartResume]')


def failed_notice_resume_option(turn: Mapping | None) -> tuple[Mapping | None, str]:
    from lib.turn_initiation import is_nonhuman_notice_turn, require_human_turn, steer_author_turn
    pre = _rb.invoke('restart_session', 'failed_notice_resume_precheck',
                     turn=dict(turn) if isinstance(turn, Mapping) else turn)
    if not pre['ok'] and pre['reason'] not in _POST_SOURCE_REASONS:
        return None, pre['reason']
    source = turn.get('parentTurn') or turn.get('_parentNoticeTurn') or turn.get('_noticeSourceTurn')
    if not is_nonhuman_notice_turn(source):
        return None, 'only a nonhuman notice resumes here; owner-authored Turns keep Continue'
    for rec in (turn.get('projection') or {}).get('_userSteerInjects') or ():
        if isinstance(rec, Mapping) and rec.get('author'):
            try:
                require_human_turn(steer_author_turn(rec['author']))
            except ValueError:
                continue
            return None, 'a current-Turn owner steer must be answered; it is not a silent notice'
    return (pre['option'], '') if pre['ok'] else (None, pre['reason'])


def resume_failed_notice_turn(owner: int, conversation_id: str, turn_id: str | None = None) -> dict:
    from lib import turn_lifecycle as turns
    skip = lambda reason, **kw: _result(owner, conversation_id, 'not_resumed', reason, **kw)
    if turn_id is None:
        turn_id = str((_lane_tail(owner, conversation_id) or {}).get('turnId') or '')
    if not turn_id:
        return skip('no Turn on its main lane')
    turn = turns.get_turn(conversation_id, turn_id, user_id=owner)
    ids = {'turnId': turn_id, 'attemptId': (turn or {}).get('currentAttemptId')}
    if not isinstance(turn, dict) or turn.get('actor') != 'assistant':
        return skip('this is not a failed notice review Turn', **ids)
    src = turns.get_turn(conversation_id, turn['parentTurnId'], user_id=owner) if turn.get('parentTurnId') else None
    option, reason = failed_notice_resume_option({**turn, '_parentNoticeTurn': src})
    if option is None:
        return skip(reason, **ids)
    if (verdict := read_lane_tail_verdict(owner, conversation_id, turn))['supersededBy']:
        return skip(_superseded(verdict), **ids)
    config = turns.get_attempt(turn['currentAttemptId'], user_id=owner, include_execution_config=True).get('config')
    if not isinstance(config, Mapping):
        return skip('its accepted execution config is unavailable', **ids)
    return _resume_accepted_turn(owner, conversation_id, turn, option, config,
                                 command_id='notice-review-resume:' + turn['currentAttemptId'], log_prefix='[NoticeResume]')


def _log_summary(results: list[dict]) -> None:
    summary = _rb.invoke('restart_session', 'format_restart_summary', results=results)
    logger.log(logging.WARNING if summary['warning'] else logging.INFO, '%s', summary['message'])


def resume_restart_paused_turns(*, previous_shutdown=None, boot_recovered=None) -> list[dict]:
    global _PASS_FINISHED, _LAST_RESULTS
    from lib.storage.errors import StorageError
    retry = None
    try:
        records = _quiesce_records()
        cands = _candidates(records, _BOOT_RECOVERED if boot_recovered is None else boot_recovered)
        stand_down = _stand_down(previous_shutdown)
        results, unsettled = [], set()
        for c in cands:
            owner, cid = c['owner'], c['conversationId']
            ids = {'turnId': c['turnId'], 'attemptId': c['attemptId']}
            if stand_down:
                results.append(_result(owner, cid, 'not_resumed', stand_down, **ids))
                continue
            try:
                results.append(resume_conversation(owner, cid, turn_id=c['turnId'], attempt_id=c['attemptId']))
            except Exception as error:
                if isinstance(error, StorageError) and error.retryable:
                    retry, unsettled = error, unsettled | {(owner, cid)}
                logger.warning('[RestartResume] %s was not resumed: %s', cid, error,
                               exc_info=not isinstance(error, (PermissionError, ValueError, StorageError)))
                results.append(_result(owner, cid, 'not_resumed', f'resume failed: {type(error).__name__}: {error}', **ids))
        for rec in records:
            if not any((int(i['owner']), str(i['conversationId'])) in unsettled for i in rec['conversations']):
                _delete_record(rec)
        _LAST_RESULTS = results
        if results:
            _log_summary(results)
    finally:
        _PASS_FINISHED = True
    if retry is not None:
        raise retry
    return results


def describe_conversation(owner: int, conversation_id: str, since) -> str:
    from lib import turn_lifecycle as turns
    sel = next((i for i in _LAST_RESULTS if i.get('owner') == owner and i['conversationId'] == conversation_id and i.get('turnId')), {})
    turn, later = _interrupted_turn(owner, conversation_id, sel.get('turnId'))
    if turn is None:
        return 'no Turn found'
    att = turns.get_attempt(turn['currentAttemptId'], user_id=owner) if turn.get('currentAttemptId') else {}
    return _rb.invoke('restart_session', 'describe_conversation_state',
        turn=turn, later=later, attempt=att or {},
        since=since if isinstance(since, (int, float)) and not isinstance(since, bool) else None, selected=sel)


__all__ = ['INPUT_ACTORS', 'RESTART_PAUSED_NAMESPACE', 'RESUME_OPERATIONS', 'automatic_resume_pause',
           'describe_conversation', 'describe_unknown_effects', 'lane_tail_verdict', 'last_results',
           'pass_finished', 'read_lane_tail_verdict', 'record_quiesced_conversations',
           'resume_conversation', 'resume_recovered_turn', 'resume_restart_paused_turns',
           'set_boot_recovered', 'unknown_effects_to_review']

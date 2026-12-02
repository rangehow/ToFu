"""Conversations a restart interrupted resume from their checkpoint by themselves.

Design authority: docs/RUN_CONTINUITY.md, "Restart-paused conversations resume
by themselves". A server restart settles the Turns it interrupts
``interrupted`` with cause ``server_restart`` (the shutdown quiesce, or boot
recovery for a killed server). After the restart, the next server generation
continues each such Turn that no later input superseded and that no other
owner resumes, through the ordinary resume command exactly as the owner's
Continue click would: the operation its settlement offers (``continue``, else
``checkpoint_resume``, with its anchor), the Turn's own accepted execution
identity and public config, and the command id
``restart-resume:<interrupted Attempt>``, so repeated passes, processes and
restarts resume each interruption once and redo no work.

A resume completes the interrupted Turn in place under a new Attempt and
preserves every later Turn of its lane on both authorities (only regenerate
discards later Turns, and only on the owner's acknowledgement); the resumed
model context reads the lane prefix through the Turn's ordinal. So the Turn
resumes in place, keeping its own authority, unless a later input Turn
superseded it (outcome ``superseded``: newer input owns the lane). Later
appended records alone (the reports a Coordinator posts during its long Turn)
never stop it. ``lane_tail_verdict`` is that one rule, shared with project
dispatch recovery. Nothing is written to a Turn that is not resumed.

Left alone: Turns other owners resume (dispatched Workers and Coordinator
wakes: project dispatch recovery; Goal and Flow runs: orchestration
continuity), a Turn waiting for the owner's answer (``answer_guidance``), a
Turn whose settlement names calls the restart cut off with an unknown side
effect (``unknown_effects_to_review``: its owner checks them first), a
Turn that offers only Regenerate, anything the owner stopped (cause
``user_abort``), a Turn a later input superseded, a Turn that ended before
the stop, and everything after a manual shutdown or in a restart storm.

Candidates: the Turns each stopping process quiesced (one durable record per
stopping process, written before its tasks settle; namespace
``RESTART_PAUSED_NAMESPACE``; each entry names the interrupted Turn and
Attempt), the conversations boot recovery settled for a killed server, and
those an open restart notice lists as interrupted. The interrupted Turn comes
from the record, never from the lane tail: a Coordinator appends reports after
its long Turn. A conversation named without a Turn stands for its newest
main-lane Turn that did work (``newest_work_turn``). Every candidate is
validated against its durable Turn before anything starts.

The same ordinary resume command also recovers a Global Router notice whose
review exhausted the terminal-response budget (empty_stop) and settled failed
with no answer. ``failed_notice_resume_option`` admits only that class — a
durable nonhuman parent of any kind, no current-Turn owner steer, no
deliverable answer or deliberate-silence note, and a settlement that already
offers continue/checkpoint_resume — and ``resume_failed_notice_turn`` issues
it with command id ``notice-review-resume:<failed Attempt>``. The failed Turn
keeps its evidence and completed tool results; the notice is never marked read
or reviewed, owner-authored Turns and genuine provider errors are left alone,
and the Router's terminal observer (lib/channels/autoreply.py) is the only
caller, as a bounded follow-up rather than a model call inside settlement.

Entry points: record_quiesced_conversations (shutdown quiesce),
set_boot_recovered (boot recovery), resume_restart_paused_turns (post-ready),
resume_recovered_turn (a serving process's recovery settlement drain),
resume_conversation, resume_failed_notice_turn, failed_notice_resume_option,
describe_conversation, newest_work_turn, pass_finished, last_results.
Dependencies: lib.storage (record.*), lib.turn_lifecycle,
lib.conversation_sync (runtime command service, execution identity),
lib.project_dispatch.admission, lib.lifecycle_approval, lib.boot_identity.
"""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
import logging
import time
import uuid

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

RESTART_PAUSED_NAMESPACE = 'conversation.restart_paused.v1'
RESUME_OPERATIONS = ('continue', 'checkpoint_resume')
INPUT_ACTORS = frozenset({'human', 'critic', 'virtual_user'})


def unknown_effects_to_review(turn: Mapping | None) -> list[dict]:
    """The calls a restart cut off with an unknown side effect, as the settlement names them."""
    return _rb.invoke('restart_session', 'unknown_effects_to_review',
        turn=dict(turn) if isinstance(turn, Mapping) else turn,
    )


def describe_unknown_effects(effects) -> str:
    return _rb.invoke('restart_session', 'describe_unknown_effects',
        effects=[dict(item) if isinstance(item, Mapping) else item for item in (effects or ())],
    )


def lane_tail_verdict(turn: Mapping, later_turns, *, interrupted_at=None) -> dict:
    """Whether a later input moved past ``turn``, and how many Turns follow it."""
    return _rb.invoke('restart_session', 'lane_tail_verdict',
        later_turns=[dict(row) if isinstance(row, Mapping) else row for row in later_turns],
        interrupted_at=interrupted_at
                           if isinstance(interrupted_at, (int, float)) and not isinstance(interrupted_at, bool)
                           else None,
    )
# The storage record.list protocol maximum per page.
_RECORD_LIST_LIMIT = 1000

_PASS_FINISHED = False
_LAST_RESULTS: list[dict] = []
_BOOT_RECOVERED: list[dict] = []
# How the previous generation stopped, classified at boot: the stand-down rule of
# this generation's automatic resumes, the boot pass and recovered Turns alike.
_PREVIOUS_SHUTDOWN: dict | None = None


def pass_finished() -> bool:
    """Whether this process ran its post-restart resume pass (restart notices wait for it)."""
    return _PASS_FINISHED


def last_results() -> list[dict]:
    """This process's resume pass results, one per candidate conversation."""
    return deepcopy(_LAST_RESULTS)


def set_boot_recovered(recovery_result, *, previous_shutdown=None) -> None:
    """Hand boot recovery's settled orphans (a killed server's Turns) to the post-ready pass,
    with the previous generation's shutdown classification."""
    global _BOOT_RECOVERED, _PREVIOUS_SHUTDOWN
    if isinstance(recovery_result, Mapping):
        _BOOT_RECOVERED = [dict(item) for item in recovery_result.get('recoveredTasks') or ()
                           if isinstance(item, Mapping)]
    _PREVIOUS_SHUTDOWN = dict(previous_shutdown) if isinstance(previous_shutdown, Mapping) else None


def resume_recovered_turn(owner: int, conversation_id: str, turn_id: str, attempt_id: str) -> dict:
    """Continue a Turn that recovery in this serving process settled ``interrupted``.

    Durable worker recovery settles an Attempt whose process died, or whose
    claim storage fenced while its process lived (a storage restart or outage),
    and no boot pass ever lists it. Its settlement drain calls this, after
    queued input had its turn: the same rule as the boot pass
    (``resume_conversation``, command id ``restart-resume:<Attempt>``, so a
    Coordinator recovery resuming the same Turn replays it), and the same
    stand-down of this generation after a manual shutdown or in a restart storm.
    """
    stand_down = _stand_down(_PREVIOUS_SHUTDOWN)
    if stand_down:
        return _result(owner, conversation_id, 'not_resumed', stand_down,
                       turnId=turn_id, attemptId=attempt_id)
    return resume_conversation(owner, conversation_id, turn_id=turn_id, attempt_id=attempt_id)


def _client(write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=True) if write else get_storage_client()


def record_quiesced_conversations(tasks) -> None:
    """Record the Turns a stopping process quiesced, before they settle. Contained: never raises."""
    from lib import boot_identity
    from lib.identity import require_user_id
    entries = []
    for task in tasks or ():
        try:
            owner = require_user_id(task.get('_userId'), context='restart quiesce record')
        except (TypeError, ValueError):
            continue
        identity = [task.get(name) for name in ('convId', '_turnId', '_attemptId')]
        if all(isinstance(value, str) and value for value in identity):
            entries.append({'owner': owner, 'conversationId': identity[0], 'turnId': identity[1],
                            'attemptId': identity[2]})
    if not entries:
        return
    key = f'{boot_identity.BOOT_ID}:{uuid.uuid4().hex[:12]}'
    try:
        _client(write=True).command('record.put', {
            'namespace': RESTART_PAUSED_NAMESPACE, 'key': key, 'expected_version': 0,
            'value': {'version': 1, 'bootId': boot_identity.BOOT_ID, 'recordedAt': time.time(),
                      'conversations': entries}}, 'restart-paused:' + key)
    except Exception:
        logger.warning('[RestartResume] quiesced conversations were not recorded; boot recovery '
                       'and restart notices still name them', exc_info=True)


def _quiesce_records() -> list[dict]:
    """Records of earlier generations: ``{'key', 'version', 'conversations'}``."""
    from lib import boot_identity
    records, after = [], ''
    while True:
        rows = _client().query('record.list', {
            'namespace': RESTART_PAUSED_NAMESPACE, 'prefix': '', 'after_key': after,
            'limit': _RECORD_LIST_LIMIT})
        rows = rows if isinstance(rows, list) else []
        for row in rows:
            value = row.get('value') if isinstance(row, Mapping) else None
            if (not isinstance(value, Mapping) or value.get('bootId') == boot_identity.BOOT_ID
                    or not isinstance(value.get('conversations'), list)):
                continue
            records.append({'key': row['key'], 'version': row['version'],
                            'conversations': [item for item in value['conversations']
                                              if isinstance(item, Mapping)]})
        if len(rows) < _RECORD_LIST_LIMIT:
            return records
        after = rows[-1]['key']


def _delete_record(record: dict) -> None:
    from lib.storage.errors import StorageError
    try:
        _client(write=True).command('record.delete', {
            'namespace': RESTART_PAUSED_NAMESPACE, 'key': record['key'],
            'expected_version': record['version']}, 'restart-paused-done:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise


def _task_owner(task_id: str) -> int | None:
    """The owner of one boot-recovered task, from its durable result record."""
    row = _client().query('record.get', {'namespace': 'task_results', 'key': task_id})
    value = row.get('value') if isinstance(row, Mapping) else None
    owner = value.get('user_id') if isinstance(value, Mapping) else None
    text = str(owner or '')
    return int(text) if text.isdigit() and int(text) > 0 else None


def _candidates(records: list[dict], boot_recovered: list[dict]) -> list[dict]:
    """One candidate per interrupted Turn: ``owner``, ``conversationId``, ``turnId``, ``attemptId``.

    A quiesce record names the Turn and Attempt; boot recovery and restart
    notices name only the conversation (``turnId`` None), which is dropped once
    a record names one of its Turns.
    """
    from lib import boot_identity
    from lib import lifecycle_approval as gate
    named = [{'owner': int(item['owner']), 'conversationId': str(item['conversationId']),
              'turnId': item.get('turnId') or None, 'attemptId': item.get('attemptId') or None}
             for record in records for item in record['conversations']
             if item.get('owner') and item.get('conversationId')]
    for item in boot_recovered:
        if item.get('taskId') and item.get('conversationId'):
            owner = _task_owner(str(item['taskId']))
            if owner is not None:
                named.append({'owner': owner, 'conversationId': str(item['conversationId'])})
    for notice in gate.restart_notices():
        accepted = notice.get('acceptedAt')
        if isinstance(accepted, (int, float)) and accepted < boot_identity.BOOT_TS:
            named.extend({'owner': int(notice['owner']), 'conversationId': str(conversation)}
                         for conversation in notice.get('interrupted') or ())
    return _rb.call('restart_session', {'action': 'merge_restart_candidates', 'named': named})


def _pause(previous_shutdown) -> dict | None:
    """Why this generation's automatic resume stands down: ``{'guard', 'reason'}``, or None."""
    return _rb.invoke('restart_session', 'pause_reason',
        previous_shutdown=dict(previous_shutdown) if isinstance(previous_shutdown, Mapping) else None,
    )


def _stand_down(previous_shutdown) -> str:
    pause = _pause(previous_shutdown)
    return pause['reason'] if pause else ''


def automatic_resume_pause() -> dict | None:
    """This generation's stand-down of automatic resume (``{'guard', 'reason'}``), or None."""
    return _pause(_PREVIOUS_SHUTDOWN)


DISPOSITIONS = ('resumed', 'already_continued', 'handed_off', 'superseded', 'not_interrupted', 'lost')


def _result(owner, conversation_id, outcome, reason='', *, disposition=None, **fields) -> dict:
    return _rb.invoke('restart_session', 'restart_result_row',
        owner=owner, conversation_id=str(conversation_id), outcome=str(outcome), reason=str(reason),
        disposition=disposition, turn_id=fields.get('turnId'), attempt_id=fields.get('attemptId'),
        operation=fields.get('operation'), superseded_by=fields.get('supersededBy'),
    )


def _lane_tail(owner: int, conversation_id: str) -> dict | None:
    """The newest main-lane Turn's metadata (no projection body)."""
    from lib import turn_lifecycle as turns
    from lib.swarm.restart_recovery import read_recovery_turns
    page = read_recovery_turns(conversation_id, user_id=owner, lane_id='main', limit=1)
    headers = page.get('turns') or []
    if not headers:
        return None
    return turns.get_turn(conversation_id, headers[-1]['turnId'], user_id=owner, include_projection=False)


def _appended(turn: Mapping) -> bool:
    """An appended settled record, such as a Coordinator report: it never ran on the lane."""
    return turn.get('kind') == 'ingested' or (turn.get('settlement') or {}).get('cause') == 'ingested'


def _later_turns(owner: int, conversation_id: str, turn: Mapping) -> list[dict]:
    """The Turns after ``turn`` on its lane, oldest first (read newest first, down to it)."""
    from lib import turn_lifecycle as turns
    later = []
    for row, _attempt in turns.lane_turns_newest_first(
            conversation_id, turn.get('laneId') or 'main', user_id=owner):
        if row.get('turnId') == turn.get('turnId') or row.get('ordinal', -1) <= turn.get('ordinal', -1):
            break
        later.append(row)
    return later[::-1]


def read_lane_tail_verdict(owner: int, conversation_id: str, turn: Mapping, *, interrupted_at=None) -> dict:
    """``lane_tail_verdict`` over the durable Turns after ``turn`` on its lane."""
    return lane_tail_verdict(turn, _later_turns(owner, conversation_id, turn), interrupted_at=interrupted_at)


def newest_work_turn(owner: int, conversation_id: str) -> tuple[dict | None, list[dict]]:
    """The newest main-lane Turn that did work and the Turns after it, oldest first.

    Appended records (Coordinator reports), queued pairs and input Turns never
    ran on the lane, so they are passed over: they neither describe nor settle
    its work. Restart resume and the Router's lead check (docs/ROUTER.md R9
    ``project_repair``) share this one rule.
    """
    from lib import turn_lifecycle as turns
    later = []
    for row, attempt in turns.lane_turns_newest_first(conversation_id, 'main', user_id=owner):
        if (row.get('actor') not in INPUT_ACTORS and not _appended(row)
                and not (attempt or {}).get('queueBinding')):
            return row, later[::-1]
        later.append(row)
    return None, later[::-1]


def _interrupted_turn(owner: int, conversation_id: str, turn_id: str | None) -> tuple[dict | None, list[dict]]:
    """The interrupted Turn and the Turns after it on its lane, oldest first.

    A Turn the interruption record names is read by identity. Without one it is
    the newest main-lane Turn that did work (``newest_work_turn``).
    """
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
    """How the reply to the superseding input stands, when the lane holds one."""
    return _rb.invoke('restart_session', 'reply_state', later=later, input_id=str(input_id))


def _resume_accepted_turn(owner: int, conversation_id: str, turn: Mapping, option: Mapping,
                          config: Mapping, *, command_id: str, log_prefix: str) -> dict:
    """Issue the ordinary resume command exactly as the owner's Continue click."""
    from lib.conversation_sync.execution_identity import restore_execution_identity
    from lib.conversation_sync.runtime import conversation_turn_commands
    principal, _ = restore_execution_identity({**config, '_turnOwnerUserId': owner})
    body = {'commandId': command_id, 'operation': option['operation'],
            'expectedProjectionRevision': turn['projectionRevision'],
            'config': {name: deepcopy(value) for name, value in config.items() if not name.startswith('_')}}
    if option.get('anchor') is not None:
        # The exact anchor the settlement offers, as a browser Continue sends it.
        body['resumeAnchor'] = deepcopy(option['anchor'])
    result = conversation_turn_commands.create_attempt(
        conversation_id, turn['turnId'], owner, body, request_started_at=time.time(),
        principal=principal).value
    resumed = (result.get('attempt') or {}).get('attemptId')
    logger.info('%s %s resumed in place (%s, attempt %s%s)', log_prefix, conversation_id,
                option['operation'], resumed, ', replayed' if result.get('idempotentReplay') else '')
    return _result(owner, conversation_id, 'resumed', turnId=turn['turnId'], attemptId=resumed,
                   operation=option['operation'])


def resume_conversation(owner: int, conversation_id: str, *, turn_id: str | None = None,
                        attempt_id: str | None = None) -> dict:
    """Continue one conversation's restart-paused Turn in place, or say why not.

    ``turn_id``/``attempt_id`` name the interrupted Turn and Attempt (a quiesce
    record, or Coordinator recovery's request Turn); without them the newest
    main-lane Turn that did work stands in. A Turn a later input superseded is
    not resumed; a Turn whose current Attempt is not the interrupted one was
    already continued.
    """
    from lib import turn_lifecycle as turns
    from lib.project_dispatch.admission import turn_dispatch

    def skip(reason, outcome='not_resumed', **fields):
        return _result(owner, conversation_id, outcome, reason, **fields)

    turn, later = _interrupted_turn(owner, conversation_id, turn_id)
    if turn is None:
        return skip('its interrupted Turn no longer exists' if turn_id else 'no Turn on its main lane',
                    disposition='not_interrupted', turnId=turn_id, attemptId=attempt_id)
    pre1 = _rb.invoke('conversations_ext', 'resume_conversation_precheck',
        owner=owner, conversation_id=str(conversation_id), turn=turn, later=later, attempt=None,
        expected_attempt_id=attempt_id,
    )
    if not pre1['ok']:
        return pre1['result']
    attempt = turns.get_attempt(turn['currentAttemptId'], user_id=owner, include_execution_config=True)
    pre2 = _rb.invoke('conversations_ext', 'resume_conversation_precheck',
        owner=owner, conversation_id=str(conversation_id), turn=turn, later=later, attempt=attempt,
        expected_attempt_id=attempt_id,
    )
    if not pre2['ok']:
        return pre2['result']
    option = pre2['option']
    config = attempt.get('config')
    ids = {'turnId': turn.get('turnId'), 'attemptId': turn.get('currentAttemptId')}
    if turn_dispatch(conversation_id, turn, config, user_id=owner) is not None:
        return skip('a project dispatch grant runs it; project dispatch recovery continues it',
                    disposition='handed_off', **ids)
    if pre2.get('post_dispatch_skip') is not None:
        return pre2['post_dispatch_skip']
    return _resume_accepted_turn(owner, conversation_id, turn, option, config,
                                 command_id='restart-resume:' + turn['currentAttemptId'],
                                 log_prefix='[RestartResume]')


_POST_SOURCE_REASONS = frozenset({
    'this Turn waits for the owner\u2019s answer (answer_guidance)',
    'its settlement offers no continue/checkpoint resume; regenerate would replay completed operations',
})


def failed_notice_resume_option(turn: Mapping | None) -> tuple[Mapping | None, str]:
    """The existing resume option of one failed nonhuman notice review, or why not."""
    from lib.turn_initiation import (
        is_nonhuman_notice_turn, require_human_turn, steer_author_turn,
    )
    pre = _rb.invoke('restart_session', 'failed_notice_resume_precheck',
        turn=dict(turn) if isinstance(turn, Mapping) else turn,
    )
    if not pre['ok'] and pre['reason'] not in _POST_SOURCE_REASONS:
        return None, pre['reason']
    source = (turn.get('parentTurn') or turn.get('_parentNoticeTurn')
              or turn.get('_noticeSourceTurn'))
    if not is_nonhuman_notice_turn(source):
        return None, 'only a nonhuman notice resumes here; owner-authored Turns keep Continue'
    projection = turn.get('projection') or {}
    for record in projection.get('_userSteerInjects') or ():
        if not isinstance(record, Mapping) or not record.get('author'):
            continue
        try:
            require_human_turn(steer_author_turn(record['author']))
        except ValueError:
            continue
        return None, 'a current-Turn owner steer must be answered; it is not a silent notice'
    if not pre['ok']:
        return None, pre['reason']
    return pre['option'], ''


def resume_failed_notice_turn(owner: int, conversation_id: str, turn_id: str | None = None) -> dict:
    """Resume one failed nonhuman notice review in place, preserving its evidence.

    Bounded terminal recovery (empty_stop) settles the review failed with no
    answer; without this the notice was stranded as an unread terminal card.
    The existing resume command continues the same Turn from its checkpoint,
    so completed tool results are replayed and never re-executed, and the
    command id ``notice-review-resume:<failed Attempt>`` makes a replayed pass
    idempotent. Nothing is marked read or reviewed; the review still has to
    produce its own terminal decision.
    """
    from lib import turn_lifecycle as turns

    def skip(reason, **fields):
        return _result(owner, conversation_id, 'not_resumed', reason, **fields)

    if turn_id is None:
        tail = _lane_tail(owner, conversation_id)
        turn_id = str((tail or {}).get('turnId') or '')
    if not turn_id:
        return skip('no Turn on its main lane')
    turn = turns.get_turn(conversation_id, turn_id, user_id=owner)
    ids = {'turnId': turn_id, 'attemptId': (turn or {}).get('currentAttemptId')}
    if not isinstance(turn, dict) or turn.get('actor') != 'assistant':
        return skip('this is not a failed notice review Turn', **ids)
    source = turns.get_turn(conversation_id, turn.get('parentTurnId'), user_id=owner) \
        if turn.get('parentTurnId') else None
    option, reason = failed_notice_resume_option({**turn, '_parentNoticeTurn': source})
    if option is None:
        return skip(reason, **ids)
    verdict = read_lane_tail_verdict(owner, conversation_id, turn)
    if verdict['supersededBy']:
        return skip(_superseded(verdict), **ids)
    attempt = turns.get_attempt(turn['currentAttemptId'], user_id=owner, include_execution_config=True)
    config = attempt.get('config')
    if not isinstance(config, Mapping):
        return skip('its accepted execution config is unavailable', **ids)
    return _resume_accepted_turn(owner, conversation_id, turn, option, config,
                                 command_id='notice-review-resume:' + turn['currentAttemptId'],
                                 log_prefix='[NoticeResume]')


def _log_summary(results: list[dict]) -> None:
    """One line accounting for every candidate: the count per disposition, then each conversation."""
    summary = _rb.invoke('restart_session', 'format_restart_summary', results=results)
    logger.log(logging.WARNING if summary['warning'] else logging.INFO, '%s', summary['message'])


def resume_restart_paused_turns(*, previous_shutdown=None, boot_recovered=None) -> list[dict]:
    """The post-ready pass of a server generation; one result per interrupted Turn.

    A transient storage failure keeps that candidate's quiesce record and is
    raised after the other candidates ran, so the boot step's existing retry
    repeats the pass; a repeat replays the same resume commands.
    """
    global _PASS_FINISHED, _LAST_RESULTS
    from lib.storage.errors import StorageError
    retry = None
    try:
        records = _quiesce_records()
        candidates = _candidates(records, _BOOT_RECOVERED if boot_recovered is None else boot_recovered)
        stand_down = _stand_down(previous_shutdown)
        results, unsettled = [], set()
        for candidate in candidates:
            owner, conversation_id = candidate['owner'], candidate['conversationId']
            ids = {'turnId': candidate['turnId'], 'attemptId': candidate['attemptId']}
            if stand_down:
                results.append(_result(owner, conversation_id, 'not_resumed', stand_down, **ids))
                continue
            try:
                results.append(resume_conversation(owner, conversation_id, turn_id=candidate['turnId'],
                                                   attempt_id=candidate['attemptId']))
            except Exception as error:
                if isinstance(error, StorageError) and error.retryable:
                    retry, unsettled = error, unsettled | {(owner, conversation_id)}
                logger.warning('[RestartResume] %s was not resumed: %s', conversation_id, error,
                               exc_info=not isinstance(error, (PermissionError, ValueError, StorageError)))
                results.append(_result(owner, conversation_id, 'not_resumed',
                                       f'resume failed: {type(error).__name__}: {error}', **ids))
        for record in records:
            if not any((int(item['owner']), str(item['conversationId'])) in unsettled
                       for item in record['conversations']):
                _delete_record(record)
        _LAST_RESULTS = results
        if results:
            _log_summary(results)
    finally:
        _PASS_FINISHED = True
    if retry is not None:
        raise retry
    return results


def describe_conversation(owner: int, conversation_id: str, since) -> str:
    """Where one conversation stands after a restart accepted at ``since`` (durable Turn state)."""
    from lib import turn_lifecycle as turns
    selected = next((item for item in _LAST_RESULTS if item.get('owner') == owner
                     and item['conversationId'] == conversation_id and item.get('turnId')), {})
    turn, later = _interrupted_turn(owner, conversation_id, selected.get('turnId'))
    if turn is None:
        return 'no Turn found'
    attempt = (turns.get_attempt(turn['currentAttemptId'], user_id=owner)
               if turn.get('currentAttemptId') else {})
    return _rb.invoke('restart_session', 'describe_conversation_state',
        turn=turn, later=later, attempt=attempt or {},
        since=since if isinstance(since, (int, float)) and not isinstance(since, bool) else None,
        selected=selected,
    )


__all__ = ['INPUT_ACTORS', 'RESTART_PAUSED_NAMESPACE', 'RESUME_OPERATIONS', 'automatic_resume_pause',
           'describe_conversation',
           'describe_unknown_effects', 'lane_tail_verdict', 'last_results', 'pass_finished',
           'read_lane_tail_verdict', 'record_quiesced_conversations', 'resume_conversation',
           'resume_recovered_turn', 'resume_restart_paused_turns', 'set_boot_recovered',
           'unknown_effects_to_review']

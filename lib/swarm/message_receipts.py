"""Public receipt projection from committed mailbox facts (Rust-backed state)."""
from __future__ import annotations

import json
import logging
import os
import re
import threading
import time

from lib.agent_core.storage_errors import StorageError
from lib.log import get_logger, log_event
from lib.swarm._rust_bridge import (
    daemon_epoch as _daemon_epoch,
    defer_drop as _defer_drop,
    op as _rust_op,
)
from lib.swarm.message_contract import LIMITS

logger = get_logger(__name__)
_msgs = _rust_op("messages")

RECEIPT_FIELDS = ('state', 'senderTaskId', 'submittedAt', 'content', 'kind',
                  'messageSequence', 'inputInjectedAt',
                  'inputTaskId', 'inputRound', 'inputInjectedRound', 'inputConfirmedAt')

_SNAPSHOT_FAILURE_LOG_INTERVAL_S = 300.0
_SNAPSHOT_FAILURE_LOG_RUNS = 256
_snapshot_failures_lock = threading.Lock()
_ERROR_CODE = re.compile(r'[a-z][a-z0-9_]{0,63}')


class _RustFailureLog:
    """Rust-backed bounded LRU throttle table for snapshot failure logging."""

    def __init__(self) -> None:
        self._id: int | None = None
        self._epoch: int = 0

    def handle(self) -> int:
        ep = _daemon_epoch()
        if self._id is None or self._epoch != ep:
            self._id = int(_msgs("receipts_create_failure_log")["log_id"])
            self._epoch = ep
        return self._id

    def __iter__(self):
        if self._id is None or self._epoch != _daemon_epoch():
            return iter(())
        return iter(_msgs("receipts_failure_log_keys", log_id=self._id))

    def __del__(self, _defer=_defer_drop) -> None:
        log_id = getattr(self, "_id", None)
        if log_id is not None and _defer is not None:
            _defer("messages", {"action": "receipts_drop_failure_log", "log_id": log_id}, self._epoch)


_snapshot_failures = _RustFailureLog()


def _scope_wire_key(key: tuple) -> str:
    return json.dumps(list(key), ensure_ascii=False, separators=(",", ":"))


def receipt_fields(binding: dict, item: dict) -> dict:
    res = _msgs("receipt_fields", binding=binding, item=item, limits=LIMITS)
    if not res.get("ok"):
        raise ValueError(res.get("message") or 'Invalid bounded receipt content')
    return res["fields"]


def publish_receipt(binding: dict, item: dict) -> None:
    from lib.agent_core.events import EventType, build_event
    from lib.tasks_pkg.manager import append_event, task_user_id
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    event = build_event(EventType.SWARM_MESSAGE_RECEIPT, **receipt_fields(binding, item))
    for task_id in {binding['swarmRunId'], item['senderTaskId']}:
        try:
            task = chat_task_runtime.get(task_id)
            if (task is not None and task_user_id(task) == binding['owner']
                    and str(task.get('_tenant_id') or '') == binding['tenant']
                    and task.get('convId') == binding['conversationId']):
                append_event(task, dict(event))
        except Exception:
            logger.warning('Swarm message replay publication failed')
    if binding['conversationId']:
        try:
            from lib.agent_core.push import push_event
            push_event('swarm', binding['conversationId'],
                       {**event, 'swarmId': binding['swarmRunId']}, user_id=binding['owner'])
        except Exception:
            logger.warning('Swarm message push publication failed')


def _live_session(binding: dict):
    from lib.swarm.integration import get_active_session
    session = get_active_session(binding['swarmKey'])
    if (session is not None and session.task_id == binding['swarmRunId']
            and session.user_id == binding['owner']
            and session.conv_id == binding['conversationId']
            and str(session._parent_task_proxy.get('_tenant_id') or '') == binding['tenant']):
        return session
    return None


def persist_receipt_snapshot(binding: dict) -> None:
    try:
        session = _live_session(binding)
        if session is not None:
            session.persist_message_receipts()
    except Exception:
        logger.warning('Swarm message snapshot publication failed')


def observation_ticket() -> int:
    return int(_msgs("receipts_next_ticket")["ticket"])


def hold_committed_mailbox(binding: dict, key: str, revision: int, value: dict,
                           ticket: int) -> None:
    session = _live_session(binding)
    if session is not None:
        session.resident_receipts.observe_row(
            key, revision, {'value': value, 'version': revision}, ticket)


def forget_mailbox(binding: dict, key: str) -> None:
    session = _live_session(binding)
    if session is not None:
        session.resident_receipts.forget_row(key)


class ResidentReceiptsUnread(LookupError):
    """The session holds no read of this source since it could have changed."""


class ResidentReceipts:
    """One live session's receipt sources (Rust-backed state)."""

    def __init__(self):
        self._lock = threading.Lock()
        self._session_id: int | None = None
        self._epoch: int = 0
        self._refreshing = False
        self._refresh_again = False

    def _ensure_session_locked(self) -> int:
        ep = _daemon_epoch()
        if self._session_id is None or self._epoch != ep:
            self._session_id = int(_msgs("receipts_create_session")["session_id"])
            self._epoch = ep
        return self._session_id

    def __del__(self, _defer=_defer_drop) -> None:
        sid = getattr(self, "_session_id", None)
        if sid is not None and _defer is not None:
            _defer("messages", {"action": "receipts_drop_session", "session_id": sid}, self._epoch)

    def observe_row(self, key: str, revision: int, row: dict | None, ticket: int) -> None:
        with self._lock:
            _msgs("receipts_observe_row", session_id=self._ensure_session_locked(),
                  key=key, revision=int(revision), row=row, ticket=int(ticket))

    def forget_row(self, key: str) -> None:
        with self._lock:
            _msgs("receipts_forget_row", session_id=self._ensure_session_locked(), key=key)

    def observe_scope(self, key: tuple, refusal: tuple | None, ticket: int) -> None:
        with self._lock:
            _msgs("receipts_observe_scope", session_id=self._ensure_session_locked(),
                  scope_key=_scope_wire_key(key),
                  refusal=list(refusal) if refusal is not None else None,
                  ticket=int(ticket))

    def view(self) -> _ResidentSources:
        with self._lock:
            if self._session_id is None or self._epoch != _daemon_epoch():
                return _ResidentSources({}, {})
            snap = _msgs("receipts_snapshot_view", session_id=self._session_id)
            return _ResidentSources(snap.get("rows") or {}, snap.get("scopes") or {})

    def request_refresh(self, session) -> None:
        with self._lock:
            if self._refreshing:
                self._refresh_again = True
                return
            self._refreshing = True
        try:
            threading.Thread(target=self._refresh, args=(session,),
                             name='swarm-receipts-refresh', daemon=True).start()
        except Exception:
            with self._lock:
                self._refreshing = self._refresh_again = False
            logger.warning('Swarm receipt refresh did not start run=%s',
                           session.task_id, exc_info=True)

    def _refresh(self, session) -> None:
        while True:
            try:
                refresh_resident_receipts(session)
            except Exception:
                logger.warning('Swarm receipt refresh failed run=%s',
                               session.task_id, exc_info=True)
            with self._lock:
                if not self._refresh_again:
                    self._refreshing = False
                    return
                self._refresh_again = False


class _ResidentSources:
    def __init__(self, rows: dict, scopes: dict):
        self._rows, self._scopes = rows, scopes

    def validate_scope(self, binding: dict) -> None:
        from lib.swarm.run_messages import RunMessageError, scope_key
        held = self._scopes.get(_scope_wire_key(scope_key(binding)))
        if held is None:
            raise ResidentReceiptsUnread('No validation of this conversation scope is held')
        refusal = held.get("refusal")
        if refusal is not None:
            raise RunMessageError(refusal[0], refusal[1])

    def load(self, binding: dict) -> tuple[dict, int]:
        from lib.swarm.run_messages import RunMessageRepository
        repository = RunMessageRepository(binding)
        held = self._rows.get(repository.key)
        if held is None:
            raise ResidentReceiptsUnread('No read of this mailbox is held since it changed')
        return repository.decode(held.get("row"))


class _StoredSources:
    def __init__(self, resident: ResidentReceipts):
        self._resident = resident
        self._ticket = observation_ticket()

    def validate_scope(self, binding: dict) -> None:
        from lib.swarm.run_messages import RunMessageError, scope_key, validate_scope
        try:
            validate_scope(binding)
        except RunMessageError as error:
            self._resident.observe_scope(scope_key(binding), (error.code, str(error)), self._ticket)
            raise
        self._resident.observe_scope(scope_key(binding), None, self._ticket)

    def load(self, binding: dict) -> tuple[dict, int]:
        from lib.swarm.run_messages import RunMessageRepository
        repository = RunMessageRepository(binding)
        try:
            payload, revision = repository.load()
        except StorageError as error:
            if error.code == 'database_integrity':
                self._resident.forget_row(repository.key)
            raise
        self._resident.observe_row(
            repository.key, revision,
            {'value': payload, 'version': revision} if revision else None, self._ticket)
        return payload, revision


def _failure_signature(error: BaseException) -> str:
    signature = type(error).__name__
    code = getattr(error, 'code', None)
    if isinstance(code, str) and _ERROR_CODE.fullmatch(code):
        signature += ':' + code
    frame = error.__traceback__
    while frame is not None and frame.tb_next is not None:
        frame = frame.tb_next
    if frame is not None:
        origin = frame.tb_frame.f_code
        signature += f'@{os.path.basename(origin.co_filename)}:{origin.co_name}'
    return signature[:200]


def _report_snapshot_failure(run_id: str, signature: str, failed: int, total: int) -> None:
    now = time.monotonic()
    with _snapshot_failures_lock:
        suppressed = _msgs(
            "receipts_report_failure",
            log_id=_snapshot_failures.handle(),
            run_id=run_id,
            now=now,
            interval_s=float(_SNAPSHOT_FAILURE_LOG_INTERVAL_S),
            max_runs=int(_SNAPSHOT_FAILURE_LOG_RUNS),
        )
    if suppressed is None:
        return
    log_event(logger, logging.WARNING, 'swarm_receipt_snapshot_read_failed',
              'Swarm receipt snapshot read failed run=%s error=%s failed_targets=%d/%d '
              'suppressed_repeats=%d', run_id, signature, failed, total, suppressed,
              swarm_run_id=run_id, error=signature, failed_targets=failed,
              total_targets=total, suppressed_repeats=suppressed)


def _report_snapshot_success(run_id: str) -> None:
    now = time.monotonic()
    with _snapshot_failures_lock:
        suppressed = _msgs(
            "receipts_report_success",
            log_id=_snapshot_failures.handle(),
            run_id=run_id,
            now=now,
            interval_s=float(_SNAPSHOT_FAILURE_LOG_INTERVAL_S),
        )
    if suppressed:
        logger.info('Swarm receipt snapshot read recovered run=%s suppressed_repeats=%d',
                    run_id, suppressed)


def snapshot_receipts(session, agents: list[dict], specs: list) -> dict:
    snapshot, failures, total = _project_receipts(
        session, agents, specs, _StoredSources(session.resident_receipts))
    _report_snapshot_reads(session.task_id, failures, total)
    return snapshot


def resident_snapshot(session, agents: list[dict], specs: list) -> dict:
    resident = session.resident_receipts
    snapshot, _failures, _total = _project_receipts(session, agents, specs, resident.view())
    resident.request_refresh(session)
    return snapshot


def refresh_resident_receipts(session) -> None:
    if getattr(session, 'is_terminated', False):
        return
    with session._lock:
        specs = list(session.specs)
    _snapshot, failures, total = _project_receipts(
        session, [], specs, _StoredSources(session.resident_receipts))
    _report_snapshot_reads(session.task_id, failures, total)


def _report_snapshot_reads(run_id: str, failures: list[BaseException], total: int) -> None:
    if failures:
        _report_snapshot_failure(run_id, _failure_signature(failures[0]), len(failures), total)
    else:
        _report_snapshot_success(run_id)


def _project_receipts(session, agents: list[dict], specs: list, sources
                      ) -> tuple[dict, list[BaseException], int]:
    from lib.swarm.run_messages import binding_for, scope_key
    from lib.swarm.team_messages import coordinator_binding
    from lib.tasks_pkg.manager import task_user_id

    receipts, participants, versions = [], [], {}
    failures: list[BaseException] = []
    scope_verdicts: dict[tuple, BaseException | None] = {}
    agent_rows = {agent['id']: agent for agent in agents}
    targets = [(spec.id, spec.role, spec) for spec in specs]
    targets.append((session.task_id, 'Main agent', None))
    for agent_id, label, spec in targets:
        try:
            binding = (binding_for(session._parent_task_proxy, spec, session.inbox_key,
                                   run_id=session.task_id)
                       if spec is not None else coordinator_binding(session))
            if (binding['owner'] != session.user_id
                    or binding['conversationId'] != session.conv_id):
                raise ValueError('Snapshot owner does not match mailbox owner')
            key = scope_key(binding)
            if key not in scope_verdicts:
                try:
                    sources.validate_scope(binding)
                    scope_verdicts[key] = None
                except Exception as error:
                    logger.debug('Swarm snapshot scope rejected for %s: %s', agent_id, error)
                    scope_verdicts[key] = error
            if scope_verdicts[key] is not None:
                failures.append(scope_verdicts[key])
                continue
            payload, revision = sources.load(binding)
            agent = agent_rows.get(agent_id)
            child_task_id = None
            if spec is not None:
                child = getattr(session._agents.get(agent_id), '_child', None)
                if (isinstance(child, dict) and child.get('_swarmMessageBinding') == binding
                        and task_user_id(child) == binding['owner']
                        and str(child.get('_tenant_id') or '') == binding['tenant']
                        and isinstance(child.get('id'), str) and child['id']):
                    child_task_id = child['id']
            proj = _msgs(
                "project_mailbox_receipts",
                binding=binding,
                messages=payload['messages'],
                agent_id=agent_id,
                label=label,
                agent_status=agent['status'] if agent is not None else None,
                is_coordinator=spec is None,
                session_task_id=str(session.task_id),
                child_task_id=child_task_id,
                limits=LIMITS,
            )
            if not proj.get("ok"):
                raise ValueError(proj.get("message") or 'Invalid bounded receipt content')
            data = proj["data"]
            rows = data["rows"]
            participants.extend(data["participants"])
            receipts.extend(rows)
            versions[agent_id] = revision
            if agent is not None:
                agent['messageReceiptsVersion'] = revision
                agent['messageReceipts'] = rows
        except Exception as error:
            failures.append(error)
    return ({'messageReceipts': receipts, 'messageReceiptsVersions': versions,
             'messageReceiptsAvailable': not failures, 'messageParticipants': participants},
            failures, len(targets))

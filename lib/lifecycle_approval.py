"""lib/lifecycle_approval.py — Human-approval gate for server lifecycle actions (pure-Rust backed)."""

from __future__ import annotations

import json
import math
import os
import secrets
import socket
import sys
import time

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.json_store import (
    JsonStoreReadError,
    locked_path,
    read_json,
    update_json_atomic,
    write_json_atomic as write_json_atomic,  # historical test/debug seam
)
from lib.log import audit_log, get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

ACTIONS = ('restart', 'shutdown')

APPROVED_TTL_SEC = int(os.environ.get('TOFU_LIFECYCLE_APPROVED_TTL', '600') or 600)
PENDING_TTL_SEC = int(os.environ.get('TOFU_LIFECYCLE_PENDING_TTL', '1800') or 1800)
RESTART_COOLDOWN_SEC = int(os.environ.get('TOFU_LIFECYCLE_RESTART_COOLDOWN', '0') or 0)

_KEEP_RECORDS = 50
_APPROVALS_FILE = os.path.join(data_root(), 'lifecycle_approvals.json')
_STATE_FILE = os.path.join(data_root(), 'lifecycle_state.json')
_TERMINAL = ('consumed', 'denied', 'expired')

DELEGATION_SCOPES = (
    'restart', 'conversation_control', 'owner_settings', 'project_lifecycle',
    'project_repair', 'scheduler', 'lead_authority',
)
LEAD_KINDS = ('global_router', 'project_lead')
_SWITCH_SCOPES_BEFORE_COVERAGE = ('restart', 'conversation_control')
PROVENANCE_HUMAN_UI = 'human-ui'
PROVENANCE_TERMINAL = 'interactive-terminal'
PROVENANCE_ENVIRONMENT = 'environment-override'
PROVENANCE_DELEGATION = 'owner-delegation'
_HUMAN_CREDENTIALS = ('session', 'open-mode')
_BROWSER_EVIDENCE = ('fetch-metadata', 'origin')
_GRANTEE_FIELDS = frozenset({'kind', 'conversationId', 'bindingRevision', 'tenant'})
_REQUESTER_FIELDS = _GRANTEE_FIELDS | {'turnId', 'attemptId'}
_ACTION_STATUSES = ('accepted', 'restarting', 'completed', 'refused', 'failed')
_OPEN_NOTICE_STATES = ('pending', 'delivering')
_FINISHED_NOTICE_STATES = ('delivered', 'failed', 'undeliverable')
_NOTICE_FACTS = frozenset({
    'acceptedAt', 'interrupted', 'oldCode', 'preparation', 'failure', 'updatedAt',
    'readiness', 'peers', 'requesterProject',
})
_LIFECYCLE_PATTERNS = (
    'update/restart', 'update/shutdown', 'restart_15000.sh',
    'serverctl.py restart', 'supervisorctl restart',
    'perform_server_reexec', 'restart_server',
)


class DelegationRefused(PermissionError):
    """A typed refusal of an action under the owner's delegation; nothing ran."""

    execution_started = False

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def _la_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'JsonStoreReadError':
            raise JsonStoreReadError(exc.message) from None
        if exc.error_type == 'DelegationRefused':
            code, _, msg = exc.message.partition('|')
            raise DelegationRefused(code, msg or code) from None
        raise


def _now() -> float:
    return time.time()


def _document(data) -> dict:
    return dict(_la_call('la.validate_document', {'data': data}))


def _read_approvals():
    with locked_path(_APPROVALS_FILE):
        return read_json(_APPROVALS_FILE, default=None, strict=True)


def _load() -> list:
    try:
        return _document(_read_approvals())['records']
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] approval store read failed: %s', error)
        return []


def _sweep_expired(records: list, now: float) -> bool:
    res = _la_call('la.sweep_expired', {'data': {'records': records}, 'now': float(now)})
    records[:] = res['document']['records']
    return bool(res['changed'])


def _load_swept(now: float) -> list:
    outcome: dict = {}

    def _mut(cur):
        doc = _document(cur)
        records = doc['records']
        changed = _sweep_expired(records, now)
        outcome['records'] = records
        return doc if changed else None

    try:
        update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] approval expiry sweep failed: %s', error)
        return []
    return outcome.get('records') or []


def _public(rec: dict) -> dict:
    return dict(rec)


def _valid_timestamp(value) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(float(value))
    )


# ── request lifecycle ─────────────────────────────────────────────────

def record_restart_preparation(approval_id: str, progress: dict) -> None:
    now = _now()

    def update(current):
        res = _la_call('la.record_restart_preparation', {
            'data': current, 'approval_id': str(approval_id),
            'progress': dict(progress), 'now': float(now),
        })
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, update, default=None, strict=True)


def record_restart_outcome(approval_id: str, outcome: dict) -> None:
    now = _now()

    def update(current):
        res = _la_call('la.record_restart_outcome', {
            'data': current, 'approval_id': str(approval_id),
            'outcome': dict(outcome), 'now': float(now),
        })
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, update, default=None, strict=True)


def latest_restart_failure(*, since: float) -> dict | None:
    records = list_records(action='restart', status='consumed')
    return _la_call('la.latest_restart_failure', {'records': records, 'since': float(since)})


def create_request(action: str, origin: dict | None = None) -> dict:
    if action not in ACTIONS:
        raise ValueError(f'unknown lifecycle action: {action!r}')
    now = _now()
    rec_id = secrets.token_urlsafe(16)
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.create_request_mut', {
            'data': cur, 'record_id': rec_id, 'action': action,
            'origin': dict(origin or {}), 'now': float(now),
            'pending_ttl_sec': float(PENDING_TTL_SEC),
        })
        outcome['record'] = res['record']
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    rec = outcome['record']
    orig = rec['origin']
    logger.warning(
        '[Lifecycle] %s PENDING human approval (id=%s, ua=%.80s, peer=%s, conv=%s, force=%s, running=%s)',
        action, rec['id'][:8], orig.get('ua') or '-',
        orig.get('remote_addr') or '-', orig.get('conv_id') or '-',
        orig.get('force'), orig.get('running_tasks'),
    )
    audit_log(
        'lifecycle_approval_pending', approval_id=rec['id'], action=action,
        ua=orig.get('ua') or '', remote=orig.get('remote_addr') or '',
        conv_id=orig.get('conv_id') or '', force=bool(orig.get('force')),
        running_tasks=orig.get('running_tasks'),
    )
    return _public(rec)


def require_human_provenance(provenance) -> dict:
    return dict(_la_call('la.require_human_provenance', {'provenance': provenance}))


def provenance_assurance(provenance: dict) -> str:
    return str(_la_call('la.provenance_assurance', {'provenance': provenance}))


def decide(approval_id: str, approved: bool, *, provenance) -> dict | None:
    try:
        human = require_human_provenance(provenance)
    except PermissionError:
        audit_log('lifecycle_approval_decide_refused', approval_id=approval_id,
                  approved=approved, provenance=str(provenance)[:300])
        logger.warning('[Lifecycle] decide(%s) REFUSED: no human UI provenance',
                       str(approval_id)[:8])
        raise
    decided_by, decide_ua = 'ui', human['userAgent']
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.decide_mut', {
            'data': cur, 'approval_id': str(approval_id), 'approved': bool(approved),
            'human': human, 'now': float(now), 'approved_ttl_sec': float(APPROVED_TTL_SEC),
        })
        outcome['record'] = res['record']
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    rec = outcome.get('record')
    if rec is None:
        logger.warning('[Lifecycle] decide(%s, approved=%s) REJECTED — unknown/'
                       'terminal/expired id', approval_id[:8], approved)
        audit_log('lifecycle_approval_decide_rejected',
                  approval_id=approval_id, approved=approved)
        return None
    logger.warning(
        '[Lifecycle] %s %s by %s (id=%s, ua=%.80s)', rec['action'],
        'APPROVED' if approved else
        'REVOKED after approval' if rec.get('revoked_at') else 'DENIED',
        decided_by, approval_id[:8], decide_ua or '-',
    )
    audit_log(
        'lifecycle_approval_decided', approval_id=approval_id,
        action=rec['action'], approved=approved, decided_by=decided_by,
        decide_ua=decide_ua, credential=human['credential'],
        remote=human['remoteAddr'],
    )
    return _public(rec)


def get(approval_id: str) -> dict | None:
    for rec in _load_swept(_now()):
        if rec.get('id') == approval_id:
            return _public(rec)
    return None


def list_records(*, status: str | None = None, action: str | None = None,
                 limit: int = 50) -> list:
    records = _load_swept(_now())
    return list(_la_call('la.list_records', {
        'records': records, 'status': status, 'action': action, 'limit': int(limit),
    }))


def validate(approval_id: str, action: str) -> tuple:
    res = _la_call('la.validate_token', {
        'records': _load(), 'approval_id': str(approval_id),
        'action': str(action), 'now': float(_now()),
    })
    return bool(res['ok']), str(res['why'])


def consume(approval_id: str, action: str) -> tuple:
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.consume_mut', {
            'data': cur, 'approval_id': str(approval_id),
            'action': str(action), 'now': float(now),
        })
        outcome.update(ok=res['ok'], why=res['why'])
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    ok, why = bool(outcome.get('ok')), outcome.get('why') or ''
    if ok:
        audit_log('lifecycle_approval_consumed', approval_id=approval_id, action=action)
    else:
        audit_log('lifecycle_approval_consume_rejected',
                  approval_id=approval_id, action=action, reason=why)
    return ok, why


def consume_any(action: str) -> tuple:
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.consume_any_mut', {
            'data': cur, 'action': str(action), 'now': float(now),
        })
        outcome.update(ok=res['ok'], why=res['why'], id=res['id'])
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    ok = bool(outcome.get('ok'))
    if ok:
        audit_log('lifecycle_approval_consumed', approval_id=outcome.get('id'),
                  action=action, via='script-gate')
    else:
        audit_log('lifecycle_approval_consume_rejected', action=action,
                  reason=outcome.get('why'), via='script-gate')
    return ok, outcome.get('why') or '', outcome.get('id')


# ── restart cooldown (idempotency) ────────────────────────────────────

def _read_legacy_restart_stamp():
    try:
        data = read_json(_STATE_FILE, default=None, strict=True)
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] legacy cooldown state read failed: %s', error)
        return None
    return (data or {}).get('last_restart_at') if isinstance(data, dict) else None


def restart_cooldown_remaining(*, now: float | None = None) -> int:
    now = _now() if now is None else now
    approval_last = None
    try:
        document = _document(read_json(_APPROVALS_FILE, default=None, strict=True))
        approval_last = document.get('last_restart_at')
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] approval cooldown read failed: %s', error)
    return int(_la_call('la.cooldown_remaining', {
        'approval_last': approval_last,
        'legacy_last': _read_legacy_restart_stamp(),
        'now': float(now),
        'cooldown_sec': float(RESTART_COOLDOWN_SEC),
    }))


def _read_last_restart_pid():
    try:
        document = _document(read_json(_APPROVALS_FILE, default=None, strict=True))
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] restart pid read failed: %s', error)
        return None
    raw = document.get('last_restart_pid')
    try:
        pid = int(raw)
    except (TypeError, ValueError):
        return None
    return pid if pid > 0 else None


def restart_pending_on_this_process(*, now: float | None = None) -> bool:
    if restart_cooldown_remaining(now=now) <= 0:
        return False
    pid = _read_last_restart_pid()
    return pid is not None and pid == os.getpid()


def _mirror_restart_stamp(now: float) -> None:
    def _mut(cur):
        if cur is not None and not isinstance(cur, dict):
            raise JsonStoreReadError('legacy lifecycle cooldown state has invalid shape')
        document = dict(cur or {})
        previous = document.get('last_restart_at')
        if not _valid_timestamp(previous) or previous < now:
            document['last_restart_at'] = now
        return document

    try:
        update_json_atomic(_STATE_FILE, _mut, default=None, strict=True)
    except (JsonStoreReadError, OSError, ValueError) as error:
        logger.warning('[Lifecycle] cooldown mirror stamp failed: %s', error)


def stamp_restart(*, now: float | None = None) -> None:
    now = _now() if now is None else now
    pid = os.getpid()

    def _mut(cur):
        return _la_call('la.stamp_restart_mut', {'data': cur, 'now': float(now), 'pid': pid})

    try:
        update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    except (JsonStoreReadError, OSError, ValueError) as error:
        logger.warning('[Lifecycle] cooldown authority stamp failed: %s', error)
    _mirror_restart_stamp(now)


def _mirror_restart_rollback() -> None:
    def _mut(cur):
        if cur is not None and not isinstance(cur, dict):
            raise JsonStoreReadError('legacy lifecycle cooldown state has invalid shape')
        document = dict(cur or {})
        document.pop('last_restart_at', None)
        return document

    try:
        update_json_atomic(_STATE_FILE, _mut, default=None, strict=True)
    except (JsonStoreReadError, OSError, ValueError) as error:
        logger.warning('[Lifecycle] cooldown mirror rollback failed: %s', error)


def rollback_restart_stamp(*, pid: int) -> bool:
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.rollback_restart_stamp_mut', {'data': cur, 'pid': int(pid)})
        outcome['rolled_back'] = res['rolled_back']
        return res['document']

    try:
        update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    except (JsonStoreReadError, OSError, ValueError) as error:
        logger.warning('[Lifecycle] restart stamp rollback failed: %s', error)
        return False
    rolled_back = bool(outcome.get('rolled_back'))
    if rolled_back:
        _mirror_restart_rollback()
        audit_log('lifecycle_restart_stamp_rolled_back', pid=int(pid))
    return rolled_back


def consume_restart(approval_id: str, *, now: float | None = None,
                    notice: dict | None = None) -> tuple:
    now = _now() if now is None else now
    legacy_last = _read_legacy_restart_stamp()
    pid = os.getpid()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.consume_restart_mut', {
            'data': cur, 'approval_id': str(approval_id), 'now': float(now), 'pid': pid,
            'cooldown_sec': float(RESTART_COOLDOWN_SEC), 'legacy_last': legacy_last,
            'notice': dict(notice) if notice is not None else None,
        })
        outcome.update(ok=res['ok'], why=res['why'], remaining=res['remaining'])
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    ok = bool(outcome.get('ok'))
    why = outcome.get('why') or ''
    remaining = int(outcome.get('remaining') or 0)
    if ok:
        _mirror_restart_stamp(now)
        audit_log('lifecycle_approval_consumed', approval_id=approval_id,
                  action='restart', cooldown_started=True)
    else:
        audit_log('lifecycle_approval_consume_rejected',
                  approval_id=approval_id, action='restart', reason=why,
                  cooldown_remaining=remaining)
    return ok, why, remaining


# ── operator passes ───────────────────────────────────────────────────

def record_operator_pass(action: str, provenance: dict) -> dict:
    now = _now()
    rec_id = secrets.token_urlsafe(16)
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.record_operator_pass_mut', {
            'data': cur, 'record_id': rec_id, 'action': str(action),
            'provenance': provenance, 'now': float(now),
        })
        outcome['record'] = res['record']
        return res['document']

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    rec = outcome['record']
    kind = provenance.get('kind')
    audit_log(
        'lifecycle_operator_pass', approval_id=rec['id'], action=action, provenance=kind,
        **{k: provenance.get(k) for k in ('variable', 'pid', 'ppid', 'user', 'tty')
           if provenance.get(k) is not None},
    )
    return _public(rec)


# ── owner delegation & restart admission ──────────────────────────────

def _owner_key(owner) -> str:
    from lib.identity import require_user_id
    return str(require_user_id(owner, context='owner delegation'))


def _router_identity(value, fields: frozenset, what: str, *, kinds=('global_router',)) -> dict:
    return dict(_la_call('la.validate_router_identity', {
        'value': value, 'is_requester': fields == _REQUESTER_FIELDS,
        'what': what, 'kinds': list(kinds),
    }))


def _history_file() -> str:
    return os.path.splitext(_APPROVALS_FILE)[0] + '.delegated-history.jsonl'


def _archive_actions(records: list) -> None:
    if not records:
        return
    lines = ''.join(
        json.dumps(record, ensure_ascii=False, sort_keys=True, separators=(',', ':')) + '\n'
        for record in records
    )
    descriptor = os.open(_history_file(), os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(descriptor, lines.encode('utf-8'))
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def delegation_coverage(record: dict) -> str:
    return str(_la_call('la.delegation_coverage', {'record': record}))


def covered_scopes(record: dict) -> list:
    return list(_la_call('la.covered_scopes', {'record': record}))


def _read_document() -> dict:
    try:
        return _document(_read_approvals())
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] delegation store read failed: %s', error)
        raise DelegationRefused('owner_delegation_unavailable',
                                'The approval store could not be read; nothing ran') from error


def delegation(owner) -> dict:
    owner_int = int(_owner_key(owner))
    return dict(_la_call('la.delegation_view', {'data': _read_document(), 'owner': owner_int}))


def set_delegation(owner, granted: bool, *, grantee: dict | None, provenance) -> dict:
    key = _owner_key(owner)
    owner_int = int(key)
    if granted:
        try:
            actor = require_human_provenance(provenance)
            if actor['ownerUserId'] != owner_int:
                raise PermissionError('human_approval_required: only the owner can grant their delegation')
        except PermissionError:
            audit_log('owner_delegation_grant_refused', owner=owner_int, provenance=str(provenance)[:300])
            raise
        grantee = _router_identity(grantee, _GRANTEE_FIELDS, 'grantee')
    else:
        if not isinstance(provenance, dict) or not isinstance(provenance.get('kind'), str):
            raise ValueError('Revocation records who revoked it')
        actor, grantee = dict(provenance), None
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.set_delegation_mut', {
            'data': cur, 'owner': owner_int, 'granted': bool(granted),
            'grantee': grantee, 'actor': actor, 'now': float(now),
        })
        outcome['record'] = res['record']
        outcome['changed'] = res['changed']
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    record = outcome['record']
    if outcome['changed']:
        audit_log(
            'owner_delegation_granted' if granted else 'owner_delegation_revoked',
            owner=owner_int, revision=record['revision'], coverage=record['coverage'],
            scopes=','.join(record['scopes']),
            router=(record.get('grantee') or {}).get('conversationId') or '',
            provenance=actor.get('kind'), credential=actor.get('credential') or '',
            assurance=record.get('assurance') or '',
            ua=actor.get('userAgent') or '', remote=actor.get('remoteAddr') or '',
        )
        logger.warning('[Lifecycle] owner delegation %s (owner=%s, revision=%s)',
                       'GRANTED' if granted else 'REVOKED', key, record['revision'])
    return record


def check_delegation(owner, requester: dict, scope: str) -> dict:
    owner_int = int(_owner_key(owner))
    requester = _router_identity(requester, _REQUESTER_FIELDS, 'requester', kinds=LEAD_KINDS)
    res = _la_call('la.check_delegation_doc', {
        'data': _read_document(), 'owner': owner_int, 'scope': str(scope),
    })
    if not res['ok']:
        refusal = DelegationRefused(res['code'], res['message'])
        audit_log('owner_delegation_refused', owner=owner_int, scope=scope, code=refusal.code,
                  router=requester['conversationId'], turn=requester.get('turnId') or '')
        raise refusal
    return dict(res['grant'])


def delegated_action_id(owner, requester: dict, scope: str, key: str) -> str:
    return str(_la_call('la.delegated_action_id', {
        'owner': int(_owner_key(owner)), 'conv_id': str(requester['conversationId']),
        'scope': str(scope), 'key': str(key),
    }))


def _manager_project() -> str:
    return os.environ.get('TOFU_PROJECT_PATH') or os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def manager_restart_outcome(accepted: float) -> dict:
    from server_manager import read_restart_outcome
    outcome = read_restart_outcome(_manager_project())
    stamp = outcome.get('settledAt') if _valid_timestamp(outcome.get('settledAt')) else outcome.get('startedAt')
    return outcome if _valid_timestamp(stamp) and stamp >= accepted else {}


def latest_restart_recovery() -> dict | None:
    from server_manager import read_restart_outcome
    recovery = read_restart_outcome(_manager_project()).get('recovery')
    if not isinstance(recovery, dict):
        return None
    return {k: recovery.get(k) for k in ('at', 'attempt', 'action', 'cause', 'rolledBack', 'restoredAt')}


def _manager_worker_served_since(moment: float) -> bool:
    from server_manager import MANAGER_STATE_FILE
    try:
        state = read_json(os.path.join(_manager_project(), 'data', MANAGER_STATE_FILE), default=None, strict=True)
    except JsonStoreReadError:
        return False
    ready = state.get('workerReadyLoggedAt') if isinstance(state, dict) else None
    return _valid_timestamp(ready) and ready >= moment


def observed_restart(accepted: float) -> dict | None:
    from lib import boot_identity
    if not _valid_timestamp(accepted):
        return None
    outcome = manager_restart_outcome(accepted)
    served = (
        outcome.get('outcome') == 'spawned'
        and _valid_timestamp(outcome.get('settledAt'))
        and _manager_worker_served_since(outcome['settledAt'])
    )
    return _la_call('la.observed_restart', {
        'accepted': accepted, 'outcome': outcome,
        'boot_ts': float(boot_identity.BOOT_TS), 'boot_id': str(boot_identity.BOOT_ID),
        'worker_served_since': bool(served),
    })


def _observed(record: dict) -> dict:
    accepted = record.get('acceptedAt')
    if record.get('status') != 'restarting' or not _valid_timestamp(accepted):
        return record
    outcome = observed_restart(accepted)
    if outcome is None:
        return record
    return {
        **record, 'status': outcome['status'],
        'code': outcome['code'] or record.get('code'),
        'detail': outcome['detail'],
    }


def _record_lead_audit(record: dict, *, action: str | None = None, source: str | None = None) -> None:
    from lib.logging_pkg import lead_audit
    target = record.get('target') or {}
    trigger = {k: v for k, v in (record.get('trigger') or {}).items() if k != 'text'}
    if source:
        trigger['source'] = source
    lead_audit.record('owner_delegation_action', {
        'actionId': record.get('id'), 'scope': record.get('scope'),
        'action': action or target.get('action') or target.get('kind'),
        'actor': (record.get('requester') or {}).get('conversationId'),
        'actorTurn': (record.get('requester') or {}).get('turnId'),
        'trigger': trigger, 'target': target, 'grantRevision': record.get('grantRevision'),
        'outcome': record.get('status'), 'code': record.get('code'), 'detail': record.get('detail'),
    })


def _holder() -> dict:
    return {'host': socket.gethostname(), 'pid': os.getpid()}


def _holder_alive(holder) -> bool:
    if not isinstance(holder, dict) or not isinstance(holder.get('pid'), int):
        return False
    if holder.get('host') != socket.gethostname():
        return True
    try:
        os.kill(holder['pid'], 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _probe_restart_holders(document: dict) -> tuple[list[str], list[str]]:
    alive: list[str] = []
    restarting: list[str] = []
    actions = document.get('delegatedActions') if isinstance(document, dict) else None
    if not isinstance(actions, list):
        return alive, restarting
    for rec in actions:
        if not isinstance(rec, dict) or rec.get('scope') != 'restart':
            continue
        rid = str(rec.get('id') or '')
        if rec.get('status') == 'accepted' and _holder_alive(rec.get('holder')):
            alive.append(rid)
        elif rec.get('status') == 'restarting' and _observed(dict(rec))['status'] == 'restarting':
            restarting.append(rid)
    return alive, restarting


def delegated_action(owner, action_id: str) -> dict | None:
    key = int(_owner_key(owner))
    doc = _read_document()
    actions = doc.get('delegatedActions') or []
    if not isinstance(actions, list) or any(not isinstance(i, dict) for i in actions):
        raise JsonStoreReadError('lifecycle delegated action store has invalid shape')
    for record in actions:
        if record.get('id') == action_id and record.get('owner') == key:
            return _observed(dict(record))
    return None


def delegated_actions(owner) -> list:
    key = int(_owner_key(owner))
    doc = _read_document()
    actions = doc.get('delegatedActions') or []
    if not isinstance(actions, list) or any(not isinstance(i, dict) for i in actions):
        raise JsonStoreReadError('lifecycle delegated action store has invalid shape')
    records = [_observed(dict(r)) for r in actions if r.get('owner') == key]
    return list(_la_call('la.filter_and_sort_actions', {'records': records}))


def delegated_action_history(owner, *, requester: str | None = None, scope: str | None = None,
                             status: str | None = None, since: float | None = None) -> list:
    key = int(_owner_key(owner))
    hist_text = None
    try:
        with open(_history_file(), encoding='utf-8') as fh:
            hist_text = fh.read()
    except FileNotFoundError:
        pass
    doc = _read_document()
    actions = doc.get('delegatedActions') or []
    if not isinstance(actions, list) or any(not isinstance(i, dict) for i in actions):
        raise JsonStoreReadError('lifecycle delegated action store has invalid shape')
    merged = _la_call('la.parse_and_merge_history', {
        'history_text': hist_text, 'doc_actions': actions, 'owner': key,
    })
    observed_rows = [_observed(rec) for rec in merged]
    return list(_la_call('la.filter_and_sort_actions', {
        'records': observed_rows, 'requester': requester, 'scope': scope,
        'status': status, 'since': since,
    }))


def check_restart_admission(owner) -> None:
    doc = _read_document()
    alive, restarting = _probe_restart_holders(doc)
    refusal = _la_call('la.check_restart_admission', {
        'data': doc, 'owner': int(_owner_key(owner)), 'now': float(_now()),
        'alive_holders': alive, 'restarting_ids': restarting,
    })
    if refusal is not None:
        raise DelegationRefused(refusal['code'], refusal['message'])


def restart_blackouts(owner, *, now: float | None = None) -> list:
    moment = _now() if now is None else now
    return list(_la_call('la.restart_blackouts', {
        'data': _read_document(), 'owner': int(_owner_key(owner)), 'now': float(moment),
    }))


def set_restart_blackouts(owner, windows: list, *, declared_by: dict) -> list:
    now = _now()
    stored = list(_la_call('la.parse_blackouts', {
        'windows': windows, 'declared_by': declared_by, 'now': float(now),
    }))
    owner_key = _owner_key(owner)

    def _mut(cur):
        document = _document(cur)
        bw = document.setdefault('restartBlackouts', {})
        if not isinstance(bw, dict) or any(not isinstance(v, list) for v in bw.values()):
            raise JsonStoreReadError('lifecycle restart blackout store has invalid shape')
        bw[owner_key] = stored
        return document

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    audit_log(
        'owner_restart_blackouts_set', owner=int(owner_key),
        windows=[{k: w[k] for k in ('start', 'end', 'reason')} for w in stored],
        declared_by=declared_by,
    )
    return [dict(w) for w in stored]


def begin_delegated_action(owner, requester: dict, *, scope: str, key: str, reason: str,
                           trigger: dict, target: dict, trigger_source: str | None = None) -> tuple[dict, bool]:
    owner_int = int(_owner_key(owner))
    requester = _router_identity(requester, _REQUESTER_FIELDS, 'requester', kinds=LEAD_KINDS)
    action_id = delegated_action_id(owner, requester, scope, key)
    now = _now()
    holder = _holder()
    outcome: dict = {}

    def _mut(cur):
        alive, restarting = _probe_restart_holders(cur) if scope == 'restart' else ([], [])
        res = _la_call('la.begin_delegated_action_mut', {
            'data': cur, 'owner': owner_int, 'action_id': action_id,
            'requester': requester, 'scope': str(scope), 'reason': str(reason),
            'trigger': trigger, 'target': target, 'now': float(now),
            'holder': holder, 'alive_holders': alive, 'restarting_ids': restarting,
        })
        outcome.clear()
        outcome.update(res)
        if res.get('to_archive'):
            _archive_actions(res['to_archive'])
        return res['document'] if res.get('changed') else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    for lost in outcome.get('lost') or ():
        audit_log('owner_delegation_action_settled', action_id=lost['id'], status=lost['status'],
                  code=lost['code'], detail=lost['detail'], action='')
        _record_lead_audit(lost)
    if outcome.get('refusal'):
        ref = outcome['refusal']
        audit_log('owner_delegation_refused', owner=owner_int, scope=scope,
                  code=ref['code'], router=requester['conversationId'],
                  turn=requester.get('turnId') or '')
        raise DelegationRefused(ref['code'], ref['message'])
    record = outcome['record']
    if not outcome.get('replayed'):
        audit_log(
            'owner_delegation_action', action_id=action_id, owner=owner_int, scope=scope,
            router=requester['conversationId'], turn=requester.get('turnId') or '',
            trigger=(trigger or {}).get('kind') or '', target=target,
            reason=reason, grant_revision=record['grantRevision'],
        )
        _record_lead_audit(record, source=trigger_source)
    return record, bool(outcome.get('replayed'))


def record_delegated_refusal(owner, requester: dict, *, scope: str, reason: str, trigger: dict | None,
                             target: dict, code: str, detail: str) -> dict | None:
    owner_int = int(_owner_key(owner))
    requester = _router_identity(requester, _REQUESTER_FIELDS, 'requester', kinds=LEAD_KINDS)
    now = _now()
    action_id = 'od-' + secrets.token_hex(16)
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.record_delegated_refusal_mut', {
            'data': cur, 'owner': owner_int, 'action_id': action_id,
            'requester': requester, 'scope': str(scope), 'reason': str(reason),
            'trigger': trigger, 'target': target, 'code': str(code),
            'detail': str(detail), 'now': float(now),
        })
        outcome.update(res)
        if res.get('to_archive'):
            _archive_actions(res['to_archive'])
        return res['document'] if res.get('changed') else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    audit_log('owner_delegation_refused', owner=owner_int, scope=scope, code=code,
              router=requester['conversationId'], turn=requester.get('turnId') or '',
              detail=detail)
    if outcome.get('record'):
        _record_lead_audit(outcome['record'])
    return outcome.get('record')


def settle_delegated_action(owner, action_id: str, *, status: str, code: str | None = None,
                            detail: str | None = None, from_status: str | None = None,
                            action: str | None = None) -> dict | None:
    if status not in _ACTION_STATUSES:
        raise ValueError(f'unknown delegated action status: {status!r}')
    owner_int = int(_owner_key(owner))
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.settle_delegated_action_mut', {
            'data': cur, 'owner': owner_int, 'action_id': str(action_id),
            'status': str(status), 'code': code, 'detail': detail,
            'from_status': from_status, 'now': float(now),
        })
        outcome.update(res)
        return res['document'] if res.get('changed') else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    record = outcome.get('record')
    if not outcome.get('changed'):
        return record
    audit_log('owner_delegation_action_settled', action_id=action_id, status=status,
              code=code or '', detail=detail or '', action=action or '')
    _record_lead_audit(record, action=action)
    return record


def accept_delegated_restart(owner, action_id: str, requester: dict, *,
                             interrupted: list | tuple = (), old_code: dict | None = None,
                             preparation: dict | None = None) -> dict:
    owner_int = int(_owner_key(owner))
    requester = _router_identity(requester, _REQUESTER_FIELDS, 'requester', kinds=LEAD_KINDS)
    legacy_last = _read_legacy_restart_stamp()
    now = _now()
    pid = os.getpid()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.accept_delegated_restart_mut', {
            'data': cur, 'owner': owner_int, 'action_id': str(action_id),
            'interrupted': [str(item) for item in interrupted],
            'old_code': old_code, 'preparation': preparation,
            'now': float(now), 'pid': pid,
            'cooldown_sec': float(RESTART_COOLDOWN_SEC), 'legacy_last': legacy_last,
        })
        outcome.clear()
        outcome.update(res)
        return res['document'] if res.get('changed') else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    if not outcome.get('found'):
        raise DelegationRefused('owner_delegation_action_unknown', 'Unknown delegated restart')
    record = outcome['record']
    if outcome.get('accepted'):
        _mirror_restart_stamp(now)
        audit_log(
            'owner_delegation_restart_accepted', action_id=action_id, owner=owner_int,
            router=requester['conversationId'], turn=requester.get('turnId') or '',
            grant_revision=record.get('grantRevision'), cooldown_started=True,
            interrupted=len(record.get('interrupted') or ()),
        )
    else:
        audit_log('owner_delegation_restart_refused', action_id=action_id, owner=owner_int,
                  code=record.get('code') or '', status=record.get('status'))
    return record


# ── restart-complete notices ──────────────────────────────────────────

def restart_notices(*, states: tuple = _OPEN_NOTICE_STATES) -> list:
    try:
        return list(_la_call('la.restart_notices_filter', {
            'data': _read_approvals(), 'states': list(states),
        }))
    except JsonStoreReadError as error:
        logger.warning('[Lifecycle] restart notice store read failed: %s', error)
        return []


def note_restart_notice(restart_id: str, **facts) -> dict | None:
    now = _now()
    outcome: dict = {}

    def _mut(cur):
        res = _la_call('la.note_restart_notice_mut', {
            'data': cur, 'restart_id': str(restart_id), 'facts': facts, 'now': float(now),
        })
        outcome['record'] = res['record']
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    return outcome.get('record')


def claim_restart_notice(restart_id: str, *, outcome: dict, text: str, conversation_id: str,
                         command_id: str) -> dict | None:
    now = _now()
    result: dict = {}

    def _mut(cur):
        res = _la_call('la.claim_restart_notice_mut', {
            'data': cur, 'restart_id': str(restart_id), 'outcome': dict(outcome),
            'text': str(text), 'conversation_id': str(conversation_id),
            'command_id': str(command_id), 'now': float(now),
        })
        result['record'] = res['record']
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    return result.get('record')


def finish_restart_notice(restart_id: str, *, state: str, disposition: str | None = None,
                          outcome: dict | None = None) -> dict | None:
    if state not in _FINISHED_NOTICE_STATES:
        raise ValueError(f'unknown restart notice state: {state!r}')
    now = _now()
    result: dict = {}

    def _mut(cur):
        res = _la_call('la.finish_restart_notice_mut', {
            'data': cur, 'restart_id': str(restart_id), 'state': str(state),
            'disposition': disposition,
            'outcome': dict(outcome) if outcome is not None else None,
            'now': float(now),
        })
        result.update(record=res['record'], changed=res['changed'])
        return res['document'] if res['changed'] else None

    update_json_atomic(_APPROVALS_FILE, _mut, default=None, strict=True)
    record = result.get('record')
    if result.get('changed'):
        audit_log(
            'restart_notice_finished', restart_id=restart_id, state=state,
            disposition=disposition or '', owner=record.get('owner'),
            conversation=record.get('conversationId') or '',
            outcome=(record.get('outcome') or {}).get('status') or '',
        )
    return record


# ── restart-class call detector ───────────────────────────────────────

def detect_lifecycle_calls(toolrounds: list | None) -> list:
    if not isinstance(toolrounds, list) or not toolrounds:
        return []
    safe_rounds = []
    for rnd in toolrounds:
        try:
            json.dumps(rnd, ensure_ascii=False)
            safe_rounds.append(rnd)
        except (TypeError, ValueError) as e:
            logger.debug('[Lifecycle] toolround not JSON-serializable (%s) — skipped', e)
    return list(_la_call('la.detect_lifecycle_calls', {'toolrounds': safe_rounds}))


# ── CLI: shell-script gate ────────────────────────────────────────────

def _script_gate(action: str) -> int:
    ok, why, _aid = consume_any(action)
    if ok:
        print(f'[lifecycle-gate] approved {action} token consumed — proceeding.')
        return 0
    print('════════════════════════════════════════════════════════════════')
    print(f'[lifecycle-gate] REFUSING: no valid human-approved {action} token ({why}).')
    print('       Restarting/shutting down a LIVE server requires HUMAN approval:')
    print('       open the Tofu UI → Settings → 更新 (Update) → approve the pending')
    print(f'       {action} request, then re-run this script.')
    print('       (Interactive terminals confirm by typing instead; recovery with')
    print('        no live server on the port is never gated.)')
    print('════════════════════════════════════════════════════════════════')
    return 3


def main(argv: list) -> int:
    args = list(argv[1:])
    if args and args[0] == '--script-gate':
        action = args[1] if len(args) > 1 else 'restart'
        if action not in ACTIONS:
            print(f'[lifecycle-gate] unknown action {action!r} (want one of {ACTIONS})')
            return 3
        return _script_gate(action)
    print('usage: python -m lib.lifecycle_approval --script-gate [restart|shutdown]')
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv))


__all__ = [
    'ACTIONS', 'APPROVED_TTL_SEC', 'PENDING_TTL_SEC', 'RESTART_COOLDOWN_SEC',
    'DELEGATION_SCOPES', 'DelegationRefused', 'LEAD_KINDS', 'PROVENANCE_DELEGATION',
    'PROVENANCE_ENVIRONMENT', 'PROVENANCE_HUMAN_UI', 'PROVENANCE_TERMINAL',
    'create_request', 'decide', 'get', 'list_records', 'validate', 'consume',
    'restart_cooldown_remaining', 'restart_pending_on_this_process',
    'stamp_restart', 'rollback_restart_stamp', 'consume_restart',
    'detect_lifecycle_calls', 'consume_any', 'record_operator_pass', 'require_human_provenance',
    'provenance_assurance',
    'delegation', 'delegation_coverage', 'covered_scopes', 'set_delegation', 'check_delegation',
    'delegated_action_id', 'delegated_action',
    'delegated_actions', 'delegated_action_history', 'begin_delegated_action',
    'record_delegated_refusal', 'settle_delegated_action', 'accept_delegated_restart',
    'manager_restart_outcome', 'latest_restart_recovery', 'observed_restart',
    'restart_notices', 'note_restart_notice', 'claim_restart_notice', 'finish_restart_notice',
]

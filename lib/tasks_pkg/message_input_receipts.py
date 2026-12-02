"""Exact mailbox carrier witnesses for the final physical provider attempt.

Pure witness extraction, partitioning, body scanning, consumption tracking,
diagnostic formatting, and history detachment run single-path in Rust
(`tofu-tasks-core::delivery_and_events`).
"""
from __future__ import annotations

from collections.abc import Mapping

from lib.agent_core.context_errors import MessageInputScopeError
from lib.llm.llm_errors import AbortedError
from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.round_prep_timing import round_prep_lap, round_prep_step

logger = get_logger(__name__)

DISPATCH_ROUND_FIELD = '_messageInputDispatchRound'
_CONSUMED_FIELD = '_messageInputConsumedWitnesses'


def diagnostic_id(value):
    """Log only bounded opaque identifiers, never arbitrary strings or objects."""
    if not isinstance(value, str):
        return '-'
    return str(_bridge.call('delivery_and_events.diagnostic_id', {'value': value}))


class _CarrierScopeError(PermissionError):
    def __init__(self, category, message):
        super().__init__(message)
        self.category = category


def _log_scope_rejection(task, error):
    from lib.conversations.project_messages import ProjectMessageError
    from lib.swarm.run_messages import RunMessageError
    from lib.agent_core.storage_errors import StorageError

    binding = task.get('_swarmMessageBinding')
    binding = binding if isinstance(binding, dict) else {}
    owner = task.get('_userId')
    run = None
    if isinstance(error, (RunMessageError, _CarrierScopeError)):
        category = error.category
        if isinstance(error, RunMessageError) or category.startswith('swarm_'):
            run = binding.get('swarmRunId')
    elif isinstance(error, ProjectMessageError):
        category = 'project_scope_or_sender'
    elif isinstance(error, StorageError):
        category = 'storage_error'
    else:
        category = 'unexpected_validation_error'
    logger.warning('Mailbox input rejected category=%s', diagnostic_id(category),
                   extra={'tofu_event_name': 'mailbox_input_rejection',
                          'tofu_event_fields': {**mailbox_log_fields(owner, task.get('convId'), run),
                                                'attempt_id': diagnostic_id(task.get('_attemptId'))}})


def mailbox_log_fields(owner, conversation, run):
    owner_val = owner if type(owner) is int and 0 < owner < 2**63 else None
    return _bridge.call(
        'delivery_and_events.mailbox_log_fields',
        {
            'owner': owner_val,
            'conversation': conversation if isinstance(conversation, str) else None,
            'run': run if isinstance(run, str) else None,
        },
    )


def historical_swarm_context(messages: list[dict], *, binding=None) -> list[dict]:
    """Detach trusted restored history without transferring run receipt rights."""
    return list(_bridge.call(
        'delivery_and_events.historical_swarm_context',
        {'messages': list(messages), 'has_binding': binding is not None},
    ))


def _partition(task: dict) -> tuple[list, list]:
    """(carriers to scan, consumed carriers carried without a scan)."""
    witnesses = task.get('_messageInputWitnesses') or []
    consumed = task.get(_CONSUMED_FIELD)
    if not consumed:
        return list(witnesses), []
    attempt = task.get('_projectMessageAttempt')
    pending_project = list((attempt or {}).get('ids') or ()) if isinstance(attempt, Mapping) else []
    pending_swarm = list(task.get('_swarmMessageAttemptIds') or ())
    res = _bridge.call(
        'delivery_and_events.partition_witnesses',
        {
            'witnesses': list(witnesses),
            'consumed_sigs': sorted(consumed),
            'pending_project': pending_project,
            'pending_swarm': pending_swarm,
        },
        sanitize=True,
    )
    return res['scan'], res['carried']


def _record_consumed(task: dict, found: list, verified: dict) -> None:
    witnesses = task.get('_messageInputWitnesses') or []
    prev = task.get(_CONSUMED_FIELD) or set()
    updated = _bridge.call(
        'delivery_and_events.record_consumed_sigs',
        {
            'witnesses': list(witnesses),
            'prev_consumed': sorted(prev),
            'found': list(found),
            'verified': {
                'swarm': list(verified.get('swarm') or ()),
                'project': list(verified.get('project') or ()),
            },
        },
        sanitize=True,
    )
    task[_CONSUMED_FIELD] = set(updated)


def _validate_input_scope(task: dict, matches: dict) -> None:
    try:
        validate_matches(task, matches)
    except (AbortedError, MessageInputScopeError):
        raise
    except Exception as error:
        _log_scope_rejection(task, error)
        raise MessageInputScopeError('Mailbox input scope is no longer available') from error


class _ReceiptLease:
    """Decorate the existing physical-attempt lease, never authorize a route."""

    def __init__(self, admission, delegate, max_output_tokens):
        self.admission = admission
        self.delegate = delegate
        self.max_output_tokens = (delegate.max_output_tokens if delegate is not None
                                  else max_output_tokens)
        self._dispatched = False

    @property
    def dispatched(self):
        return self.delegate.dispatched if self.delegate is not None else self._dispatched

    def mark_dispatched(self):
        if self.delegate is not None:
            self.delegate.mark_dispatched()
        self._dispatched = True

    def prepare_input(self, body):
        self.admission.matches = None
        from lib.tasks_pkg.context_dependencies import observe_wire
        try:
            observe_wire(
                self.admission.task,
                [{'role': 'user', 'content': text} for text in _strings(body)]
                if self.admission.task.get('_workingFactDependencyPending') else None,
            )
        except PermissionError as error:
            raise MessageInputScopeError('Working fact input scope is no longer available') from error
        matches, _found = _scan(self.admission.task, body)
        _validate_input_scope(self.admission.task, matches)
        if self.delegate is not None:
            prepare = getattr(self.delegate, 'prepare_input', None)
            if callable(prepare):
                prepare(body)
        self.admission.matches = matches

    def confirm_input(self, *, successful):
        if not successful:
            from lib.tasks_pkg.context_dependencies import observe_wire
            observe_wire(self.admission.task, None)
        if self.delegate is not None:
            confirm = getattr(self.delegate, 'confirm_input', None)
            if callable(confirm):
                confirm(successful=successful)

    def note_provider_refusal(self):
        note = getattr(self.delegate, 'note_provider_refusal', None)
        if callable(note):
            note()

    def settle(self, usage=None, *, unsent=False):
        if self.delegate is not None:
            self.delegate.settle(usage, unsent=unsent)


class ReceiptAdmission:
    """Request-local observer composed at the canonical prepared-input seam."""

    def __init__(self, task, budget_admit):
        self.task = task
        self.budget_admit = budget_admit
        self.matches = None

    def __call__(self, **counts):
        delegate = self.budget_admit(**counts) if self.budget_admit is not None else None
        return _ReceiptLease(self, delegate, counts['max_output_tokens'])


def receipt_admission(task: dict, budget_admit):
    if not task.get('_messageInputWitnesses') and not task.get('_workingFactDependencyPending'):
        return None
    return ReceiptAdmission(task, budget_admit)


def remember(task: dict, messages: list[dict]) -> None:
    task['_messageInputWitnesses'] = _bridge.call(
        'delivery_and_events.remember_witnesses',
        {'messages': list(messages)},
        sanitize=True,
    )


def _strings(value):
    return list(_bridge.call(
        'delivery_and_events.extract_body_strings',
        {'body': value},
        sanitize=True,
    ))


def _scan(task: dict, body: dict) -> tuple[dict, list]:
    """(matched IDs, carriers found) among the carriers that need a scan."""
    scan, _carried = _partition(task)
    if not scan:
        return {'swarm': [], 'project': []}, []
    res = _bridge.call(
        'delivery_and_events.scan_body_witnesses',
        {'scan': scan, 'body': body},
        sanitize=True,
    )
    return res['matched'], res['found']


def matched_ids(task: dict, body: dict) -> dict:
    return _scan(task, body)[0]


def _carriers_by_id(witnesses: list) -> dict:
    index = {}
    for witness in witnesses:
        for message_id in witness['ids']:
            index.setdefault((witness['family'], message_id), []).append(witness)
    return index


def validate_matches(task: dict, matches: dict) -> None:
    """Authorize matched carriers, plus the cheap scope checks of carried ones."""
    _scan_set, carried = _partition(task)
    index = _carriers_by_id(task.get('_messageInputWitnesses') or [])

    def carriers(family):
        return ([w for i in matches[family] for w in index.get((family, i), ())]
                + [w for w in carried if w['family'] == family])

    swarm = carriers('swarm')
    if swarm:
        from lib.swarm.run_messages import validate_round_target, RunMessageRepository
        binding = task.get('_swarmMessageBinding')
        if not binding:
            raise _CarrierScopeError('swarm_binding_missing', 'Restored child message has no current run authority')
        validate_round_target(task, binding, round_num=task.get(DISPATCH_ROUND_FIELD))
        key = RunMessageRepository(binding).key
        if any(w.get('mailbox') != key for w in swarm):
            raise _CarrierScopeError('swarm_mailbox_mismatch', 'Restored child message belongs to another run')
    project_carriers = carriers('project')
    if project_carriers:
        from lib.conversations.project_messages import identity, validate_sender, ProjectMailbox
        owner, recipient, project = identity(task)
        repository = ProjectMailbox(owner, project, recipient)
        if any(w.get('mailbox') != repository.key for w in project_carriers):
            raise _CarrierScopeError('project_mailbox_mismatch', 'Restored project message belongs to another mailbox')
        if matches['project']:
            rows = repository.find(matches['project'])
            if set(rows) != set(matches['project']):
                raise _CarrierScopeError('project_original_missing', 'Restored project message has no durable original')
            for sender in dict.fromkeys(row['sender'] for row in rows.values()):
                validate_sender(owner, sender, project, recipient=recipient)


def stream_with_receipts(stream, task: dict, body: dict, **kwargs):
    from lib.llm.stream_result import ensure_provider_stream_result
    task.pop('_verifiedMessageInputIds', None)
    task.pop('_messageInputPhysicalIds', None)
    task[DISPATCH_ROUND_FIELD] = task.get('_activeRoundNum')
    try:
        round_prep_lap(task, 'dispatch')
        with round_prep_step(task, 'receipts'):
            matches, found = _scan(task, body)
            _validate_input_scope(task, matches)
        result = stream(task, body, **kwargs)
        if ensure_provider_stream_result(result).is_verified_complete:
            verified = task.get('_messageInputPhysicalIds', matches)
            task['_verifiedMessageInputIds'] = verified
            _record_consumed(task, found, verified)
        return result
    finally:
        task.pop('_messageInputPhysicalIds', None)
        task.pop(DISPATCH_ROUND_FIELD, None)

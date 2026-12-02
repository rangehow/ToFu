"""Tool occurrence effect evidence at the common handler boundary (Rust-backed)."""

import threading
from uuid import uuid4

from lib.agent_core.storage_errors import StorageError, TRANSIENT_STORAGE_CODES
from lib.logging_pkg.log_record_values import text_value
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.effect_recovery import effect_recovery_policy


class ToolEffectDurabilityError(RuntimeError):
    """Handler entry was refused because its exact intent was not committed."""


class PreparedToolEffects:
    """One bounded native batch; identities are server-owned and ACK-gated."""

    def __init__(self, task, occurrences):
        from lib.identity import require_user_id
        self.task, self.task_id = task, task['id']
        self.owner = require_user_id(task.get('_userId'), context='prepared tool effects')
        self.rows = {}
        self.claimed = set()
        self.armed = False
        self.closed = False
        self.lock = threading.Lock()
        for name, call_id, number, row in occurrences:
            if id(row) in self.rows:
                raise ToolEffectDurabilityError('Prepared tool occurrence is duplicated')
            self.rows[id(row)] = (row, name, call_id, number, uuid4().hex)
        if not self.rows:
            raise ToolEffectDurabilityError('Prepared effect batch is empty')

    def identities(self):
        return tuple(
            (name, call_id, number, operation)
            for _, name, call_id, number, operation in self.rows.values()
        )

    def attach(self):
        with self.lock:
            if self.closed or self.task.get('_preparedToolEffects') not in (None, self):
                raise ToolEffectDurabilityError('Another tool batch owns handler entry')
            self.task['_preparedToolEffects'] = self

    def arm(self):
        with self.lock:
            if self.closed or self.armed or self.task.get('_preparedToolEffects') is not self:
                raise ToolEffectDurabilityError('Prepared effect acknowledgement changed')
            self.armed = True

    def claim(self, task, name, call_id, number, row):
        with self.lock:
            selected = self.rows.get(id(row))
            if (
                self.closed
                or not self.armed
                or task is not self.task
                or task.get('id') != self.task_id
                or type(task.get('_userId')) is not int
                or task['_userId'] != self.owner
                or selected is None
                or selected[0] is not row
                or selected[1:4] != (name, call_id, number)
                or id(row) in self.claimed
            ):
                raise ToolEffectDurabilityError('Tool entry has no exact committed occurrence')
            self.claimed.add(id(row))
            return selected[4]

    def close(self):
        with self.lock:
            self.closed = True
            if self.task.get('_preparedToolEffects') is self:
                self.task.pop('_preparedToolEffects')
            self.rows.clear()
            self.claimed.clear()


def begin_tool_effect(task, name, call_id, number, round_entry):
    from lib.conversation_sync.attempt_identity import is_conversation_attempt
    from lib.tasks_pkg.invocation_effects import durable_child
    policy = effect_recovery_policy(task.get('_toolContractDocumentsByName'), name)
    scope = (
        'attempt'
        if is_conversation_attempt(task)
        else 'invocation'
        if durable_child(task)
        else 'process'
    )
    prepared = task.get('_preparedToolEffects')
    operation = (
        prepared.claim(task, name, call_id, number, round_entry)
        if prepared is not None
        else uuid4().hex
    )
    effect = {'operationId': operation, 'state': 'entered', 'recovery': policy, 'scope': scope}
    round_entry['executionEffect'] = effect
    if scope != 'process' and policy != 'read_only':
        from lib.agent_core.events import EventType, build_event
        from lib.tasks_pkg.manager import append_event
        from lib.tools.execution_timing import timing_phase
        event = build_event(
            EventType.TOOL_EFFECT,
            roundNum=number,
            toolName=name,
            toolCallId=call_id,
            executionEffect=dict(effect),
        )
        try:
            with timing_phase('effect_intent_ack'):
                if scope == 'invocation':
                    from lib.tasks_pkg.invocation_effects import persist_child_effect
                    persist_child_effect(task, round_entry)
                    append_event(task, event)
                elif append_event(task, event) is not True:
                    raise ToolEffectDurabilityError(
                        'Exact tool effect intent was not durably acknowledged'
                    )
        except BaseException:
            round_entry['executionEffect'] = {**effect, 'state': 'not_started'}
            raise
    return effect


def bind_tool_effect_reconciliation(context, reference):
    from lib.agent_core.events import EventType, build_event
    from lib.conversation_sync.turn_images import turn_image_owner_scope
    from lib.conversation_sync.validation import decode
    from lib.tasks_pkg.manager import append_event
    from lib.tools.execution_timing import timing_phase
    row = context.round_entry
    effect = row.get('executionEffect') or {}
    if effect.get('scope') not in ('attempt', 'invocation'):
        return
    if effect.get('state') != 'entered' or effect.get('reconciliation') is not None:
        raise ToolEffectDurabilityError('Tool occurrence cannot bind another publication')
    reference = decode('ProjectFileWriteReconciliation', reference)
    child = effect['scope'] == 'invocation'
    inspection = decode(
        'InvocationToolEffectInspectionReference' if child else 'ToolEffectInspectionReference',
        {
            'conversationId': context.task.get('convId'),
            ('invocationId' if child else 'turnId'): (
                context.task['id'] if child else context.task.get('_turnId')
            ),
            'operationId': effect['operationId'],
            'ownerScope': turn_image_owner_scope(context.owner_user_id, context.task.get('convId')),
        },
    )
    candidate = {
        **effect,
        'reconciliation': reference,
        ('invocationInspection' if child else 'inspection'): inspection,
    }
    event = build_event(
        EventType.TOOL_EFFECT,
        roundNum=context.round_num,
        toolName=context.tool_name,
        toolCallId=context.tool_call_id,
        executionEffect=candidate,
    )
    row['executionEffect'] = candidate
    with timing_phase('effect_reconciliation_ack'):
        if child:
            from lib.tasks_pkg.invocation_effects import persist_child_effect
            persist_child_effect(context.task, row)
            append_event(context.task, event)
        elif append_event(context.task, event) is not True:
            raise ToolEffectDurabilityError('File publication reference was not durably acknowledged')


def finish_tool_effect(round_entry, *, returned=False):
    effect = round_entry.get('executionEffect')
    if isinstance(effect, dict) and effect.get('state') == 'entered':
        round_entry['executionEffect'] = {**effect, 'state': 'returned' if returned else 'unknown'}


def _envelope_from_spec(spec):
    from lib.tools.result_envelope import typed_tool_error
    return typed_tool_error(
        spec['code'],
        retryable=bool(spec['retryable']),
        next_action=spec['next_action'],
        message=spec['message'],
    ).to_envelope_text()


def uncertain_effect_error(round_entry, message):
    effect = round_entry.get('executionEffect') or {}
    if effect.get('state') != 'unknown' or effect.get('recovery') != 'reconcile':
        return message
    return _unknown_effect_error(effect, message)


def _unknown_effect_error(effect, message):
    spec = _rust_bridge.call(
        'executor.unknown_effect_spec',
        {'effect': effect, 'message': str(message or '')},
        sanitize=True,
    )
    return _envelope_from_spec(spec)


def _repeatable_effect(task, tool_name, round_entry):
    policy = effect_recovery_policy(task.get('_toolContractDocumentsByName'), tool_name)
    effect = (round_entry or {}).get('executionEffect')
    repeatable = policy in {'read_only', 'idempotent'} and (
        effect is None or (isinstance(effect, dict) and effect.get('recovery') == policy)
    )
    return repeatable, effect


class _HttpResponseFailure(Exception):
    def __init__(self, status, retry_after):
        if type(status) is not int or not 400 <= status <= 599:
            raise ValueError('HTTP failure requires an integer error response status')
        self.status, self.retry_after = status, retry_after
        super().__init__(f'HTTP {status}')


def tool_http_response_result(task, tool_name, round_entry, *, status, retry_after=None, message):
    return tool_exception_result(
        task, tool_name, round_entry, _HttpResponseFailure(status, retry_after), message=message
    )


def _http_status_failure(exception):
    import httpx
    import requests

    if isinstance(exception, _HttpResponseFailure):
        status, retry_after = exception.status, exception.retry_after
    elif isinstance(exception, httpx.HTTPStatusError):
        response = exception.response
        if not isinstance(response, httpx.Response):
            return None
        status, retry_after = response.status_code, response.headers.get('Retry-After')
    elif isinstance(exception, requests.exceptions.HTTPError):
        response = exception.response
        if not isinstance(response, requests.Response):
            return None
        status, retry_after = response.status_code, response.headers.get('Retry-After')
    else:
        return None
    if type(status) is not int or status not in {408, 429, 500, 502, 503, 504}:
        return None
    return status, retry_after


def http_retry_after_action(value):
    return str(
        _rust_bridge.call(
            'executor.http_retry_after_action',
            {'value': value if isinstance(value, str) else None},
            sanitize=True,
        )
    )


def _http_exception_kind(exception):
    import ssl
    import httpx
    from requests import exceptions as requests_errors
    from urllib3.exceptions import ConnectTimeoutError, ReadTimeoutError

    timeout_types = (httpx.TimeoutException, requests_errors.Timeout)
    if isinstance(exception, timeout_types):
        return 'timeout'
    if not isinstance(
        exception,
        (
            httpx.NetworkError,
            httpx.RemoteProtocolError,
            httpx.ProxyError,
            requests_errors.ConnectionError,
            requests_errors.ChunkedEncodingError,
        ),
    ):
        return None

    pending, seen, timed_out = [exception], set(), False
    while pending:
        item = pending.pop()
        if not isinstance(item, BaseException) or id(item) in seen:
            continue
        if len(seen) >= 16 or len(item.args) > 16:
            return None
        seen.add(id(item))
        if isinstance(item, (ssl.SSLError, requests_errors.SSLError)):
            return None
        timed_out = timed_out or isinstance(
            item, (*timeout_types, TimeoutError, ConnectTimeoutError, ReadTimeoutError)
        )
        pending.extend(item.args)
        pending.extend((item.__cause__, item.__context__, item.__dict__.get('reason')))
    return 'timeout' if timed_out else 'connection'


def is_tool_cancellation(exception):
    from concurrent.futures import CancelledError
    from lib.llm.llm_errors import AbortedError
    from lib.project_mod.run_command import CommandAdmissionCancelled
    from lib.tasks_pkg.tool_runtime import ToolCancelled
    return isinstance(
        exception,
        (AbortedError, CancelledError, ToolCancelled, CommandAdmissionCancelled),
    )


def restart_unstarted_result(tool_name, task=None):
    spec = _rust_bridge.call(
        'executor.restart_unstarted_spec',
        {'tool_name': str(tool_name or ''), 'pause_subject': _pause_subject(task)},
        sanitize=True,
    )
    return _envelope_from_spec(spec)


def _pause_subject(task):
    from lib.turn_verdict import pause_subject
    return pause_subject(task.get('_abort_reason') if isinstance(task, dict) else '') or 'a server restart'


def paused_by_restart(task):
    from lib.turn_verdict import PAUSE_ABORT_REASONS
    return (
        isinstance(task, dict)
        and bool(task.get('aborted'))
        and task.get('_abort_reason') in PAUSE_ABORT_REASONS
    )


def tool_exception_result(task, tool_name, round_entry, exception, *, message=None):
    from lib.project_mod.run_command import CommandAdmissionRefusal

    paused = paused_by_restart(task)
    subject = _pause_subject(task) if paused else ''
    cancelled = is_tool_cancellation(exception)
    if message is None and cancelled and paused:
        message = (
            f'Tool "{tool_name}" was interrupted by {subject} before it '
            'returned; whether it took effect is unknown.'
        )
    message = message or f'Tool "{tool_name}" failed with {type(exception).__name__}: {text_value(exception)}'
    if isinstance(exception, TimeoutError):
        return tool_timeout_result(task, tool_name, round_entry, message=message)
    if isinstance(exception, CommandAdmissionRefusal) and isinstance(round_entry, dict):
        effect = round_entry.get('executionEffect')
        if isinstance(effect, dict) and effect.get('state') in {'entered', 'unknown'}:
            round_entry['executionEffect'] = {**effect, 'state': 'not_started'}
    repeatable, effect = _repeatable_effect(task, tool_name, round_entry)
    never_entered = (
        isinstance(round_entry, dict)
        and isinstance(task, dict)
        and task.get('_executionActualsComplete') is not False
        and (effect is None or (isinstance(effect, dict) and effect.get('state') == 'not_started'))
    )
    http_kind = http_status = http_retry_after = None
    if not cancelled and not isinstance(
        exception, (StorageError, PermissionError, FileNotFoundError, NotADirectoryError, ConnectionError)
    ):
        http_kind = _http_exception_kind(exception)
        if http_kind is None:
            pair = _http_status_failure(exception)
            if pair is not None:
                http_status, http_retry_after = pair
    if http_kind == 'timeout':
        return tool_timeout_result(task, tool_name, round_entry, message=message)

    exc_class = (
        'permission'
        if isinstance(exception, PermissionError)
        else 'not_found'
        if isinstance(exception, (FileNotFoundError, NotADirectoryError))
        else 'connection'
        if isinstance(exception, ConnectionError)
        else 'other'
    )
    is_storage = isinstance(exception, StorageError)
    spec = _rust_bridge.call(
        'executor.classify_tool_exception_spec',
        {
            'tool_name': str(tool_name or ''),
            'message': str(message or ''),
            'repeatable': bool(repeatable),
            'effect': effect if isinstance(effect, dict) else None,
            'is_storage_error': is_storage,
            'storage_code': exception.code if is_storage else None,
            'storage_transient': (exception.code in TRANSIENT_STORAGE_CODES) if is_storage else False,
            'storage_retry_after_ms': exception.retry_after_ms if is_storage else None,
            'cancelled': bool(cancelled),
            'never_entered': bool(never_entered),
            'paused_by_restart': bool(paused),
            'pause_subject': subject,
            'exc_class': exc_class,
            'http_kind': http_kind,
            'http_status': http_status,
            'http_retry_after': http_retry_after if isinstance(http_retry_after, str) else None,
        },
        sanitize=True,
    )
    return _envelope_from_spec(spec)


def tool_timeout_result(task, tool_name, round_entry, *, content=None, message=None):
    from lib.tools.result_envelope import tool_result_error
    from lib.tools.result_value import TrustedResultText

    if (
        isinstance(content, TrustedResultText)
        and content.envelope
        and tool_result_error(content) is not None
    ):
        return content
    retryable, effect = _repeatable_effect(task, tool_name, round_entry)
    spec = _rust_bridge.call(
        'executor.classify_tool_timeout_spec',
        {
            'tool_name': str(tool_name or ''),
            'repeatable': bool(retryable),
            'effect': effect if isinstance(effect, dict) else None,
            'message': message if isinstance(message, str) else None,
        },
        sanitize=True,
    )
    return _envelope_from_spec(spec)


def effect_inspection_action(effect):
    return str(
        _rust_bridge.call(
            'executor.effect_inspection_action', {'effect': effect}, sanitize=True
        )
    )

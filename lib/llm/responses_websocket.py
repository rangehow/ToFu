"""Persistent sync WebSocket transport for Responses API turns (Rust-backed)."""

from __future__ import annotations

import base64
from dataclasses import dataclass, field
import json
import threading
import time

from lib.llm._rust_bridge import call as _rust_call
from lib.llm._sse_core import SSEAccumulator
from lib.llm._transport import StreamProgress
from lib.llm.llm_errors import (
    AbortedError,
    EndpointUnreachableError,
    ModelAdmissionRefused,
    PROVIDER_RESPONSE_ERRORS,
    ProviderInputPolicyError,
    RetryableAPIError,
)
from lib.llm.request_checkpoint import IdleRequestCheckpoints, request_checkpoint_key
from lib.llm.sent_frame import sent_frame
from lib.llm.stream_result import ProviderStreamState
from lib.log import get_logger

logger = get_logger(__name__)

CODEX_WEBSOCKET_BETA = 'responses_websockets=2026-02-06'
_CHAIN_RESET_CODES = frozenset({
    'previous_response_not_found', 'websocket_connection_limit_reached',
})
_RESET_FRAME_REASONS = frozenset({'provider_reconnect'})
_POLL_SECONDS = 0.25
_MAX_RETAINED_SESSIONS = 8
_local = threading.local()


class ResponsesWebSocketUnavailable(RuntimeError):
    def __init__(self, message: str, *, expected: bool = False):
        super().__init__(message)
        self.expected = expected


class _ChainReset(Exception):
    pass


@dataclass
class _Session:
    connection: object
    previous_response_id: str = ''
    last_request: dict | None = None
    last_output: list = field(default_factory=list)
    state_key: str = ''
    last_used: float = field(default_factory=time.monotonic)
    proxy: str | None = None


def _sessions() -> dict[str, _Session]:
    sessions = getattr(_local, 'responses_ws_sessions', None)
    if sessions is None:
        sessions = {}
        _local.responses_ws_sessions = sessions
    return sessions


def _disabled_tasks() -> set[str]:
    disabled = getattr(_local, 'responses_ws_disabled', None)
    if disabled is None:
        disabled = set()
        _local.responses_ws_disabled = disabled
    return disabled


def _ws_url(http_url: str) -> str:
    return _rust_call("ws_url", {"http_url": http_url})


def _is_codex(plan) -> bool:
    return getattr(plan, 'responses_profile', '') == 'codex'


def _handshake_headers(plan) -> dict:
    return _rust_call("ws_handshake_headers", {
        "headers": dict(plan.hdrs), "is_codex": _is_codex(plan)})


def _session_key(plan, handshake: dict, scope: str, owner_scope: str = '') -> str:
    return request_checkpoint_key(
        plan.url, handshake, scope, owner_scope,
        transient_headers=frozenset({'m-traceid'}))


def _disconnect(session: _Session, reason: str) -> None:
    try:
        session.connection.close()
    except Exception as exc:
        logger.debug('[ResponsesWS] close failed (%s): %s', reason, exc)


def _close_session(key: str, *, reason: str = '') -> None:
    session = _sessions().pop(key, None)
    if session is not None:
        _disconnect(session, reason)


_idle_checkpoints = IdleRequestCheckpoints[_Session](_MAX_RETAINED_SESSIONS, _disconnect)


def _connection_open(connection) -> bool:
    state = getattr(connection, 'state', None)
    return state is None or getattr(state, 'name', '') == 'OPEN'


def _prune_sessions() -> None:
    sessions = _sessions()
    while len(sessions) >= _MAX_RETAINED_SESSIONS:
        oldest = min(sessions, key=lambda k: sessions[k].last_used)
        _close_session(oldest, reason='thread-local LRU')


def _take_codex_session(plan, key: str, conversation_key: str,
                        owner_scope: str) -> _Session | None:
    session = _idle_checkpoints.take(conversation_key)
    if session is None:
        return None
    try:
        if (_connection_open(session.connection)
                and session.proxy == _websocket_proxy(plan, owner_scope)):
            _prune_sessions()
            session.state_key = plan.responses_state_key
            _sessions()[key] = session
            return session
    except BaseException:
        _disconnect(session, 'Codex checkout failed')
        raise
    _disconnect(session, 'idle Codex socket or route changed')
    return None


def release_task_websockets(state_key: str) -> None:
    if not state_key:
        return
    for key, session in list(_sessions().items()):
        if session.state_key == state_key:
            _close_session(key, reason='task teardown')
    _disabled_tasks().discard(state_key)


def _websocket_proxy(plan, owner_scope: str):
    try:
        from lib.desktop import egress
    except ModuleNotFoundError:
        egress = None
    if egress is not None:
        try:
            route = egress.route_request(plan.url, user_id=owner_scope)
        except Exception as exc:
            raise ResponsesWebSocketUnavailable(
                f'egress route unavailable: {type(exc).__name__}') from exc
        if route != 'direct':
            raise ResponsesWebSocketUnavailable('desktop egress route', expected=True)
    from lib.proxy import network_route_candidates
    routes = network_route_candidates(
        plan.url, scope=getattr(plan, 'network_scope', None))
    if not routes:
        raise ResponsesWebSocketUnavailable('no reachable network route')
    return routes[0].async_proxy_url()


def _open_session(plan, key: str, handshake: dict, owner_scope: str = '') -> _Session:
    try:
        from websockets.sync.client import ClientConnection, connect
    except Exception as exc:  # pragma: no cover
        raise ResponsesWebSocketUnavailable(f'websockets client unavailable: {exc}') from exc
    proxy = _websocket_proxy(plan, owner_scope)
    _prune_sessions()
    from lib.llm.request import require_physical_model_dispatch
    require_physical_model_dispatch(plan)
    connection_options = {}
    if getattr(plan, 'physical_model_dispatch_guard', None) is not None:
        class GuardedConnection(ClientConnection):
            def handshake(self, *args, **kwargs):
                require_physical_model_dispatch(plan)
                return super().handshake(*args, **kwargs)
        connection_options['create_connection'] = GuardedConnection
    try:
        connection = connect(
            _ws_url(plan.url), additional_headers=handshake, open_timeout=10,
            ping_interval=20, ping_timeout=None, max_size=None, proxy=proxy,
            close_timeout=0, **connection_options)
    except (AbortedError, ModelAdmissionRefused):
        raise
    except Exception as exc:
        raise ResponsesWebSocketUnavailable(str(exc)) from exc
    session = _Session(connection=connection, state_key=plan.responses_state_key, proxy=proxy)
    _sessions()[key] = session
    logger.debug('[ResponsesWS] opened state=%s url=%s',
                 plan.responses_state_key[:8], _ws_url(plan.url))
    return session


def _continuation_input(session: _Session, request: dict) -> tuple[list | None, str]:
    prep = _rust_call("ws_prepare_request", {
        "transport_body": request,
        "previous_response_id": session.previous_response_id or "",
        "last_request": session.last_request,
        "last_output": session.last_output or [],
        "force_full": False,
        "is_codex": False,
    })
    return (prep["payload"]["input"], '') if prep["continuation"] else (None, prep["full_reason"])


def _prepare_ws_turn(plan, session: _Session, *, force_full: bool = False) -> dict:
    from lib.llm.request import transport_body
    codex = _is_codex(plan)
    turn_state_header, routing_state = '', ''
    if codex:
        from lib.oauth.codex_turn_state import TURN_STATE_HEADER, turn_state
        turn_state_header = TURN_STATE_HEADER
        routing_state = turn_state(plan.responses_state_key) or ''
    return _rust_call("ws_prepare_request", {
        "transport_body": dict(transport_body(plan.body)),
        "previous_response_id": session.previous_response_id or "",
        "last_request": session.last_request,
        "last_output": session.last_output or [],
        "force_full": bool(force_full),
        "is_codex": codex,
        "turn_state_header": turn_state_header,
        "routing_state": routing_state,
    })


def _request_payload(plan, session: _Session, *, force_full: bool = False) -> tuple[dict, dict, str]:
    prep = _prepare_ws_turn(plan, session, force_full=force_full)
    return prep["payload"], prep["request"], prep["full_reason"]


def _observe_codex_metadata(plan, event: dict, rate_limits: list) -> None:
    kind = event.get('type')
    if kind == 'codex.rate_limits':
        rate_limits[:] = [event]
    elif kind == 'codex.response.metadata':
        headers = event.get('headers')
        if isinstance(headers, dict):
            from lib.oauth.codex_turn_state import observe_turn_state_headers
            observe_turn_state_headers(plan.responses_state_key, headers)


def stream_responses_websocket(
        plan, *, on_thinking=None, on_content=None,
        on_tool_call_ready=None, abort_check=None, log_prefix='',
        on_first_byte_wait=None, on_stream_wait=None, owner_scope=''):
    state_key = plan.responses_state_key
    disabled = _disabled_tasks()
    if state_key in disabled:
        raise ResponsesWebSocketUnavailable('socket disabled for this task', expected=True)
    handshake = _handshake_headers(plan)
    key = _session_key(plan, handshake, state_key, owner_scope)
    lineage = getattr(plan, 'responses_conversation_key', '')
    conversation_key = (_session_key(plan, handshake, lineage, owner_scope)
                        if _is_codex(plan) and lineage else '')
    callbacks = dict(
        on_thinking=on_thinking, on_content=on_content,
        on_tool_call_ready=on_tool_call_ready, abort_check=abort_check,
        log_prefix=log_prefix, on_first_byte_wait=on_first_byte_wait,
        on_stream_wait=on_stream_wait)
    dispatched = False
    force_full = False
    while True:
        session = _sessions().get(key)
        if session is not None and not _connection_open(session.connection):
            _close_session(key, reason='closed by server')
            session = None
        reused_idle_socket = False
        if session is None:
            try:
                if conversation_key and not force_full:
                    session = _take_codex_session(plan, key, conversation_key, owner_scope)
                    reused_idle_socket = session is not None
                if session is None:
                    session = _open_session(plan, key, handshake, owner_scope)
            except ResponsesWebSocketUnavailable as exc:
                if dispatched:
                    raise RetryableAPIError(
                        f'Responses WebSocket reconnect failed: {exc}') from exc
                disabled.add(state_key)
                raise
        prep = _prepare_ws_turn(plan, session, force_full=force_full)
        try:
            return _exchange(plan, key, session, prep, first_dispatch=not dispatched,
                             conversation_key=conversation_key,
                             reused_idle_socket=reused_idle_socket, **callbacks)
        except ModelAdmissionRefused:
            if _sessions().get(key) is session:
                _close_session(key, reason='dispatch authority refused')
            raise
        except _ChainReset as reset:
            dispatched = True
            _close_session(key, reason=str(reset))
            if force_full:
                raise RetryableAPIError(
                    f'Responses WebSocket chain refused: {reset}') from None
            logger.info('%s [ResponsesWS] chain refused (%s); reconnecting '
                        'with the complete input', log_prefix, reset)
            force_full = True


def _log_first_codex_frame(trace_id, receipt):
    from lib.llm.cache_exchange import loggable_cache_exchange
    b = loggable_cache_exchange(receipt) or {}
    logger.info(
        '[ResponsesWS] trace=%s idle_reuse=%s continuation=%s input_items=%s '
        'frame_kind=%s frame_sha256=%s frame_bytes=%s '
        'provider_input_tokens=%s provider_cached_tokens=%s full_reason=%s',
        trace_id, b.get('reused_idle_connection'), b.get('incremental'),
        b.get('sent_input_items'), b.get('frame_kind'), b.get('frame_sha256'),
        b.get('frame_bytes'), b.get('provider_input_tokens'),
        b.get('provider_cached_tokens'), b.get('full_reason') or '-')


def _exchange(plan, key, session, prep, *, first_dispatch, conversation_key,
              reused_idle_socket, on_thinking, on_content, on_tool_call_ready,
              abort_check, log_prefix, on_first_byte_wait, on_stream_wait):
    payload, request = prep["payload"], prep["request"]
    full_reason, continuation = prep["full_reason"], bool(prep["continuation"])
    sent_items = int(prep["sent_items"])
    codex = _is_codex(plan)
    rate_limits: list = []
    output_started = False
    observe_first_frame = conversation_key and (reused_idle_socket or session.last_request is None)
    try:
        frame = prep["frame_json"]
        from lib.llm.request import mark_model_request_dispatched, require_physical_model_dispatch
        if first_dispatch:
            mark_model_request_dispatched(plan)
        require_physical_model_dispatch(plan)
        frame_evidence = sent_frame(
            plan.body, frame, transport='websocket', kind=prep["frame_kind"],
            reason=prep["frame_reason"], sent_items=sent_items)
        session.connection.send(frame)
        session.last_used = time.monotonic()
        import lib.llm._transport as _tp
        progress = StreamProgress(0, started_at=plan.t0, on_tool_call_open=on_stream_wait)
        progress.mark_response_headers()
        acc = SSEAccumulator(
            plan.body, plan.trace_id, plan.raw_dumper, plan.wire_translator,
            plan.t0, url=plan.url, log_prefix=log_prefix,
            on_thinking=on_thinking, on_content=on_content,
            on_tool_call_ready=on_tool_call_ready,
            route_output_limit_key=plan.route_output_limit_key,
            credential_present=getattr(plan, 'credential_present', False),
            progress=progress, sent_frame=frame_evidence)
        idle_timeout = _tp.stream_idle_timeout_seconds()
        silence_deadline = _tp.silent_stream_deadline_seconds()
        last_beat = time.monotonic()
        while True:
            now = time.monotonic()
            if progress.transport_timed_out(idle_timeout, now):
                _close_session(key, reason='stream idle timeout')
                break
            if progress.transport_timed_out(silence_deadline, now):
                _close_session(key, reason='silent stream deadline')
                raise _tp.silent_stream_timeout_error(base_url=plan.url)
            if abort_check and abort_check():
                acc.mark_aborted()
                _close_session(key, reason='user abort')
                raise AbortedError(f'User aborted while waiting on {plan.url}', url=plan.url)
            try:
                rem = progress.transport_remaining_seconds(idle_timeout, now)
                sil = progress.transport_remaining_seconds(silence_deadline, now)
                if sil is not None:
                    rem = sil if rem is None else min(rem, sil)
                poll = _POLL_SECONDS if rem is None else max(0.01, min(_POLL_SECONDS, rem))
                message = session.connection.recv(timeout=poll)
            except TimeoutError:
                now = time.monotonic()
                if progress.transport_timed_out(idle_timeout, now):
                    _close_session(key, reason='stream idle timeout')
                    break
                if progress.transport_timed_out(silence_deadline, now):
                    _close_session(key, reason='silent stream deadline')
                    raise _tp.silent_stream_timeout_error(base_url=plan.url)
                hb = _tp.IDLE_HEARTBEAT_S
                if hb > 0 and now - last_beat >= hb:
                    last_beat = now
                    for cb, arg_fn, tag in (
                        (on_first_byte_wait, lambda: progress.transport_idle_seconds(now), 'wait'),
                        (on_stream_wait, lambda: progress.wait_status(now), 'progress'),
                    ):
                        if cb is not None:
                            try:
                                cb(arg_fn())
                            except Exception as exc:
                                logger.debug('%s ResponsesWS %s callback failed: %s', log_prefix, tag, exc)
                continue
            if message is None:
                raise RetryableAPIError('Responses WebSocket closed')
            cls = _rust_call("ws_classify_event", {
                "raw_text": message if isinstance(message, str) else None,
                "raw_bytes_b64": base64.b64encode(message).decode('ascii') if isinstance(message, bytes) else None,
                "codex": codex,
                "continuation": continuation,
                "output_started": output_started,
            })
            if cls.get("byte_count"):
                progress.mark_transport_bytes(int(cls["byte_count"]))
            action = cls["action"]
            if action == "malformed":
                acc.record_malformed_frames(1, (cls["malformed_diagnostic"],))
                _close_session(key, reason=cls["close_reason"])
                break
            if action == "codex_metadata":
                _observe_codex_metadata(plan, cls["event"], rate_limits)
                continue
            if action == "chain_reset":
                raise _ChainReset(cls["reset_reason"])
            output_started = bool(cls["output_started"])
            try:
                if acc.feed_payload(cls["message"], count_event=True):
                    break
            except ProviderInputPolicyError:
                prev_id = payload.get('previous_response_id')
                prev_log = prev_id if isinstance(prev_id, str) and 1 <= len(prev_id) <= 128 and prev_id.replace('_', '').replace('-', '').isalnum() else '-'
                logger.warning(
                    '%s [ResponsesWS] input policy rejection trace=%s '
                    'frame_kind=%s frame_reason=%s frame_sha256=%s frame_bytes=%s '
                    'logical_items=%s sent_items=%s previous_response_id=%s '
                    'response_id=%s provider_request_id=%s',
                    acc.log_prefix, acc.trace_id, frame_evidence.kind,
                    frame_evidence.reason or '-', frame_evidence.sha256,
                    frame_evidence.byte_length, frame_evidence.logical_items,
                    frame_evidence.sent_items, prev_log,
                    cls["response_id_loggable"], cls["request_id_loggable"])
                raise

        acc.fire_final_tool_callback()
        result = acc.finalize(websocket_frame={
            'sent_items': sent_items, 'incremental': continuation,
            'full_reason': full_reason,
            'reused_connection': session.last_request is not None,
            'reused_idle_connection': reused_idle_socket,
        })
        _msg, finish, usage = result
        translator = plan.wire_translator
        response_id = str(getattr(translator, 'response_id', '') or '')
        fin_plan = _rust_call("ws_finalize_turn", {
            "sent_items": sent_items, "continuation": continuation,
            "full_reason": full_reason,
            "reused_connection": session.last_request is not None,
            "reused_idle_connection": reused_idle_socket,
            "result_state": result.state.value,
            "is_verified_complete": bool(result.is_verified_complete),
            "finish_reason": str(finish or ''),
            "program_pending": bool(isinstance(usage, dict) and usage.get('_program_pending')),
            "response_id": response_id,
            "conversation_key": conversation_key,
        })
        if fin_plan.get("set_failure_stage"):
            u = dict(result.usage)
            u['_failure_stage'] = fin_plan["set_failure_stage"]
            result = result.with_usage(u)
            _msg, finish, usage = result
        from lib.llm.cache_exchange import CACHE_EXCHANGE_KEY
        if observe_first_frame and (receipt := usage.get(CACHE_EXCHANGE_KEY)):
            _log_first_codex_frame(plan.trace_id, receipt)
        if fin_plan["update_continuation"]:
            session.previous_response_id = response_id
            session.last_request = request
            session.last_output = list(getattr(translator, 'response_output', None) or [])
            session.last_used = time.monotonic()
        if fin_plan["session_action"] == "park":
            _idle_checkpoints.park(conversation_key, _sessions().pop(key))
        elif fin_plan["session_action"] == "close":
            _close_session(key, reason=fin_plan.get("close_reason") or '')
        if rate_limits:
            from lib.oauth.account_dispatch import current_account_dispatch
            from lib.subscription_quota import (
                codex_rate_limit_event_headers, record_codex_quota, scoped_quota_cache_key)
            result = result.with_usage(record_codex_quota(
                codex_rate_limit_event_headers(rate_limits[0]), dict(result.usage),
                cache_key=scoped_quota_cache_key('oauth_codex', current_account_dispatch()),
                source='websocket_event'))
        return result
    except (AbortedError, ModelAdmissionRefused, ResponsesWebSocketUnavailable, _ChainReset):
        raise
    except Exception as exc:
        _close_session(key, reason='stream failure')
        if isinstance(exc, (EndpointUnreachableError, *PROVIDER_RESPONSE_ERRORS)):
            raise
        _disabled_tasks().add(plan.responses_state_key)
        raise RetryableAPIError(f'Responses WebSocket failed: {exc}') from exc


__all__ = [
    'CODEX_WEBSOCKET_BETA',
    'ResponsesWebSocketUnavailable',
    'release_task_websockets',
    'stream_responses_websocket',
]

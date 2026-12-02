"""lib/desktop/egress.py — 订阅流量的桌面代理出口路由层（S2/S3）。"""
from __future__ import annotations

import base64
import json
import threading
import time
from urllib.parse import urlparse
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.log import get_logger
from lib.proxy import SUBSCRIPTION_HOSTS
from lib.ttl_cache import TTLCache
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

__all__ = [
    'ALLOWED_EGRESS_HOSTS', 'EgressUnavailable', 'EgressResponse',
    'REASON_BLOCKED', 'REASON_NETWORK', 'REASON_RECOVERY_PENDING',
    'UnknownEgressAgent', 'egress_agent_selection', 'host_allowed',
    'pin_egress_agent', 'route_request', 'egress_http', 'service_relay_request',
]

ALLOWED_EGRESS_HOSTS = SUBSCRIPTION_HOSTS
_probe_cache = TTLCache(ttl=300, max_size=32)
_probe_network_fail_cache = TTLCache(ttl=30, max_size=32)


def _cached_probe_verdict(host: str) -> str:
    return _probe_cache.get(host) or _probe_network_fail_cache.get(host) or ''


def invalidate_probe_cache() -> int:
    n = _probe_cache.clear() + _probe_network_fail_cache.clear()
    if n:
        logger.info('[Egress] probe cache invalidated (%d hosts) — proxy topology changed', n)
    return n


_EGRESS_HTTP_TTL_S = 120
REASON_BLOCKED = 'egress_blocked'
REASON_NETWORK = 'egress_network'
REASON_RECOVERY_PENDING = 'egress_recovery_pending'


class EgressUnavailable(RuntimeError):
    def __init__(self, message: str, *, reason: str = 'egress_unavailable'):
        super().__init__(message)
        self.reason = reason


class EgressRecoveryPending(EgressUnavailable):
    def __init__(self, retry_after_s: float):
        super().__init__('Waiting for the configured network route to recover',
                         reason=REASON_RECOVERY_PENDING)
        self.retry_after_s = max(0.05, float(retry_after_s))


class UnknownEgressAgent(ValueError):
    """The requested device is not currently eligible for owner egress."""


class EgressResponse:
    def __init__(self, status: int, headers: dict, content: bytes, elapsed_ms: int = 0):
        self.status_code = status
        self.headers = headers or {}
        self.content = content or b''
        self.elapsed_ms = elapsed_ms

    @property
    def text(self) -> str:
        return self.content.decode('utf-8', errors='replace')

    def json(self):
        return json.loads(self.text)


def host_allowed(url: str) -> bool:
    return _rust_call('desktop_egress_host_allowed', {
        'url': str(url or ''), 'allowed_hosts': list(ALLOWED_EGRESS_HOSTS),
    })


_LOOPBACK_HOSTS = frozenset({'127.0.0.1', 'localhost', '::1'})


def _loopback_allowed(url: str, port: int) -> bool:
    return _rust_call('desktop_egress_loopback_allowed', {
        'url': str(url or ''), 'port': int(port or 0),
    })


def _check_target(url: str, target: str, loopback_port: int) -> None:
    _rust_call('desktop_egress_check_target', {
        'url': str(url or ''), 'target': target,
        'loopback_port': int(loopback_port or 0),
        'allowed_hosts': list(ALLOWED_EGRESS_HOSTS),
    })


def _probe_host(url: str, *, cancelled=None) -> str:
    host = (urlparse(url).hostname or '').lower()
    verdict = (_probe_host_paths(url, host, cancelled=cancelled)
               if cancelled is not None else _probe_host_paths(url, host))
    if verdict == 'network_fail':
        _probe_cache.invalidate(host)
        _probe_network_fail_cache.set(host, verdict)
    else:
        _probe_network_fail_cache.invalidate(host)
        _probe_cache.set(host, verdict)
    logger.debug('[Egress] probe %s → %s', host, verdict)
    return verdict


def _probe_host_paths(url: str, host: str, *, cancelled=None) -> str:
    from lib.proxy import subscription_route_candidates, subscription_route_verdict
    routes = (subscription_route_candidates(url, cancelled=cancelled)
              if cancelled is not None else subscription_route_candidates(url))
    if routes:
        logger.debug('[Egress] probe %s ok via %s', host, routes[0].label)
        return 'ok'
    verdict = subscription_route_verdict(url)
    return verdict if verdict in ('geo_blocked', 'network_fail') else 'network_fail'


def _online_egress_agents(user_id: str = '') -> list:
    from lib.desktop import online_agents
    try:
        from lib.identity import require_user_id
        owner_scope = str(require_user_id(user_id, context='desktop egress candidate owner'))
    except ValueError:
        return []
    return _rust_call('desktop_egress_filter_online_agents', {
        'agents': online_agents(), 'owner_scope': owner_scope,
    }, sanitize=True)


def _required_owner_scope(user_id: object) -> str:
    try:
        from lib.identity import require_user_id
        return str(require_user_id(user_id, context='desktop egress command owner'))
    except ValueError as exc:
        raise EgressUnavailable('desktop egress requires an explicit positive owner') from exc


def _pinned_agent(user_id: str) -> str:
    try:
        from lib.desktop.egress_preferences import EgressAgentPreferenceRepository
        from lib.identity import require_user_id
        owner_user_id = require_user_id(user_id, context='desktop egress route owner')
        return EgressAgentPreferenceRepository(owner_user_id).pinned_agent()
    except (StorageError, ValueError, RuntimeError) as e:
        logger.debug('[Egress] pinned-agent unavailable: %s', e)
        return ''


def egress_agent_selection(owner_user_id: int) -> tuple[str, list[dict]]:
    from lib.desktop.egress_preferences import EgressAgentPreferenceRepository
    from lib.identity import require_user_id
    owner = require_user_id(owner_user_id, context='desktop egress selection owner')
    return EgressAgentPreferenceRepository(owner).pinned_agent(), _online_egress_agents(str(owner))


def pin_egress_agent(owner_user_id: int, agent_id: str) -> str:
    from lib.desktop.egress_preferences import EgressAgentPreferenceRepository
    from lib.identity import require_user_id
    owner = require_user_id(owner_user_id, context='desktop egress selection owner')
    eligible_ids = (
        [str(a.get('agent_id') or '') for a in _online_egress_agents(str(owner))]
        if isinstance(agent_id, str) and agent_id else []
    )
    validated = _rust_call('desktop_egress_validate_pin', {
        'agent_id': sanitize_json(agent_id, nonjson_as_null=False),
        'eligible_ids': eligible_ids,
    })
    return EgressAgentPreferenceRepository(owner).set_pinned_agent(validated)


_last_success: dict = {}
_last_failure: dict = {}
_success_lock = threading.Lock()
_AGENT_FAIL_BASE_S = 5.0
_AGENT_FAIL_CAP_S = 120.0


def _note_success(agent_id: str) -> None:
    with _success_lock:
        _last_success[agent_id] = time.monotonic()
        _last_failure.pop(agent_id, None)


def _note_failure(agent_id: str) -> None:
    now = time.monotonic()
    with _success_lock:
        previous = _last_failure.get(agent_id)
        res = _rust_call('desktop_egress_note_failure', {
            'previous': list(previous) if previous is not None else None,
            'now': now, 'base_s': _AGENT_FAIL_BASE_S, 'cap_s': _AGENT_FAIL_CAP_S,
        })
        if res['changed']:
            _last_failure[agent_id] = (res['until'], res['streak'])


def _agent_cooled(agent_id: str, now: float) -> bool:
    entry = _last_failure.get(agent_id)
    return entry is not None and entry[0] > now


def _order_agents(agents: list, user_id: str) -> list:
    pinned = _pinned_agent(user_id)
    now = time.monotonic()
    with _success_lock:
        snap = dict(_last_success)
        fail_snap = {aid: list(pair) for aid, pair in _last_failure.items()}
    return _rust_call('desktop_egress_order_agents', {
        'agents': agents, 'pinned': pinned, 'last_success': snap,
        'last_failure': fail_snap, 'now': now,
    }, sanitize=True)


def route_candidates(url: str, *, user_id: str = '', cancelled=None) -> list:
    if not host_allowed(url):
        return ['direct']
    verdict = (_probe_host(url, cancelled=cancelled)
               if cancelled is not None else _probe_host(url))
    if verdict == 'ok':
        return ['direct']
    agents = _online_egress_agents(user_id)
    ordered_ids = [a['agent_id'] for a in _order_agents(agents, user_id)] if agents else []
    recovery_delay = None
    if not ordered_ids and verdict == 'network_fail':
        from lib.proxy import subscription_route_recovery_delay
        recovery_delay = subscription_route_recovery_delay(url)
    res = _rust_call('desktop_egress_route_verdict', {
        'verdict': verdict, 'ordered_agent_ids': ordered_ids,
        'recovery_delay': recovery_delay,
    })
    if res['action'] == 'recovery_pending':
        raise EgressRecoveryPending(res['retry_after_s'])
    return res['candidates']


def route_request(url: str, *, user_id: str = '', cancelled=None) -> str:
    return route_candidates(url, user_id=user_id, cancelled=cancelled)[0]


def require_server_egress(url: str, *, user_id: str) -> str:
    route = route_request(url, user_id=user_id)
    if route != 'direct':
        raise EgressUnavailable('This credential requires server-side subscription egress')
    return route


_EGRESS_STREAM_TTL_S = 1800
_META_TIMEOUT_S = 60
_CONSUME_POLL_S = 0.2
_STALL_S = 30


class EgressStreamReader:
    """``requests.Response``-shaped reader over a desktop-egress stream."""

    def __init__(self, cmd_id: str, agent_id: str, user_id: str = ''):
        self._cmd_id = cmd_id
        self._agent_id = agent_id
        self._user_id = user_id
        self._seq = 0
        self._buf = b''
        self._done = False
        self._closed = False
        self._last_frame_at = time.monotonic()
        self.status_code = 0
        self.headers: dict = {}

    def _poll_frames(self, awaiting_first_frame=False):
        from lib.desktop import get_frames
        got = get_frames(self._cmd_id, since_seq=self._seq)
        if got is None:
            if self._done or (awaiting_first_frame and self._seq == 0):
                return
            raise EgressUnavailable(
                f'egress stream {self._cmd_id[:8]} vanished mid-flight (swept or agent died)')
        frames, done = got
        res = _rust_call('desktop_egress_decode_frames', {
            'frames': [list(f) for f in frames], 'done': bool(done),
            'seq': self._seq, 'status_code': self.status_code,
        })
        self._seq = res['seq']
        if res['had_frames']:
            self._last_frame_at = time.monotonic()
        if res['status_code'] is not None:
            self.status_code = res['status_code']
        if res['headers'] is not None:
            self.headers = res['headers']
        if res['appended_b64']:
            self._buf += base64.b64decode(res['appended_b64'])
        if res['done']:
            self._done = True

    def _agent_online(self) -> bool:
        from lib.desktop import online_agents
        return any(a.get('agent_id') == self._agent_id for a in online_agents())

    def _check_watchdog(self):
        if self._done:
            return
        idle = time.monotonic() - self._last_frame_at
        if idle >= _STALL_S and not self._agent_online():
            raise EgressUnavailable(
                f'egress stream {self._cmd_id[:8]} stalled {idle:.0f}s and '
                f'agent {self._agent_id[:8]} is offline — declaring dead')

    def wait_headers(self, timeout: float = _META_TIMEOUT_S, abort_check=None):
        deadline = time.monotonic() + timeout
        while self.status_code == 0:
            if abort_check and abort_check():
                from lib.llm.llm_errors import AbortedError
                self.close()
                raise AbortedError('desktop response-header wait cancelled')
            self._poll_frames(awaiting_first_frame=True)
            if self.status_code:
                return
            if time.monotonic() > deadline:
                raise EgressUnavailable(f'agent produced no response headers within {timeout:.0f}s')
            time.sleep(_CONSUME_POLL_S)

    def _next_line(self):
        if not self._buf:
            return None
        res = _rust_call('desktop_egress_split_line', {
            'buf_b64': base64.b64encode(self._buf).decode('ascii'),
        })
        if res['line'] is None:
            return None
        self._buf = base64.b64decode(res['rest_b64'])
        return res['line']

    def iter_lines(self, decode_unicode=True):
        while True:
            self._poll_frames()
            line = self._next_line()
            if line is not None:
                yield line
                continue
            if self._done:
                if self._buf:
                    tail, self._buf = self._buf, b''
                    yield tail.decode('utf-8', errors='replace')
                return
            self._check_watchdog()
            time.sleep(_CONSUME_POLL_S)

    def iter_content(self, chunk_size=64 << 10):
        limit = _rust_call('desktop_egress_clamp_chunk_size', {
            'chunk_size': sanitize_json(chunk_size, nonjson_as_null=False),
        })
        while True:
            self._poll_frames()
            while self._buf:
                chunk = self._buf[:limit]
                self._buf = self._buf[len(chunk):]
                yield chunk
            if self._done:
                return
            self._check_watchdog()
            time.sleep(_CONSUME_POLL_S)

    def read_all_text(self) -> str:
        from lib.llm.provider_error_body import read_error_body
        captured = read_error_body(self)
        if not captured.complete:
            self.close()
        return captured.text(self)

    def close(self):
        if self._closed:
            return
        self._closed = True
        self._done = True
        try:
            cancel_stream(self._cmd_id, self._agent_id, self._user_id)
        except Exception as e:
            logger.debug('[Egress] cancel on close failed for %s: %s', self._cmd_id[:8], e)


def open_stream(url: str, *, method: str = 'POST', headers: dict = None,
                body: bytes = b'', agent_id: str = None, user_id: str = '',
                log_prefix: str = '', target: str = 'subscription',
                loopback_port: int = 0, abort_check=None) -> EgressStreamReader:
    _check_target(url, target, loopback_port)
    user_id = _required_owner_scope(user_id)
    candidates = ([agent_id] if agent_id is not None
                  else route_candidates(url, user_id=user_id))
    from lib.desktop import enqueue_desktop_command
    body_b64 = base64.b64encode(body or b'').decode('ascii')
    last_err = None
    for cand in candidates:
        if cand == 'direct':
            break
        if abort_check and abort_check():
            from lib.llm.llm_errors import AbortedError
            raise AbortedError('desktop stream cancelled before enqueue')
        cmd_id = uuid.uuid4().hex
        built = _rust_call('desktop_egress_build_stream_params', {
            'url': url, 'method': method, 'headers': dict(headers or {}),
            'body_b64': body_b64, 'ttl_s': _EGRESS_STREAM_TTL_S,
            'stream_id': cmd_id, 'target': target,
        }, sanitize=True)
        params = built['params']
        enq_id, err = enqueue_desktop_command(
            'egress_http_stream', params, target_agent_id=cand, user_id=user_id,
            cmd_id=cmd_id, ttl=_EGRESS_STREAM_TTL_S,
        )
        if err:
            last_err = err
            _note_failure(cand)
            logger.info('[Egress] stream enqueue to agent %s failed: %s — trying next candidate',
                        cand[:8], err)
            continue
        reader = EgressStreamReader(cmd_id, cand, user_id)
        try:
            if abort_check is None:
                reader.wait_headers()
            else:
                reader.wait_headers(abort_check=abort_check)
        except EgressUnavailable as e:
            if reader._seq != 0:
                raise
            last_err = e
            _note_failure(cand)
            logger.info('[Egress] stream via agent %s produced no frames (%s) — trying next candidate',
                        cand[:8], e)
            cancel_stream(cmd_id, cand, user_id)
            continue
        _note_success(cand)
        logger.info('%s[Egress] stream %s %s via agent %s (cmd=%s)',
                    log_prefix, params['method'], built['host'], cand[:8], cmd_id[:8])
        return reader
    raise EgressUnavailable(f'all egress candidates failed (last: {last_err})')


def cancel_stream(cmd_id: str, agent_id: str, user_id: str = ''):
    from lib.desktop import enqueue_desktop_command
    _enq_id, err = enqueue_desktop_command(
        'egress_cancel', {'cmd_id': cmd_id}, target_agent_id=agent_id, user_id=user_id)
    if err:
        logger.debug('[Egress] cancel enqueue failed for %s: %s', cmd_id[:8], err)


_probe_bg_lock = threading.Lock()
_probe_bg_fired: set = set()
_BG_PROBE_URL = {
    'chatgpt.com': 'https://chatgpt.com/backend-api/codex/responses',
}


def _spawn_background_probe(host: str) -> None:
    with _probe_bg_lock:
        if host in _probe_bg_fired:
            return
        _probe_bg_fired.add(host)

    def _run():
        try:
            _probe_host(_BG_PROBE_URL.get(host, f'https://{host}/'))
        except Exception as e:
            logger.debug('[Egress] background probe of %s failed: %s', host, e)
        finally:
            with _probe_bg_lock:
                _probe_bg_fired.discard(host)

    threading.Thread(target=_run, daemon=True, name=f'egress-probe-{host[:20]}').start()


def egress_status(host: str, *, user_id: str = '') -> dict:
    host = (host or '').lower()
    from lib.network_routes import manager as route_manager, origin_key
    route_status = route_manager.status()
    origin = origin_key(f'https://{host}') or host
    route_specs = []
    try:
        from lib.proxy import subscription_route_specs
        probe_url = _BG_PROBE_URL.get(host, f'https://{host}/')
        route_specs = [
            {'route_id': r.route_id, 'label': r.label, 'mode': r.mode}
            for r in subscription_route_specs(probe_url)
        ]
    except Exception as e:
        logger.debug('[Egress] route diagnostics failed for %s: %s', host, e)
    verdict = _cached_probe_verdict(host)
    owner_scope = ''
    all_agents = []
    if verdict and verdict != 'ok':
        from lib.desktop import online_agents
        try:
            owner_scope = _required_owner_scope(user_id)
        except EgressUnavailable:
            owner_scope = ''
        all_agents = online_agents()
    eval_res = _rust_call('desktop_egress_status_eval', {
        'origin': origin, 'route_status': route_status, 'route_specs': route_specs,
        'verdict': verdict, 'owner_scope': owner_scope, 'all_agents': all_agents,
    }, sanitize=True)
    if eval_res['spawn_bg_probe']:
        _spawn_background_probe(host)
    return eval_res['result']


def egress_http(url: str, *, method: str = 'POST', headers: dict = None,
                body: bytes = b'', timeout: float = 30,
                user_id: str = '', agent_id: str = None,
                target: str = 'subscription', loopback_port: int = 0) -> EgressResponse:
    _check_target(url, target, loopback_port)
    user_id = _required_owner_scope(user_id)
    from lib.desktop import send_desktop_command
    built = _rust_call('desktop_egress_build_http_params', {
        'url': url, 'method': method, 'headers': dict(headers or {}),
        'body_b64': base64.b64encode(body or b'').decode('ascii'),
        'timeout': float(timeout), 'target': target, 'ttl_s': float(_EGRESS_HTTP_TTL_S),
    }, sanitize=True)
    params = built['params']
    last_err = None
    candidates = ([agent_id] if agent_id is not None
                  else route_candidates(url, user_id=user_id))
    for cand in candidates:
        if cand == 'direct':
            break
        logger.info('[Egress] routing %s %s via agent %s (user=%s)',
                    params['method'], built['host'], cand[:8], user_id or '(legacy)')
        result, error = send_desktop_command(
            'egress_http', params, timeout=built['bridge_timeout'],
            target_agent_id=cand, user_id=user_id, ttl=_EGRESS_HTTP_TTL_S,
        )
        if error or result is None:
            last_err = error or 'no result'
            logger.info('[Egress] agent %s bridge failure (%s) — trying next candidate',
                        cand[:8], last_err)
            continue
        decoded = _rust_call('desktop_egress_decode_http_response', {'result': result}, sanitize=True)
        if not decoded['ok']:
            last_err = decoded['error']
            logger.info('[Egress] agent %s %s failure (%s) — trying next candidate',
                        cand[:8], decoded['kind'], last_err)
            continue
        _note_success(cand)
        return EgressResponse(
            status=decoded['status'], headers=decoded['headers'],
            content=base64.b64decode(decoded['body_b64']),
            elapsed_ms=decoded['elapsed_ms'],
        )
    raise EgressUnavailable(f'all egress candidates failed (last: {last_err})')


def service_relay_request(
    owner_id: int | str, consumer_node_id: str, target: str, url: str,
    *, method: str = 'GET', headers: dict | None = None, body: bytes = b'',
    protocol: str = 'https', task_id: str | None = None, task_scope: str | None = None,
    data_classification: str = 'public', requires_source_egress: bool = False,
    target_class: str = 'node_service', timeout: float = 30,
) -> tuple[EgressResponse, dict]:
    from lib.desktop import fabric
    user_id = _required_owner_scope(owner_id)
    inventory = fabric.project_owner_inventory(user_id)['inventory']
    request_payload = _rust_call('desktop_egress_build_relay_request', {
        'consumer_node_id': str(consumer_node_id), 'target': str(target),
        'protocol': str(protocol), 'data_classification': str(data_classification),
        'requires_source_egress': bool(requires_source_egress),
        'task_id': task_id, 'task_scope': task_scope,
    })
    try:
        decision = fabric.network_place(inventory, request_payload)
    except fabric.FabricError as exc:
        raise EgressUnavailable(str(exc), reason=exc.code) from exc
    mode = str(decision['mode'])
    if mode in ('service_relay', 'task_scoped_egress', 'network_gateway'):
        response = egress_http(
            url, method=method, headers=headers, body=body, timeout=timeout,
            user_id=user_id, agent_id=str(decision['provider_node_id']), target=target_class,
        )
        return response, decision
    raise EgressUnavailable(
        f'network placement returned local mode {mode!r}; caller should connect directly',
        reason='direct_preferred',
    )

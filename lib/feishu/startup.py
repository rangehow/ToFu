"""lib/feishu/startup.py — Bot startup, WebSocket connection, and reconnection (Rust-backed)."""

import threading
import time

from lib.error_envelope import _rust_bridge as _bridge
import lib.feishu._state as _st
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['connection_status', 'is_bot_running', 'start_bot', 'start_bot_from_saved_config']

_bot_thread = None
_connection = {'state': 'disabled', 'detail': ''}
FEISHU_OPEN_PLATFORM_URL = 'https://open.feishu.cn/'


class _SessionEvidence:
    """Reports one session's first delivered event as a successful request."""

    def __init__(self, routes, route):
        self._routes, self._route, self._lock, self._reported = routes, route, threading.Lock(), False

    def event_delivered(self) -> None:
        with self._lock:
            if self._reported:
                return
            self._reported = True
        self._routes.report(FEISHU_OPEN_PLATFORM_URL, self._route, True)


_session_evidence: '_SessionEvidence | None' = None


def _event_delivered() -> None:
    if _session_evidence is not None:
        _session_evidence.event_delivered()


def _report(state: str, detail: str = '') -> None:
    global _connection
    _connection = {'state': state, 'detail': detail}


def _loop_step(event: str, **kw) -> dict:
    step = _bridge.call('fs_connection_loop_step', {'event': event, **kw})
    if step.get('should_report', True):
        _report(step['state'], step['detail'])
    return step


def _session_route():
    from requests.utils import get_environ_proxies
    from lib.proxy import network_route_specs
    specs = network_route_specs(FEISHU_OPEN_PLATFORM_URL)
    env = get_environ_proxies(FEISHU_OPEN_PLATFORM_URL)
    idx = _bridge.call('fs_select_session_route', {
        'route_ids': [r.route_id for r in specs],
        'has_env_proxy': bool(env.get('https') or env.get('all')),
    })['index']
    return specs[idx]


def _connection_loop(ws_client, *, routes=None, sleep=None) -> None:
    """Run SDK sessions back to back under the shared route policy."""
    global _session_evidence
    from lib.network_routes import is_safe_connect_failure
    if routes is None:
        from lib.network_routes import manager as routes
    sleep, url = sleep or time.sleep, FEISHU_OPEN_PLATFORM_URL
    while True:
        route = _session_route()
        if not routes.candidates(url, [route]):
            delay = routes.circuit_delay(url, route)
            logger.info('[FeishuBot] Waiting %.1fs for the shared route circuit via %s', delay, route.label)
            _loop_step('circuit_blocked', current_state=_connection['state'])
            sleep(delay)
            continue
        _session_evidence, failure_kind = _SessionEvidence(routes, route), 'session_failed'
        try:
            logger.info('[FeishuBot] Connecting via WebSocket (%s)...', route.label)
            _report('starting')
            ws_client.start()
            logger.info('[FeishuBot] WebSocket session ended')
            failure_kind = _loop_step('session_ended')['failure_kind']
        except KeyboardInterrupt:
            logger.info('[FeishuBot] Interrupted — shutting down')
            break
        except Exception as exc:
            failure_kind = _loop_step(
                'session_error', exc_type=type(exc).__name__, exc_msg=str(exc),
                is_connect_fail=bool(is_safe_connect_failure(exc)),
            )['failure_kind']
            logger.error('[FeishuBot] WebSocket error (%s): %s', failure_kind, exc, exc_info=True)
        finally:
            _session_evidence = None
        routes.report(url, route, False, failure_kind=failure_kind)


def is_bot_running() -> bool:
    return _bot_thread is not None and _bot_thread.is_alive()


def connection_status() -> dict:
    return _bridge.call('fs_connection_status', {
        'enabled': bool(_st.ENABLED), 'state': _connection['state'],
        'detail': _connection['detail'], 'bot_running': is_bot_running(),
    })


def _patch_websockets_ping_settings():
    import websockets
    orig = websockets.connect

    def _patched(*args, **kwargs):
        kwargs.setdefault('ping_interval', 30)
        kwargs.setdefault('ping_timeout', None)
        return orig(*args, **kwargs)

    try:
        websockets.connect = _patched
        logger.debug('[FeishuBot] Patched websockets.connect: ping_timeout=None')
    except Exception as exc:
        logger.warning('[FeishuBot] Failed to patch websockets ping: %s', exc, exc_info=True)


def start_bot() -> bool:
    """Start the Feishu bot on a background daemon thread."""
    global _bot_thread
    if is_bot_running():
        logger.info('[FeishuBot] Already running — not starting a second connection')
        return True
    if not _st.ENABLED:
        logger.info('[FeishuBot] Disabled — app_id / app_secret not configured')
        _report('disabled')
        return False
    _report('starting')

    def _run():
        try:
            import lark_oapi as lark
            from lark_oapi.adapter.websocket import WebSocket
        except ImportError as error:
            logger.error('[FeishuBot] The Lark SDK is unavailable: %s', error)
            _loop_step('sdk_missing', error=str(error))
            return
        from lib.feishu.events import handle_menu_event, handle_message_event
        _patch_websockets_ping_settings()
        handler = (
            lark.EventDispatcherHandler.builder('', '')
            .register_p2_im_message_receive_v1(lambda d: (_event_delivered(), handle_message_event(d))[1])
            .register_p1_application_bot_menu_v6(lambda d: (_event_delivered(), handle_menu_event(d))[1])
            .build()
        )
        ws = WebSocket.builder(_st.APP_ID, _st.APP_SECRET).event_handler(handler).log_level(lark.LogLevel.INFO).build()
        _connection_loop(ws)

    _bot_thread = threading.Thread(target=_run, daemon=True, name='feishu-bot')
    _bot_thread.start()
    logger.info('[FeishuBot] Bot thread started (lark_oapi loading in background...)')
    return True


def start_bot_from_saved_config() -> bool:
    """Apply ``server_config.json``'s ``feishu`` block, then start when enabled."""
    from lib import _SERVER_CONFIG_PATH
    from lib.json_store import read_json
    extracted = _bridge.call('fs_extract_saved_config_block', {'saved': read_json(_SERVER_CONFIG_PATH, default={})}, sanitize=True)
    if extracted['has_block']:
        changed = _st.apply_config(extracted['block'])
        logger.info('[FeishuBot] Applied saved server_config feishu block (creds_changed=%s, enabled=%s)', changed, _st.ENABLED)
    return start_bot()

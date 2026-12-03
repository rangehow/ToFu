"""Quart lifespan and request-child ownership backed by Rust transition policy."""
from __future__ import annotations

import asyncio
from collections.abc import Callable
from functools import lru_cache
import inspect
import time
from typing import Any

from lib.server_boot._tail_bridge import call as _tail_call

LifecycleHandler = Callable[[], Any]
_TUPLE_FIELDS = ('startup_handlers', 'shutdown_handlers', 'startup_completed', 'shutdown_completed')


def _apply_patch(state: dict[str, Any], patch: dict[str, Any]) -> None:
    for k, v in patch.items():
        if k in _TUPLE_FIELDS and isinstance(v, list):
            state[k] = tuple(v)
        elif k == 'shutdown_errors' and isinstance(v, list):
            state[k] = tuple(tuple(pair) for pair in v)
        else:
            state[k] = v


def _step(state: dict[str, Any], action: str, **extra: Any) -> dict[str, Any]:
    snap = {
        k: ([list(x) for x in v] if k == 'shutdown_errors' else list(v)) if isinstance(v, tuple) else v
        for k, v in state.items() if k != 'loop'
    }
    res = _tail_call('app.lifecycle_transition', {'action': action, 'state': snap, **extra})
    if res.get('patch'):
        _apply_patch(state, res['patch'])
    return res


def _reg_payload(existing: list[str], handler: LifecycleHandler, name: str | None) -> dict[str, Any]:
    return {
        'existing': existing, 'name': name, 'module': getattr(handler, '__module__', ''),
        'qualname': getattr(handler, '__qualname__', ''), 'repr': repr(handler),
    }


def _handler_name(handler: LifecycleHandler, name: str | None) -> str:
    return _tail_call('app.lifecycle_register_handler', _reg_payload([], handler, name))['resolved_name']


def _add_handler(app: Any, phase: str, handler: LifecycleHandler, *, name: str | None = None) -> bool:
    register_app_lifecycle(app)
    handlers = app.extensions[f'tofu_{phase}_handlers']
    res = _tail_call('app.lifecycle_register_handler', _reg_payload([n for n, _ in handlers], handler, name))
    if not res['added']:
        return False
    handlers.append((res['resolved_name'], handler))
    app.extensions['tofu_lifecycle'][f'{phase}_handlers'] = tuple(res['names'])
    return True


def add_startup_handler(app: Any, handler: LifecycleHandler, *, name: str | None = None) -> bool:
    return _add_handler(app, 'startup', handler, name=name)


def add_shutdown_handler(app: Any, handler: LifecycleHandler, *, name: str | None = None) -> bool:
    return _add_handler(app, 'shutdown', handler, name=name)


async def _invoke(handler: LifecycleHandler) -> None:
    result = handler()
    if inspect.isawaitable(result):
        await result


def register_app_lifecycle(app: Any) -> None:
    ext = app.extensions
    if ext.get('tofu_lifecycle_registered'):
        return
    state: dict[str, Any] = {'loop': None}
    _apply_patch(state, _tail_call('app.lifecycle_init_state', {}))
    ext.update(tofu_lifecycle_registered=True, tofu_lifecycle=state,
               tofu_startup_handlers=[], tofu_shutdown_handlers=[])

    async def _run_shutdown(*, final_status: str) -> BaseException | None:
        handlers = tuple(ext['tofu_shutdown_handlers'])
        begin = _step(state, 'shutdown_begin', handler_count=len(handlers))
        if begin['skip']:
            return None
        first_error = None
        for idx in begin['order']:
            name, handler = handlers[idx]
            state['current_handler'] = name
            try:
                await _invoke(handler)
                _step(state, 'shutdown_step_ok', name=name)
            except BaseException as exc:
                _step(state, 'shutdown_step_fail', name=name, error_repr=repr(exc))
                first_error = first_error or exc
        _step(state, 'shutdown_finish', final_status=final_status, now=time.time())
        state['loop'] = None
        return first_error

    @app.before_serving
    async def _tofu_startup() -> None:
        if _step(state, 'startup_begin', now=time.time())['skip']:
            return
        state['loop'] = asyncio.get_running_loop()
        try:
            for name, handler in tuple(ext['tofu_startup_handlers']):
                state['current_handler'] = name
                await _invoke(handler)
                _step(state, 'startup_step_ok', name=name)
        except BaseException:
            _step(state, 'startup_fail')
            await _run_shutdown(final_status='startup_failed')
            raise
        _step(state, 'startup_finish')

    @app.after_serving
    async def _tofu_shutdown() -> None:
        if (err := await _run_shutdown(final_status='stopped')) is not None:
            raise err


__all__ = ['add_shutdown_handler', 'add_startup_handler', 'register_app_lifecycle']


@lru_cache(maxsize=1)
def owned_asgi_http_connection_class():
    from quart.asgi import ASGIHTTPConnection

    class PeerDisconnected(ConnectionResetError):
        pass

    def _tag(o: Any) -> str:
        if isinstance(o, PeerDisconnected):
            return 'peer_disconnected'
        if isinstance(o, asyncio.CancelledError):
            return 'cancelled'
        return 'error' if isinstance(o, BaseException) else 'ok'

    class OwnedHTTPConnection(ASGIHTTPConnection):
        async def handle_messages(self, request_value, receive):
            while True:
                msg = await receive()
                if msg['type'] == 'http.request':
                    append_async = getattr(request_value.body, 'append_async', None)
                    chunk = msg.get('body', b'')
                    await append_async(chunk) if append_async is not None else request_value.body.append(chunk)
                    if not msg.get('more_body', False):
                        request_value.body.set_complete()
                elif msg['type'] == 'http.disconnect':
                    return

        async def __call__(self, receive, send):
            async def send_to_peer(message):
                try:
                    await send(message)
                except (ConnectionResetError, BrokenPipeError) as error:
                    raise PeerDisconnected(str(error)) from error

            req = self._create_request_from_scope(send_to_peer)
            body = getattr(req, 'body', None)
            if (hint := getattr(body, 'configure_memory_hint', None)) is not None:
                hint(self.app.extensions.get('tofu_http_body_memory_hint', 64 * 1024))
            if hasattr(body, 'transport_owned'):
                body.transport_owned = True
            tasks: list[asyncio.Future] = []

            def spawn(coro):
                try:
                    task = asyncio.ensure_future(coro)
                except BaseException:
                    coro.close()
                    raise
                tasks.append(task)
                return task

            try:
                spawn(self.handle_messages(req, receive))
                spawn(self.handle_request(req, send_to_peer))
                _, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for t in pending:
                    t.cancel()
                outcomes = await asyncio.gather(*tasks, return_exceptions=True)
                plan = _tail_call('app.asgi_classify_outcomes', {'outcomes': [_tag(o) for o in outcomes], 'cleanup': False})
                for _ in range(plan['debug_count']):
                    self.app.logger.debug('HTTP peer disconnected during response send')
                if plan['reraise_index'] is not None:
                    raise outcomes[plan['reraise_index']]
            finally:
                if unfinished := [t for t in tasks if not t.done()]:
                    for t in unfinished:
                        t.cancel()
                    outcomes = await asyncio.gather(*unfinished, return_exceptions=True)
                    plan = _tail_call('app.asgi_classify_outcomes', {'outcomes': [_tag(o) for o in outcomes], 'cleanup': True})
                    for _ in range(plan['debug_count']):
                        self.app.logger.debug('HTTP peer disconnected during response send')
                    for i in plan['error_indices']:
                        self.app.logger.error('HTTP child cleanup failed', exc_info=(type(outcomes[i]), outcomes[i], outcomes[i].__traceback__))
                if (close_async := getattr(body, 'close_async', None)) is not None:
                    await close_async()
                elif (close_body := getattr(body, 'close', None)) is not None:
                    close_body()

    return OwnedHTTPConnection

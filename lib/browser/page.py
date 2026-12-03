"""Unified high-level page API over the versioned Browser Bridge (Rust-backed planner)."""

from __future__ import annotations

from contextlib import contextmanager
import time

from . import _rust_bridge
from .access import require_access
from .protocol import BrowserCapability, RESEARCH_CAPABILITIES, require_capabilities
from .sessions import BrowserSessionLease, bind_lease_tab, release_browser_lease
from .site_scope import SiteScope


class BrowserCommandError(RuntimeError):
    pass


class BrowserOperationStopped(BrowserCommandError):
    """Task cancellation, deadline or lease lifetime forbids further work."""


class BrowserPage:
    """One leased browser tab with structured action receipts."""

    _CLEANUP_COMMANDS = frozenset({'close_tab', 'network_capture_stop'})

    def __init__(self, lease: BrowserSessionLease, *, sender=None, default_active: bool = False,
                 deadline: float | None = None, reuse_tab: bool = False, cancel_event=None):
        from .queue import send_browser_command
        self.lease = lease
        self._raw_send = sender or send_browser_command
        self._deadline, self._reuse_tab, self._cancel_event = deadline, bool(reuse_tab), cancel_event
        self._url, self._default_active, self._site_scopes = '', bool(default_active), ()

    @contextmanager
    def site_scope(self, scope: SiteScope):
        previous = self._site_scopes
        self._site_scopes = (*previous, scope)
        try:
            yield self
        finally:
            self._site_scopes = previous

    def _remaining_execution_time(self) -> float | None:
        if self._cancel_event is not None and self._cancel_event.is_set():
            raise BrowserOperationStopped('Browser task cancelled')
        if self._deadline is None:
            return None
        remaining = self._deadline - time.monotonic()
        if remaining <= 0:
            raise BrowserOperationStopped('Browser workflow deadline exceeded')
        return remaining

    def _send(self, command, params=None, *, timeout=30, **route):
        cleanup = command in self._CLEANUP_COMMANDS
        if not cleanup:
            remaining = self._remaining_execution_time()
            if self._cancel_event is not None:
                route['cancel_event'] = self._cancel_event
            if remaining is not None:
                timeout = min(timeout, remaining)
        result, error = self._raw_send(command, params, timeout=timeout, **route)
        if error and not cleanup:
            self._remaining_execution_time()
        return result, error

    @property
    def tab_id(self) -> int | None:
        return self.lease.tab_id

    @property
    def current_url(self) -> str:
        return self._url

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close(reason='error' if exc else 'complete')
        return False

    def _require(self, *capabilities) -> None:
        if not self.lease.active:
            raise BrowserOperationStopped('Browser lease has already been released')
        if self.lease.expires_at and self.lease.expires_at <= time.time():
            release_browser_lease(self.lease, reason='timeout', sender=self._send)
            raise BrowserOperationStopped('Browser lease expired')
        require_capabilities(self.lease.client_id, capabilities)

    def _authorize(self, access: str, url: str | None = None, *, redirect=False) -> None:
        target = url or self._url
        for scope in self._site_scopes:
            scope.require(target, redirect=redirect or url is None)
        if target:
            require_access(self.lease.owner_user_id, target, access=access,
                           client_id=self.lease.client_id, profile=self.lease.profile)

    def authorize_read_source(self, url: str) -> None:
        self._require()
        self._remaining_execution_time()
        self._authorize('read', url=url)

    def _state(self, *, frame_id: int | None = None) -> dict:
        if self.tab_id is None:
            return {'tabId': None, 'url': self._url}
        params = {'tabId': self.tab_id, **({'frameId': frame_id} if frame_id is not None else {})}
        result, error = self._send('page_state', params, timeout=8,
                                   client_id=self.lease.client_id, owner_user_id=self.lease.owner_user_id)
        if error:
            return {'tabId': self.tab_id, 'url': self._url, 'stateError': str(error)}
        if isinstance(result, dict):
            self._url = str(result.get('url') or self._url)
            return result
        return {'tabId': self.tab_id, 'url': self._url}

    def _authorize_frame(self, state: dict, frame_id: int, access: str, *, redirect=False) -> dict:
        frame = _rust_bridge.call('page_validate_frame_state', {'state': state, 'frame_id': int(frame_id)}, sanitize=True)
        self._authorize(access, url=frame['url'], redirect=redirect)
        return frame

    def _run(self, command: str, params: dict | None = None, *, capability: BrowserCapability | str | None = None,
             access: str | None = 'read', timeout: int = 25, trusted_read: bool = False, receipt: bool = True) -> dict:
        if (params or {}).get('frameId') is not None:
            self._require(BrowserCapability.IFRAMES, BrowserCapability.FRAME_AUTHORITY)
        prep = _rust_bridge.call('page_prepare_run', {
            'command': command, 'params': dict(params or {}), 'tab_id': self.tab_id,
            'access': access, 'trusted_read': bool(trusted_read), 'current_url': self._url,
        }, sanitize=True)
        if capability:
            self._require(capability, BrowserCapability.SNAPSHOT)
        payload, frame_id, actual_access = dict(prep['payload']), prep.get('frame_id'), prep.get('actual_access')
        if actual_access is not None:
            before = None
            if prep['need_before_state']:
                before = self._state(frame_id=frame_id)
                if before.get('stateError') or not before.get('url'):
                    raise BrowserCommandError('Cannot verify current page URL before browser action')
                if not payload.get('expectedDomain') and self._url:
                    from .access import normalize_domain
                    dom = normalize_domain(self._url)
                    if dom:
                        payload['expectedDomain'] = dom
            self._authorize(prep['page_authorize'])
            if prep['has_frame_id']:
                payload['expectedDocumentId'] = self._authorize_frame(before, frame_id, actual_access)['documentId']
        result, error = self._send(command, payload, timeout=timeout,
                                   client_id=self.lease.client_id, owner_user_id=self.lease.owner_user_id)
        if error:
            raise BrowserCommandError(str(error))
        state = (result.get('page') if isinstance(result, dict) and isinstance(result.get('page'), dict)
                 else (self._state(frame_id=frame_id) if receipt else None))
        if isinstance(state, dict):
            self._url = str(state.get('url') or self._url)
            if actual_access is not None:
                self._authorize('read')
                if prep['has_frame_id']:
                    self._authorize_frame(state, frame_id, 'read', redirect=True)
        return {'ok': True, 'result': result, 'page': state, 'lease': self.lease.public_dict()}

    def _run_spec(self, method: str, args: dict, *, trusted_read: bool = False) -> dict:
        spec = _rust_bridge.call('page_build_command', {'method': method, 'args': args}, sanitize=True)
        cap = BrowserCapability(spec['capability']) if spec.get('capability') else None
        return self._run(spec['command'], spec['params'], capability=cap, access=spec['access'],
                         timeout=int(spec['timeout']), trusted_read=trusted_read, receipt=bool(spec['receipt']))

    def new_tab(self, url: str = 'about:blank', *, active: bool | None = None) -> dict:
        self._require(BrowserCapability.TABS, BrowserCapability.SNAPSHOT)
        if self._reuse_tab and self.tab_id is not None and url != 'about:blank':
            state = self._state()
            if not state.get('stateError') and state.get('url') == url:
                self._authorize('read')
                return {'ok': True, 'result': state, 'page': state, 'lease': self.lease.public_dict()}
            return self.navigate(url)
        if url != 'about:blank':
            self._authorize('read', url=url)
        result, error = self._send(
            'create_tab', {'url': url, 'active': self._default_active if active is None else bool(active),
                           'waitForLoad': url != 'about:blank', 'timeoutMs': 15_000},
            timeout=20, client_id=self.lease.client_id, owner_user_id=self.lease.owner_user_id)
        if error:
            raise BrowserCommandError(str(error))
        created = _rust_bridge.call('page_validate_created_tab', {'result': result, 'fallback_url': url}, sanitize=True)
        bind_lease_tab(self.lease, int(created['id']))
        self._url = str(created['url'])
        state = self._state()
        if url != 'about:blank':
            self._authorize('read')
        return {'ok': True, 'result': result, 'page': state, 'lease': self.lease.public_dict()}

    def bind(self, tab_id: int) -> dict:
        self._require(BrowserCapability.TABS, BrowserCapability.SNAPSHOT)
        bind_lease_tab(self.lease, int(tab_id))
        state = self._state()
        self._authorize('read')
        return {'ok': True, 'result': state, 'page': state, 'lease': self.lease.public_dict()}

    def bind_active(self) -> dict:
        self._require(BrowserCapability.TABS, BrowserCapability.SNAPSHOT)
        result, error = self._send('list_tabs', {}, timeout=8, client_id=self.lease.client_id, owner_user_id=self.lease.owner_user_id)
        if error:
            raise BrowserCommandError(str(error))
        tab = _rust_bridge.call('page_pick_active_tab', {'tabs': result}, sanitize=True)
        self._url = str(tab['url'])
        return self.bind(int(tab['id']))

    def switch(self, tab_id: int | None = None) -> dict:
        if tab_id is not None:
            self.bind(tab_id)
        return self._run_spec('switch', {})

    def close_tab(self) -> dict:
        if self.tab_id is None:
            return {'ok': True, 'result': {'closed': []}, 'page': None, 'lease': self.lease.public_dict()}
        out = self._run('close_tab', {'tabId': self.tab_id}, capability=BrowserCapability.TABS, access=None, receipt=False)
        bind_lease_tab(self.lease, None)
        return out

    def navigate(self, url: str, *, wait: bool = True) -> dict:
        self._require(BrowserCapability.NAVIGATE)
        self._authorize('read', url=url)
        self._url = url
        return self._run_spec('navigate', {'url': url, 'wait': bool(wait)})

    def snapshot(self, *, max_elements: int = 250, frame_id: int | None = None) -> dict:
        return self._run_spec('snapshot', {'max_elements': int(max_elements), 'frame_id': frame_id})

    def read(self, *, selector: str = '', max_chars: int = 60_000, frame_id: int | None = None) -> dict:
        return self._run_spec('read', {'selector': selector, 'max_chars': int(max_chars), 'frame_id': frame_id})

    @staticmethod
    def _target(selector: str = '', ref: str = '') -> dict:
        return {'ref': str(ref)} if ref else ({'selector': str(selector)} if selector else (_ for _ in ()).throw(ValueError('selector or ref is required')))

    def click(self, *, selector: str = '', ref: str = '', trusted_read=False, frame_id: int | None = None) -> dict:
        return self._run_spec('click', {'selector': selector, 'ref': ref, 'frame_id': frame_id}, trusted_read=trusted_read)

    def fill(self, value: str, *, selector: str = '', ref: str = '', trusted_read=False, frame_id: int | None = None) -> dict:
        return self._run_spec('fill', {'selector': selector, 'ref': ref, 'value': str(value), 'frame_id': frame_id}, trusted_read=trusted_read)

    def press(self, keys: str, *, selector: str = '', ref: str = '', trusted_read=False, frame_id: int | None = None) -> dict:
        return self._run_spec('press', {'keys': str(keys), 'selector': selector, 'ref': ref, 'frame_id': frame_id}, trusted_read=trusted_read)

    def select(self, value: str | list[str], *, selector: str = '', ref: str = '', trusted_read=False, frame_id: int | None = None) -> dict:
        return self._run_spec('select', {'selector': selector, 'ref': ref, 'value': value, 'frame_id': frame_id}, trusted_read=trusted_read)

    def scroll(self, *, direction='down', amount=700, selector: str = '', trusted_read=False, frame_id: int | None = None) -> dict:
        return self._run_spec('scroll', {'direction': direction, 'amount': int(amount), 'selector': selector, 'frame_id': frame_id}, trusted_read=trusted_read)

    def wait(self, *, selector: str = '', condition='visible', timeout=10, frame_id: int | None = None) -> dict:
        return self._run_spec('wait', {'selector': selector, 'condition': condition, 'timeout': float(timeout), 'frame_id': frame_id})

    def execute(self, expression: str, *, args: dict | list | None = None, frame_id: int | None = None, trusted_read=False) -> dict:
        return self._run_spec('execute', {'expression': str(expression), 'args': args or {}, 'frame_id': frame_id}, trusted_read=trusted_read)

    def start_network_capture(self, *, url_patterns=None, capture_bodies: bool = True) -> dict:
        if capture_bodies:
            self._require(BrowserCapability.NETWORK_BODY)
        out = self._run('network_capture_start', {'urlPatterns': list(url_patterns or []), 'captureBodies': bool(capture_bodies)},
                        capability=BrowserCapability.NETWORK_CAPTURE)
        capture_id = (out.get('result') or {}).get('captureId') if isinstance(out.get('result'), dict) else None
        if capture_id:
            self.lease.network_captures.add(str(capture_id))
        return out

    def stop_network_capture(self, capture_id: str) -> dict:
        out = self._run('network_capture_stop', {'captureId': str(capture_id)}, capability=BrowserCapability.NETWORK_CAPTURE, access=None)
        self.lease.network_captures.discard(str(capture_id))
        return out

    def research(self, url: str, *, max_chars=60_000, max_scrolls=4, max_pages=3, pagination='auto') -> dict:
        self._require(*RESEARCH_CAPABILITIES)
        self._authorize('read', url=url)
        spec = _rust_bridge.call('page_build_command', {
            'method': 'research', 'args': {'url': str(url), 'max_chars': int(max_chars), 'max_scrolls': int(max_scrolls),
                                           'max_pages': int(max_pages), 'pagination': str(pagination)},
        })
        result, error = self._send(spec['command'], spec['params'], timeout=int(spec['timeout']),
                                   client_id=self.lease.client_id, owner_user_id=self.lease.owner_user_id)
        if error:
            raise BrowserCommandError(str(error))
        if isinstance(result, dict) and result.get('url'):
            self._authorize('read', url=str(result['url']), redirect=True)
        return {'ok': True, 'result': result,
                'page': _rust_bridge.call('page_validate_research_result', {'result': result}, sanitize=True),
                'lease': self.lease.public_dict()}

    def upload(self, data_base64: str, *, filename: str, mime_type='application/octet-stream', selector: str = '', ref: str = '') -> dict:
        return self._run_spec('upload', {'selector': selector, 'ref': ref, 'data_base64': data_base64, 'filename': filename, 'mime_type': mime_type})

    def wait_download(self, download_id: int, *, timeout=60) -> dict:
        return self._run_spec('wait_download', {'download_id': int(download_id), 'timeout': float(timeout)})

    def screenshot(self, *, full_page=True, format='png', quality=90) -> dict:
        return self._run_spec('screenshot', {'full_page': bool(full_page), 'format': format, 'quality': int(quality)})

    def close(self, *, reason='complete') -> None:
        release_browser_lease(self.lease, reason=reason, sender=self._send)


__all__ = ['BrowserPage', 'BrowserCommandError']

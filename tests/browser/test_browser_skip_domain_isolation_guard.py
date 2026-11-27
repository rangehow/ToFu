"""Prove the visual skip-domain case is gated before external effects."""
from http.server import BaseHTTPRequestHandler
import json
import socket
import subprocess
from types import SimpleNamespace

import pytest

pytestmark = pytest.mark.unit


class ReachedFakeServerStart(Exception):
    """The real visual body reached the fake server-thread start seam."""


class MemoryPath:
    def __init__(self, value, trace):
        self.value = value
        self.trace = trace

    def __truediv__(self, child):
        return MemoryPath(f'{self.value}/{child}', self.trace)

    def __str__(self):
        return self.value

    def write_text(self, value, **_kwargs):
        self.trace.append(('policy', str(self), json.loads(value)))
        return len(value)


def _install_effect_fakes(patch, visual, trace):
    archive = object()

    def forbidden(name):
        def fail(*_args, **_kwargs):
            raise AssertionError(f'unexpected external effect: {name}')
        return fail

    def fake_bundle(root, destination, *, store):
        assert root == visual.ROOT and str(destination) == '/memory/checkout'
        assert store is False
        trace.append(('package', str(destination), store))
        return archive

    class FakeZip:
        def __init__(self, value):
            assert value is archive
            trace.append(('zip-open',))

        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return False

        def extractall(self, destination):
            trace.append(('extract', str(destination)))

    class FakeServer:
        def __init__(self, address, handler):
            assert address == ('127.0.0.1', 0)
            assert issubclass(handler, BaseHTTPRequestHandler)
            trace.append(('server', address))

        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return False

        def serve_forever(self):
            raise AssertionError('fake server must not run')

    class FakeThread:
        def __init__(self, *, target, daemon):
            assert target.__func__ is FakeServer.serve_forever
            assert isinstance(target.__self__, FakeServer) and daemon is True
            trace.append(('thread',))

        def start(self):
            trace.append(('thread-start',))
            raise ReachedFakeServerStart

    class ForbiddenSocket(socket.socket):
        def __init__(self, *_args, **_kwargs):
            forbidden('socket')()

    patch.setattr(visual, 'build_extension_bundle', fake_bundle)
    patch.setattr(visual, 'zipfile', SimpleNamespace(ZipFile=FakeZip))
    patch.setattr(visual, 'LoopbackThreadingHTTPServer', FakeServer)
    patch.setattr(visual, 'Thread', FakeThread)
    patch.setattr(visual, 'sync_playwright', forbidden('playwright'))
    patch.setattr(visual, 'ensure_chromium_env', forbidden('chromium-env'))
    patch.setattr(visual, 'headed_chromium_executable', forbidden('browser-executable'))
    patch.setattr(socket, 'socket', ForbiddenSocket)
    patch.setattr(socket, 'socketpair', forbidden('socketpair'))
    patch.setattr(socket, 'create_connection', forbidden('connection'))
    patch.setattr(socket, 'getaddrinfo', forbidden('dns'))
    patch.setattr(subprocess, 'Popen', forbidden('subprocess'))


def test_visual_case_refuses_before_network_packaging_or_browser():
    from tests.browser import test_browser_skip_domain_chromium as visual

    assert visual.pytestmark.name == 'visual'
    case = visual.test_blocked_policy_never_dispatches_chromium_and_empty_policy_recovers

    # Positive control: bypass only the guard *inside this fake invocation*.
    # The unchanged visual body still reaches the server-start seam.
    trace = []
    with pytest.MonkeyPatch.context() as patch:
        _install_effect_fakes(patch, visual, trace)
        patch.setattr(visual, '_require_isolated_chromium', lambda: None)
        with pytest.raises(ReachedFakeServerStart):
            case(MemoryPath('/memory', trace), patch)
    assert trace == [
        ('policy', '/memory/server_config.json', {
            'search': {'skip_domains_schema': 2, 'skip_domains': ['localhost']}}),
        ('package', '/memory/checkout', False), ('zip-open',),
        ('extract', '/memory/extension'), ('server', ('127.0.0.1', 0)),
        ('thread',), ('thread-start',),
    ]

    # Real guard: skip before even fake policy writes, packaging, or server.
    trace = []
    with pytest.MonkeyPatch.context() as patch:
        _install_effect_fakes(patch, visual, trace)
        with pytest.raises(pytest.skip.Exception, match='network and IPC isolation'):
            case(MemoryPath('/memory', trace), patch)
    assert trace == []

"""Settings-to-fetch trailing slash regression, entirely inside scratch state."""
import os
from pathlib import Path
import subprocess
import sys
import textwrap

import pytest

pytestmark = pytest.mark.unit


def test_real_saved_rule_reload_and_prepared_fetch_never_open_a_socket(tmp_path):
    root = Path(__file__).resolve().parents[2]
    env = {
        'HOME': str(tmp_path),
        'PATH': os.environ.get('PATH', ''),
        'PYTHONPATH': f'{root / "packages/tofu-search"}{os.pathsep}{root}',
        'PYTHONDONTWRITEBYTECODE': '1',
        'TOFU_DATA_DIR': str(tmp_path / 'sandbox' / 'data'),
    }
    script = textwrap.dedent('''
        import json
        import os
        import socket

        # Establish the prohibition before importing requests, search or lib.
        # Subclassing preserves ssl's SSLSocket base class but no socket can be
        # created. Also forbid resolver helpers if a caller attempts DNS.
        attempts = []
        original_socket = socket.socket
        class ForbiddenSocket(original_socket):
            def __init__(self, *args, **kwargs):
                attempts.append('socket')
                raise AssertionError('socket creation forbidden')
        def forbidden(*args, **kwargs):
            attempts.append('dns or connection')
            raise AssertionError('DNS and connections forbidden')
        socket.socket = ForbiddenSocket
        socket.getaddrinfo = forbidden
        socket.create_connection = forbidden

        import lib
        import requests
        import lib.search.search_settings as settings
        from tofu_search.config import SearchConfig, bind_call_config
        from tofu_search.fetch import core, utils

        # urllib3 probes IPv6 socket availability while importing. The socket
        # guard blocks that probe too; count it separately from the operation.
        blocked_startup_attempts = len(attempts)
        attempts.clear()

        # Real operator writer, real disk persistence, and real lib.reload_config.
        # Only audit logging is replaced; TOFU_DATA_DIR is a child-owned scratch.
        settings.audit_log = lambda *args, **kwargs: None
        root = os.path.realpath(os.environ['TOFU_DATA_DIR'])
        assert os.path.realpath(settings._CONFIG_FILE).startswith(root + os.sep)
        assert settings._CONFIG_FILE == lib._SERVER_CONFIG_PATH
        rule = 'audit.example.test/restricted/'
        result = settings.apply_updates({'block_domain': rule})
        assert result['ok'], result
        assert result['effective']['skip_domains'] == [rule]
        with open(settings._CONFIG_FILE, encoding='utf-8') as stream:
            persisted = json.load(stream)
        assert persisted['search']['skip_domains'] == [rule]
        assert lib.SKIP_DOMAINS == {rule}

        seen = []
        def transport(_adapter, _wire_send, request, **kwargs):
            seen.append(request.url)
            response = requests.Response()
            response.status_code = 200
            response.url = request.url
            response.request = request
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"body":"synthetic allowed sibling"}'
            response._content_consumed = True
            return response
        utils._host_is_safe = lambda host: True
        core._host_is_safe = lambda host: True
        core._get_reader = lambda *args, **kwargs: None
        core._try_browser_fetch = lambda *args, **kwargs: None
        core._try_playwright_fallback = lambda *args, **kwargs: None
        core._try_authenticated_fetch = lambda *args, **kwargs: None
        cfg = SearchConfig(requests_transport=transport,
                           skip_domains=set(lib.SKIP_DOMAINS),
                           block_private_addresses=False, proxy_url='',
                           proxy_dual_attempt=False)
        allowed = 'https://audit.example.test/restrictedness/data.json'
        denied = 'https://audit.example.test/restricted/data.json'
        with bind_call_config(cfg):
            allow_diag, deny_diag = {}, {}
            body = core.fetch_page_content(allowed, max_chars=0, diag=allow_diag)
            denied_body = core.fetch_page_content(denied, max_chars=0, diag=deny_diag)
        print(json.dumps({'allowed_requests': seen.count(allowed),
                          'denied_requests': seen.count(denied),
                          'allow_reason': allow_diag.get('reason'),
                          'deny_reason': deny_diag.get('reason'),
                          'blocked_import_socket_probes': blocked_startup_attempts,
                          'operation_socket_or_dns_attempts': attempts}), flush=True)
        assert seen == [allowed], seen
        assert 'synthetic allowed sibling' in body
        assert denied_body is None and deny_diag['reason'] == 'skip_domain'
        assert attempts == []
        wider_rule = 'audit.example.test/restricted'
        added = settings.apply_updates({'block_domain': wider_rule})
        assert added['ok'] and set(added['effective']['skip_domains']) == {rule, wider_rule}
        removed = settings.apply_updates({'unblock_domain': wider_rule})
        assert removed['ok'] and removed['effective']['skip_domains'] == [rule]
        with open(settings._CONFIG_FILE, encoding='utf-8') as stream:
            assert json.load(stream)['search']['skip_domains'] == [rule]
        assert lib.SKIP_DOMAINS == {rule}
        assert attempts == []
    ''')
    result = subprocess.run([sys.executable, '-c', script], env=env, text=True,
                            capture_output=True, check=False)
    print(result.stdout)
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(('removed', 'remaining'), [
    ('audit.example.test/restricted', 'audit.example.test/restricted/'),
    ('audit.example.test/restricted/', 'audit.example.test/restricted'),
])
def test_unblock_only_removes_the_requested_slash_scope(tmp_path, monkeypatch, removed, remaining):
    import json

    import lib
    from lib.search import search_settings

    path = tmp_path / 'server_config.json'
    path.write_text(json.dumps({'search': {'skip_domains': [removed, remaining],
                                          'skip_domains_schema': 2}}))
    monkeypatch.setattr(search_settings, '_CONFIG_FILE', str(path))
    monkeypatch.setattr(search_settings, 'audit_log', lambda *_args, **_kwargs: None)
    monkeypatch.setattr(lib, 'reload_config', lambda: None)
    result = search_settings.apply_updates({'unblock_domain': removed})
    assert result['ok'], result
    assert json.loads(path.read_text())['search']['skip_domains'] == [remaining]


def test_host_and_generated_authorities_agree_on_separator():
    from lib.search.url_blocklist import blocked_url as host
    from tofu_search.generated_url_blocklist import blocked_url as package

    entry = 'audit.example.test/**/restricted/'
    for url, expected in [
        ('https://audit.example.test/restricted/data', True),
        ('https://audit.example.test/a/restricted/data', True),
        ('https://audit.example.test/a/restrictedness/data', False),
        ('https://audit.example.test/restricted', False),
    ]:
        assert bool(host(url, [entry])) is expected
        assert bool(package(url, [entry])) is expected

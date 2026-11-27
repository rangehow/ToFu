"""Partial Settings Saves preserve saved search members they omit.

The real ``routes.config.apply_server_config`` body, its real locked JSON writer,
and the same reader boundary a new request uses run only against a caller-owned
scratch config root. Each effect runs in a fresh, socket-forbidden child process
so no module state or global fetcher configuration leaks between cases. The
in-memory Requests transport counts would-be sends; no socket, DNS or browser is
ever used. Omitted ``skip_domains`` must preserve a ban; an explicit ``[]`` is
an authorized clear and its positive control reaches the transport.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import textwrap

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]
RULE = 'audit.example.test/restricted/'
GATEWAY = {'enabled': True, 'id': 'alpha', 'sources': ['one-search']}

_HARNESS = textwrap.dedent('''
    import asyncio
    import json
    import os
    from collections import Counter

    attempts = Counter()
    def no_net(event, args):
        if event.startswith('socket.'):
            attempts[event] += 1
            # urllib3 probes IPv6 availability at import; that probe creates no
            # socket object here. Every connection/DNS operation stays blocked.
            # The probe only asks for the socket family constant; it does not
            # create a usable socket, and all other socket events stay blocked.
            if event == 'socket.__new__':
                raise OSError('socket and DNS are forbidden in this audit')
            raise OSError('socket and DNS are forbidden in this audit')
    import sys
    sys.addaudithook(no_net)

    # A Quart request context does not need the selector self-pipe; keeping it
    # socket-free lets the whole process share the audit prohibition.
    class SocketFreeLoop(asyncio.SelectorEventLoop):
        def _make_self_pipe(self): self._ssock = self._csock = None
        def _close_self_pipe(self): pass
        def _write_to_self(self): pass
    class Policy(asyncio.DefaultEventLoopPolicy):
        def new_event_loop(self): return SocketFreeLoop()
    asyncio.set_event_loop_policy(Policy())

    from quart import Quart
    import requests
    import lib
    import lib.log
    import routes.config as route

    lib.log.audit_log = lambda *args, **kwargs: None
    path = route._SERVER_CONFIG_PATH

    def write(document):
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, 'w', encoding='utf-8') as stream:
            json.dump(document, stream)

    def saved():
        with open(path, encoding='utf-8') as stream:
            return json.load(stream)

    def save(payload):
        async def call():
            app = Quart(__name__)
            async with app.app_context():
                response, status = route.apply_server_config(dict(payload))
                return status, json.loads((await response.get_data()) or b'{}')
        return asyncio.run(call())

    def transport_count(bans):
        from tofu_search.config import SearchConfig, bind_call_config
        from tofu_search.fetch import core, utils
        seen = []
        def transport(_adapter, _wire_send, request, **kwargs):
            seen.append(request.url)
            response = requests.Response()
            response.status_code = 200
            response.url = request.url
            response.request = request
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"body":"synthetic document"}'
            response._content_consumed = True
            return response
        with bind_call_config(SearchConfig(
                requests_transport=transport, skip_domains=set(bans),
                block_private_addresses=False, proxy_url='',
                proxy_dual_attempt=False)):
            diag = {}
            core.fetch_page_content(config['url'], max_chars=0, diag=diag)
        return len(seen), diag

    config = json.loads(os.environ['PARTIAL_SAVE_CASE'])
    write(config['seed'])
    before_count, before_diag = transport_count(config['seed_bans'])
    results = []
    for payload in config['saves']:
        status, body = save(payload)
        results.append({'status': status, 'body': body})
    after_count, after_diag = transport_count(config['after_bans'])
    fresh = saved()
    print(json.dumps({
        'before_count': before_count, 'before_diag': before_diag,
        'after_count': after_count, 'after_diag': after_diag,
        'saved': fresh, 'results': results,
        'blocked_socket_events': dict(attempts),
    }), flush=True)
''')


def _run_case(tmp_path, case):
    env = {
        'HOME': str(tmp_path),
        'PATH': os.environ.get('PATH', ''),
        'PYTHONPATH': f'{ROOT / "packages/tofu-search"}{os.pathsep}{ROOT}',
        'PYTHONDONTWRITEBYTECODE': '1',
        'TOFU_DATA_DIR': str(tmp_path / 'sandbox' / 'data'),
        'PARTIAL_SAVE_CASE': json.dumps(case),
    }
    result = subprocess.run([sys.executable, '-c', _HARNESS], env=env,
                            text=True, capture_output=True, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    return json.loads(result.stdout.strip().splitlines()[-1])


def _seed(search=None):
    return {'search': search if search is not None else {
                'skip_domains': [RULE], 'skip_domains_schema': 2,
                'gateway': GATEWAY, 'fetch_skip_domains': ['optimizer.example']},
            'unrelated': {'keep': True}}


def _case(saves, *, seed=None, seed_bans=(RULE,), after_bans=(RULE,)):
    return {'seed': _seed() if seed is None else seed,
            'url': 'https://audit.example.test/restricted/data.json',
            'saves': saves, 'seed_bans': list(seed_bans),
            'after_bans': list(after_bans)}


def test_omitted_bans_survive_a_real_gateway_only_save(tmp_path):
    result = _run_case(tmp_path, _case([
        {'search': {'gateway': {'enabled': False, 'id': 'alpha',
                                'sources': ['one-search']}}}]))
    assert result['before_count'] == result['after_count'] == 0
    assert result['before_diag']['reason'] == 'skip_domain'
    assert result['after_diag']['reason'] == 'skip_domain'
    search = result['saved']['search']
    assert search['skip_domains'] == [RULE]
    assert search['skip_domains_schema'] == 2
    assert search['fetch_skip_domains'] == ['optimizer.example']
    assert result['saved']['unrelated'] == {'keep': True}
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


def test_explicit_empty_list_is_an_authorized_clear(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'skip_domains': []}}], after_bans=()))
    assert result['before_count'] == 0
    assert result['after_count'] == 1
    assert result['after_diag'] == {}
    search = result['saved']['search']
    assert search['skip_domains'] == []
    assert search['gateway'] == GATEWAY
    assert search['fetch_skip_domains'] == ['optimizer.example']
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


@pytest.mark.parametrize('incoming', [
    {'gateway': GATEWAY},
    {'gateway': GATEWAY, 'fetch_top_n': 9, 'profile': 'fast'},
    {},
])
def test_omitted_and_retired_members_never_erase_a_ban(tmp_path, incoming):
    result = _run_case(tmp_path, _case([{'search': incoming}]))
    assert result['after_count'] == 0
    assert result['after_diag']['reason'] == 'skip_domain'
    assert result['saved']['search']['skip_domains'] == [RULE]
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


def test_unsaved_unknown_search_member_is_not_promoted(tmp_path):
    result = _run_case(tmp_path, _case([
        {'search': {'gateway': GATEWAY, 'operator_note': 'unexpected'}}]))
    search = result['saved']['search']
    assert search['skip_domains'] == [RULE]
    assert 'operator_note' not in search
    assert result['after_count'] == 0


def test_other_settings_fields_and_no_search_body_are_preserved(tmp_path):
    result = _run_case(tmp_path, _case([
        {'hidden_models': ['x']}, {'proxy_bypass_domains': ['corp.example']}]))
    assert result['saved']['search']['skip_domains'] == [RULE]
    assert result['saved']['hidden_models'] == ['x']
    assert result['after_count'] == 0
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


def test_present_non_object_search_does_not_touch_a_saved_ban(tmp_path):
    result = _run_case(tmp_path, _case([{'search': 'not-an-object'}]))
    assert result['saved']['search']['skip_domains'] == [RULE]
    assert result['saved']['search']['gateway'] == GATEWAY
    assert result['after_count'] == 0
    assert result['after_diag']['reason'] == 'skip_domain'


def test_missing_search_section_remains_empty(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': GATEWAY}}], seed={}, seed_bans=(), after_bans=()))
    search = result['saved']['search']
    assert 'skip_domains' not in search
    assert search['gateway']['enabled'] is True
    assert search['gateway']['id'] == 'alpha'
    assert result['after_count'] == 1


def test_idempotent_gateway_only_save_keeps_written_bytes(tmp_path):
    result = _run_case(tmp_path, _case([
        {'search': {'gateway': GATEWAY}}, {'search': {'gateway': GATEWAY}}]))
    assert [item['status'] for item in result['results']] == [200, 200]
    # The second identical save changes nothing; the first preserved the ban
    # and the writer leaves an unchanged document alone.
    assert result['saved']['search']['skip_domains'] == [RULE]
    assert result['results'][1]['body']['changes'] == []


def test_old_schema_member_survives_an_omitted_save(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': GATEWAY}}],
        seed={'search': {'skip_domains': ['kept.example'], 'gateway': GATEWAY}},
        seed_bans=('kept.example',), after_bans=('kept.example',)))
    assert result['saved']['search']['skip_domains'] == ['kept.example']
    # A gateway-only save stamps the current schema in the existing Save contract
    # while preserving the listed rule.
    assert result['saved']['search']['skip_domains_schema'] == 2
    assert result['after_count'] == 1
    assert result['after_diag'] == {}


def test_concurrent_optimizer_member_is_preserved_by_partial_save(tmp_path):
    result = _run_case(tmp_path, _case([
        {'search': {'gateway': {**GATEWAY, 'enabled': False}}}],
        seed={'search': {'skip_domains': [RULE], 'skip_domains_schema': 2,
                         'gateway': GATEWAY,
                         'fetch_skip_domains': ['optimizer.example',
                                                'later.example']}}))
    assert result['saved']['search']['skip_domains'] == [RULE]
    assert result['saved']['search']['fetch_skip_domains'] == [
        'optimizer.example', 'later.example']
    assert result['after_count'] == 0


def test_mutator_failure_leaves_saved_ban_untouched(tmp_path):
    script = textwrap.dedent('''
        import asyncio, json, os, lib, lib.log, routes.config as route
        from lib import json_store
        lib.log.audit_log = lambda *args, **kwargs: None
        path = route._SERVER_CONFIG_PATH
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, 'w', encoding='utf-8') as stream:
            json.dump({'search': {'skip_domains': [RULE], 'skip_domains_schema': 2}}, stream)
        before = open(path, 'rb').read()
        def refuse(*args, **kwargs):
            raise RuntimeError('synthetic mutator failure')
        json_store.update_json_atomic = refuse
        async def call():
            from quart import Quart
            app = Quart(__name__)
            async with app.app_context():
                response, status = route.apply_server_config({'search': {'gateway': {}}})
                return status
        print(json.dumps({'status': asyncio.run(call()),
                          'unchanged': open(path, 'rb').read() == before}))
    ''').replace('[RULE]', json.dumps([RULE]))
    env = {'HOME': str(tmp_path), 'PATH': os.environ.get('PATH', ''),
           'PYTHONPATH': f'{ROOT / "packages/tofu-search"}{os.pathsep}{ROOT}',
           'PYTHONDONTWRITEBYTECODE': '1',
           'TOFU_DATA_DIR': str(tmp_path / 'sandbox' / 'data')}
    result = subprocess.run([sys.executable, '-c', script], env=env, text=True,
                            capture_output=True, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    answer = json.loads(result.stdout.strip().splitlines()[-1])
    assert answer == {'status': 500, 'unchanged': True}

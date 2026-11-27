"""Partial Settings Saves preserve saved search members they omit.

The real ``routes.config.apply_server_config`` body, its real locked JSON writer,
and the same reader boundary a new request uses run only against a caller-owned
scratch config root. Each effect runs in a fresh, socket-forbidden child process
so no module state or global fetcher configuration leaks between cases. The
in-memory Requests transport counts would-be sends; no socket, DNS or browser is
ever used. Omitted ``skip_domains`` preserves the exact saved list and its
schema, an explicit ``[]`` is an authorized clear, and present lists are
validated element-by-element against the matcher's saved-list grammar.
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
# One of the nine hosts every pre-split writer seeded into a schema-1 list
# (lib/search/saved_domain_lists.py freezes that set). It is a fetch-quality
# default, not an operator ban, until an explicit list write stamps schema 2.
SEED_DEFAULT = 'youtube.com'

_HARNESS = textwrap.dedent('''
    import asyncio
    import json
    import os
    from collections import Counter

    attempts = Counter()
    def no_net(event, args):
        if event.startswith('socket.'):
            attempts[event] += 1
            # This includes urllib3's import-time IPv6 probe: no socket object
            # outside the test process's audit exception is ever created.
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
    from lib.search.url_access import blocked_url_message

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
    lib.reload_config()
    before_effective = sorted(lib.SKIP_DOMAINS)
    before_count, before_diag = transport_count(config['seed_bans'])
    results = []
    for payload in config['saves']:
        status, body = save(payload)
        results.append({'status': status, 'body': body})
    after_count, after_diag = transport_count(config['after_bans'])
    effective = sorted(lib.SKIP_DOMAINS)
    effective_count, effective_diag = transport_count(lib.SKIP_DOMAINS)
    effective_refusal = blocked_url_message(config['url']) is not None
    fresh = saved()
    print(json.dumps({
        'before_count': before_count, 'before_diag': before_diag,
        'after_count': after_count, 'after_diag': after_diag,
        'before_effective': before_effective, 'effective': effective,
        'effective_count': effective_count, 'effective_diag': effective_diag,
        'effective_refusal': effective_refusal,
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


def _case(saves, *, seed=None, seed_bans=(RULE,), after_bans=(RULE,),
          url='https://audit.example.test/restricted/data.json'):
    return {'seed': _seed() if seed is None else seed,
            'url': url,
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
        seed_bans=('kept.example',), after_bans=('kept.example',),
        url='https://kept.example/doc'))
    assert result['saved']['search']['skip_domains'] == ['kept.example']
    # An unrelated gateway save is not a write of the ban list: the schema-1
    # member keeps its exact list and schema, so its effective meaning is
    # unchanged. Only an explicit list write performs the documented migration.
    assert 'skip_domains_schema' not in result['saved']['search']
    assert result['before_effective'] == ['kept.example']
    assert result['effective'] == ['kept.example']
    assert result['effective_count'] == 0
    assert result['effective_refusal'] is True


def test_schema1_omitted_save_preserves_schema_and_effective_bans(tmp_path):
    """An unrelated save must not promote the seeded defaults to bans."""
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': {**GATEWAY, 'enabled': False}}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT, RULE], 'gateway': GATEWAY}}))
    search = result['saved']['search']
    # The raw seeded list is the historical fetch-quality form; only the
    # operator rule was effective before the save.
    assert search['skip_domains'] == [SEED_DEFAULT, RULE]
    assert 'skip_domains_schema' not in search
    assert result['before_effective'] == [RULE]
    assert result['effective'] == [RULE]
    assert result['effective_count'] == 0
    assert result['effective_diag']['reason'] == 'skip_domain'
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


def test_schema1_omitted_save_keeps_the_sibling_allowed(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': GATEWAY}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT, RULE], 'gateway': GATEWAY}},
        url='https://audit.example.test/restrictedness/data.json',
        seed_bans=(RULE,), after_bans=(RULE,)))
    assert result['saved']['search']['skip_domains'] == [SEED_DEFAULT, RULE]
    assert 'skip_domains_schema' not in result['saved']['search']
    assert result['effective'] == [RULE]
    # The exact operator directory rule still refuses its child, while the
    # sibling reaches the package guarded transport once before and once after.
    assert result['before_count'] == result['effective_count'] == 1
    assert result['effective_refusal'] is False


def test_schema1_defaults_only_stay_fetch_quality_skips(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': GATEWAY}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT], 'gateway': GATEWAY}},
        url=f'https://{SEED_DEFAULT}/watch', seed_bans=(), after_bans=()))
    search = result['saved']['search']
    assert search['skip_domains'] == [SEED_DEFAULT]
    assert 'skip_domains_schema' not in search
    assert result['before_effective'] == result['effective'] == []
    # The seeded default is not an operator ban at the host policy boundary
    # either. (The fetch tier separately skips these spaces as fetch-quality
    # defaults, so a transport count cannot distinguish the two intents.)
    assert result['effective_refusal'] is False


def test_explicit_list_write_migrates_schema_and_bans_the_default(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'skip_domains': [SEED_DEFAULT, RULE]}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT, RULE], 'gateway': GATEWAY}}))
    search = result['saved']['search']
    assert search['skip_domains_schema'] == 2
    assert search['skip_domains'] == sorted([SEED_DEFAULT, RULE])
    assert result['before_effective'] == [RULE]
    assert result['effective'] == sorted([SEED_DEFAULT, RULE])
    assert result['effective_count'] == 0
    assert result['effective_refusal'] is True


@pytest.mark.parametrize('value', [None, SEED_DEFAULT, {'host': SEED_DEFAULT}])
def test_present_non_list_skip_domains_is_rejected_without_change(tmp_path, value):
    result = _run_case(tmp_path, _case([{'search': {'skip_domains': value}}]))
    assert [item['status'] for item in result['results']] == [400]
    search = result['saved']['search']
    assert search['skip_domains'] == [RULE]
    assert search['skip_domains_schema'] == 2
    assert result['effective'] == [RULE]
    assert result['effective_count'] == 0
    assert result['effective_refusal'] is True
    assert result['blocked_socket_events'] == {'socket.__new__': 1}


@pytest.mark.parametrize('value', [
    [None], [123], [{'host': SEED_DEFAULT}], [[SEED_DEFAULT]],
])
def test_non_string_list_entries_are_rejected_without_change(tmp_path, value):
    result = _run_case(tmp_path, _case([{'search': {'skip_domains': value}}]))
    assert [item['status'] for item in result['results']] == [400]
    search = result['saved']['search']
    assert search['skip_domains'] == [RULE]
    assert search['skip_domains_schema'] == 2
    assert result['effective'] == [RULE]
    assert result['effective_refusal'] is True


@pytest.mark.parametrize('entry', [
    '*.audit.example.test',            # unsupported host wildcard
    'audit.example.test:not-a-port',   # unparseable port
    'audit.example.test/%FF',          # invalid encoded UTF-8
])
def test_indeterminate_string_entry_is_rejected_without_change(tmp_path, entry):
    result = _run_case(tmp_path, _case([{'search': {'skip_domains': [entry]}}]))
    assert [item['status'] for item in result['results']] == [400]
    search = result['saved']['search']
    assert search['skip_domains'] == [RULE]
    assert search['skip_domains_schema'] == 2
    assert result['effective'] == [RULE]
    assert result['effective_refusal'] is True


@pytest.mark.parametrize('entry', ['', '   ', '*', 'ftp://inert.example.test/x'])
def test_documented_inert_entries_are_accepted(tmp_path, entry):
    result = _run_case(tmp_path, _case([{'search': {'skip_domains': [entry]}}]))
    assert [item['status'] for item in result['results']] == [200]
    search = result['saved']['search']
    # A present list is the explicit saved list; inert entries stay in the
    # saved/effective projection but match nothing at the policy boundary.
    assert search['skip_domains'] == [entry]
    assert search['skip_domains_schema'] == 2
    assert result['effective'] == [entry]
    assert result['effective_refusal'] is False


def test_schema1_unsupported_entry_is_rejected_and_keeps_schema(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'skip_domains': ['*.audit.example.test']}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT, RULE], 'gateway': GATEWAY}}))
    assert [item['status'] for item in result['results']] == [400]
    search = result['saved']['search']
    assert search['skip_domains'] == [SEED_DEFAULT, RULE]
    assert 'skip_domains_schema' not in search
    assert result['effective'] == [RULE]
    assert result['effective_refusal'] is True


def test_schema1_present_null_is_rejected_and_keeps_schema(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'skip_domains': None}}],
        seed={'search': {'skip_domains': [SEED_DEFAULT, RULE], 'gateway': GATEWAY}}))
    assert [item['status'] for item in result['results']] == [400]
    search = result['saved']['search']
    assert search['skip_domains'] == [SEED_DEFAULT, RULE]
    assert 'skip_domains_schema' not in search
    assert result['effective'] == [RULE]
    assert result['effective_count'] == 0


def test_prior_retired_search_member_is_still_dropped(tmp_path):
    result = _run_case(tmp_path, _case(
        [{'search': {'gateway': GATEWAY}}],
        seed={'search': {'skip_domains': [RULE], 'skip_domains_schema': 2,
                         'gateway': GATEWAY, 'profile': 'fast'}}))
    search = result['saved']['search']
    assert 'profile' not in search
    assert search['skip_domains'] == [RULE]
    assert search['skip_domains_schema'] == 2
    assert result['effective'] == [RULE]
    assert result['effective_count'] == 0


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

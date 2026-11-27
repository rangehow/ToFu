"""Offline independent audit of immutable final URL-ban candidate.

Run from the audit checkout with:
    .venv/bin/python3 -m pytest -s -q -p no:cacheprovider \
        tests/search/test_independent_ban_final_candidate.py

The parent exports exact Git-object files into per-test scratch, never switches
or modifies a checkout. A clean-environment child forbids socket construction
and DNS *before* importing Requests or any product module. The child exercises
real candidate settings persistence/reload and candidate fetch/Requests code,
using only a synthetic in-memory transport. No production config, credentials,
real banned host, browser or network is used. The 9d768 old-pin red tests are
preserved separately and intentionally not reused as expected final behavior.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile

import pytest

pytestmark = pytest.mark.unit

CANDIDATE = '2e09b76e9ba5f85adbe9ba1d8c453219b10ea023'
OLD_PIN = '9d7687896917306446133ab0c0bfd5d6a3703351'
INTERMEDIATE = '1625cf53c86508a9f8eeddcdb7e3e87c9ed822a6'


# Supplemental cases beyond the original 26+3 and the 15 independent
# candidate-1625 scope checks; expected behavior names intent, not matcher code.
EXTRA = [
    ('restricted-sibling', 'final.example.test/restricted/', 'https://final.example.test/restrictedness/data.json', 'allow'),
    ('restricted-child', 'final.example.test/restricted/', 'https://final.example.test/restricted/data.json', 'block'),
    ('wild-dot-root', 'edge.example.test/*/..', 'https://edge.example.test/', 'block'),
    ('wild-dot-sibling', 'edge.example.test/*/..', 'https://edge.example.test/else', 'allow'),
    ('wild-dot-deep-sibling', 'edge.example.test/*/..', 'https://edge.example.test/else/deep', 'allow'),
    ('wild-dot-raw-match', 'edge.example.test/*/..', 'https://edge.example.test/a/../leaf', 'block_raw_only'),
    ('wild-dot-double-root-sibling', 'edge.example.test//*/..', 'https://edge.example.test//else', 'allow'),
    ('wild-dot-encoded-parent-root', 'edge.example.test/*/%2e%2e', 'https://edge.example.test/', 'block'),
    ('wild-dot-encoded-parent-sibling', 'edge.example.test/*/%2e%2e', 'https://edge.example.test/else', 'allow'),
    ('wild-dot-double-encoded-parent-root', 'edge.example.test/*/%252e%252e', 'https://edge.example.test/', 'block'),
    ('wild-dot-double-encoded-parent-sibling', 'edge.example.test/*/%252e%252e', 'https://edge.example.test/else', 'allow'),
    ('unicode-rule-encoded-dir', 'münich.example.test:443/私密/', 'https://xn--mnich-kva.example.test/%E7%A7%81%E5%AF%86%2fdoc', 'block'),
    ('punycode-rule-unicode-sibling', 'xn--mnich-kva.example.test:443/私密/', 'https://münich.example.test/私密-more/doc', 'allow'),
    ('unicode-rule-default-port-negative', 'münich.example.test:443/私密/', 'http://xn--mnich-kva.example.test/私密/doc', 'allow'),
    ('percent-star-literal-dir', 'edge.example.test/*/star%2A/', 'https://edge.example.test/u/star%2A/doc', 'block'),
    ('percent-star-literal-sibling', 'edge.example.test/*/star%2A/', 'https://edge.example.test/u/starfish/doc', 'allow'),
    ('globstar-dir-negative', 'edge.example.test/**/vault/', 'https://edge.example.test/a/vaultish/doc', 'allow'),
    ('globstar-dir-double-encoded', 'edge.example.test/**/vault/', 'https://edge.example.test/a/vault%252fdoc', 'block'),
]

MORE_REDIRECTS = [
    ('redirect-trailing-encoded', 'edge.example.test/secret/',
     'https://edge.example.test/go', '/secret%2Fdoc', False),
    ('redirect-trailing-double-encoded', 'edge.example.test/secret/',
     'https://edge.example.test/go', '/secret%252Fdoc', False),
    ('redirect-trailing-sibling', 'edge.example.test/secret/',
     'https://edge.example.test/go', '/secretive/doc', True),
    ('redirect-wild-dot-sibling', 'edge.example.test/*/..',
     'https://edge.example.test/go', '/else', True),
    ('redirect-wild-dot-root', 'edge.example.test/*/..',
     'https://edge.example.test/go', '/', False),
    ('redirect-idna-trailing', 'münich.example.test:443/私密/',
     'https://edge.example.test/go',
     'https://xn--mnich-kva.example.test/%E7%A7%81%E5%AF%86%252Fdoc', False),
]


CHILD = r'''
import json, os, socket, sys
from pathlib import Path

# This runs before importing Requests, pytest, lib or tofu_search. A denied
# third-party import-time IPv6 availability probe is accounted separately.
attempts = []
OriginalSocket = socket.socket
class NoSocket(OriginalSocket):
    def __init__(self, *a, **k):
        attempts.append('socket-construction')
        raise AssertionError('socket construction forbidden by offline audit')
def no_net(*a, **k):
    attempts.append('dns-or-connect')
    raise AssertionError('DNS/connect forbidden by offline audit')
socket.socket = NoSocket
socket.getaddrinfo = no_net
socket.gethostbyname = no_net
socket.gethostbyname_ex = no_net
socket.gethostbyaddr = no_net
socket.getnameinfo = no_net
socket.create_connection = no_net
socket.socketpair = no_net
socket.fromfd = no_net

import requests
import lib
import lib.search.search_settings as settings
import lib.search.url_blocklist as authority
import tofu_search
from tofu_search import generated_url_blocklist as packaged
from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core

src = Path(os.environ['AUDIT_CANDIDATE_SOURCE']).resolve()
for module in (lib, settings, authority, tofu_search, packaged, core):
    assert Path(module.__file__).resolve().is_relative_to(src), (module.__name__, module.__file__)
assert Path(settings._CONFIG_FILE).resolve().is_relative_to(Path(os.environ['TOFU_DATA_DIR']).resolve().parent)
assert settings._CONFIG_FILE == lib._SERVER_CONFIG_PATH
startup_attempts = list(attempts)
attempts.clear()
settings.audit_log = lambda *_a, **_k: None
# The transport, not any production network. Reader/browser tiers are disabled
# so an admitted input cannot escape to a different provider or a real browser.
core._get_reader = lambda *_a, **_k: None
core._try_browser_fetch = lambda *_a, **_k: None
core._try_playwright_fallback = lambda *_a, **_k: None
core._try_authenticated_fetch = lambda *_a, **_k: None

vectors = json.loads(Path(os.environ['AUDIT_VECTORS']).read_text())
seen = []
responses = {}
def transport(_adapter, _wire_send, request, **_kwargs):
    seen.append(request.url)
    response = requests.Response()
    response.url = request.url
    response.request = request
    if request.url in responses:
        response.status_code = 302
        response.headers['Location'] = responses[request.url]
        response._content = b''
    else:
        response.status_code = 200
        response.headers['Content-Type'] = 'application/json'
        response._content = b'{"evidence":"controlled memory response"}'
    response._content_consumed = True
    return response

def fetch(url):
    cfg = SearchConfig(requests_transport=transport,
                       skip_domains=set(lib.SKIP_DOMAINS),
                       block_private_addresses=False,
                       proxy_url='', proxy_dual_attempt=False)
    diag = {}
    before = len(seen)
    with bind_call_config(cfg):
        body = core.fetch_page_content(url, max_chars=0, diag=diag)
    return {'body': body is not None, 'reason': diag.get('reason'),
            'detail': diag.get('detail'), 'sent': seen[before:]}

def reset():
    existing = list(lib.SKIP_DOMAINS)
    if existing:
        result = settings.apply_updates({'unblock_domain': existing})
        assert result['ok'] and not result['effective']['skip_domains'], result
    # Explicitly use the real reload path too, never a test substitute.
    lib.reload_config()
    assert not lib.SKIP_DOMAINS, list(lib.SKIP_DOMAINS)

def add(entry):
    outcome = settings.apply_updates({'block_domain': entry})
    assert outcome['ok'], (entry, outcome)
    assert set(outcome['effective']['skip_domains']) == {entry}, outcome
    data = json.loads(Path(settings._CONFIG_FILE).read_text())
    assert data['search']['skip_domains'] == [entry], data['search']
    assert lib.SKIP_DOMAINS == {entry}
    assert settings.apply_updates({})['effective']['skip_domains'] == [entry]

rows = []
for ident, entry, raw, expected in vectors['direct']:
    reset()
    before = fetch(raw)
    # Empty operator lists can still trigger a built-in fetch-quality refusal
    # for genuinely indeterminate URLs. Do not mislabel that as an owner ban.
    if expected != 'block_indeterminate':
        assert before['body'] and len(before['sent']) == 1, (ident, 'before', before)
    add(entry)
    after = fetch(raw)
    try:
        prepared = requests.Request('GET', raw).prepare().url
    except requests.exceptions.RequestException as exc:
        raise AssertionError((ident, 'prepare', type(exc).__name__, str(exc))) from exc
    prepared_result = fetch(prepared)
    for name, decision in [('raw', after), ('prepared', prepared_result)]:
        expected_here = ('allow' if expected == 'block_raw_only' and name == 'prepared' else expected)
        if expected_here == 'allow':
            assert decision['body'] and len(decision['sent']) == 1, (ident, name, decision)
        else:
            assert not decision['body'] and decision['sent'] == [], (ident, name, decision)
            assert decision['reason'] == 'skip_domain', (ident, name, decision)
            if expected_here == 'block_indeterminate':
                assert 'indeterminate' in decision['detail'], (ident, name, decision)
    rows.append({'id': ident, 'entry': entry, 'raw': raw, 'prepared': prepared,
                 'before': before, 'after': after, 'preparedAfter': prepared_result})

redirect_rows = []
for ident, entry, start, location, followed in vectors['redirects']:
    reset()
    add(entry)
    responses.clear()
    responses[start] = location
    decision = fetch(start)
    responses.clear()
    assert decision['sent'] and decision['sent'][0] == start, (ident, decision)
    if followed:
        assert decision['body'] and len(decision['sent']) == 2, (ident, decision)
    else:
        assert not decision['body'] and decision['sent'] == [start], (ident, decision)
        assert decision['reason'] == 'skip_domain', (ident, decision)
    redirect_rows.append({'id': ident, 'entry': entry, 'start': start,
                          'location': location, 'followed': followed, 'observed': decision})

# Both directions of the real persist/reload/unblock operation. Check the
# two remaining scopes with actual fetch and verify readback after each write.
rule = 'unblock.example.test/restricted/'
wider = 'unblock.example.test/restricted'
target = 'https://unblock.example.test/restrictedness/doc'
unblock_rows = []
for removed, remaining, expected in ((wider, rule, 'allow'), (rule, wider, 'block')):
    reset()
    outcome = settings.apply_updates({'block_domain': [rule, wider]})
    assert outcome['ok'] and set(outcome['effective']['skip_domains']) == {rule, wider}
    removed_outcome = settings.apply_updates({'unblock_domain': removed})
    assert removed_outcome['ok'] and removed_outcome['effective']['skip_domains'] == [remaining]
    assert json.loads(Path(settings._CONFIG_FILE).read_text())['search']['skip_domains'] == [remaining]
    decision = fetch(target)
    if expected == 'allow':
        assert decision['body'] and len(decision['sent']) == 1, decision
    else:
        assert not decision['body'] and decision['sent'] == [] and decision['reason'] == 'skip_domain', decision
    unblock_rows.append({'removed': removed, 'remaining': remaining,
                         'expected': expected, 'observed': decision})

# Strictly supplemental: compare old/new matcher decision across an independently
# generated no-trailing-separator cross product. All security admission evidence
# above comes from real fetch. No external endpoint is contacted in this loop.
import types
old = types.ModuleType('old_fixed_pin_matcher')
old_code = Path(os.environ['AUDIT_OLD_MATCHER']).read_text()
exec(compile(old_code, os.environ['AUDIT_OLD_MATCHER'], 'exec'), old.__dict__)
rule_paths = [
 '/a', '/a*', '/*', '/**', '/*/..', '/**/..', '/x/*/..', '/x/**/..',
 '/*/%2e%2e', '/*/%252e%252e', '/**/leaf', '/*/../leaf', '/x/*/../leaf',
 '/x/**/../leaf', '/a/../leaf', '/a/%2e%2e/leaf', '/a/%252e%252e/leaf',
 '/**/**/..', '/x/*/./..', '/x/**/./..', '/a%2fb', '/%2e%2e/*',
 '/one/*/file', '/*/star%2A',
]
url_paths = [
 '/', '/else', '/else/deep', '/a', '/a-more', '/a/leaf', '/a/../leaf',
 '/x/a/..', '/x/a/../leaf', '/x/b/leaf', '/x/a/../../else',
 '/x/%2e%2e/leaf', '/x/%252e%252e/leaf', '/one/u/file', '/one/u/v/file',
 '/u/star%2A', '/u/starfish', '/a%2Fb', '/a%252Fb', '/%2e%2e/root',
 '//', '//else', '//a/../leaf', '/x//leaf', '/leaf', '/x/leaf',
 '/x/a/b/leaf', '/x/a/./../leaf', '/a/%FF', '/a/?q=/leaf#x',
]
forms = ['https://matrix.example.test', 'http://matrix.example.test',
         'https://sub.matrix.example.test', 'https://matrix.example.test.evil.invalid']
differences = []
count = 0
for rule_path in rule_paths:
    assert not rule_path.endswith('/') and not rule_path.lower().endswith('%2f')
    entry = 'matrix.example.test' + rule_path
    for base in forms:
        for path in url_paths:
            url = base + path
            before, after = old.blocked_url(url, [entry]), authority.blocked_url(url, [entry])
            count += 1
            if before != after:
                differences.append({'entry': entry, 'url': url, 'old': before, 'final': after})
assert count == len(rule_paths) * len(forms) * len(url_paths) == 2880
assert not differences, differences[:20]
assert not attempts, attempts
print('AUDIT_RESULT=' + json.dumps({
    'source_root': str(src), 'modules': {m.__name__: m.__file__ for m in
        (lib, settings, authority, tofu_search, packaged, core)},
    'settings_path': settings._CONFIG_FILE,
    'startup_socket_attempts_blocked': startup_attempts,
    'operation_socket_dns_attempts': attempts,
    'direct_cases': len(rows), 'redirect_cases': len(redirect_rows),
    'unblock_scenarios': len(unblock_rows),
    'fetch_calls': len(rows) * 3 + len(redirect_rows) + len(unblock_rows),
    'transport_sends': len(seen),
    'direct': rows, 'redirects': redirect_rows, 'unblock': unblock_rows,
    'compat_rule_count': len(rule_paths), 'compat_url_path_count': len(url_paths),
    'compat_origin_forms': len(forms), 'compat_comparisons': count,
    'compat_differences': differences,
}, ensure_ascii=False))
'''


AUTHOR_RUNNER = r'''
import socket, sys
OriginalSocket = socket.socket
class NoSocket(OriginalSocket):
    def __init__(self, *a, **k):
        raise AssertionError('socket creation forbidden in author-suite audit')
def no_net(*a, **k):
    raise AssertionError('DNS and connection forbidden in author-suite audit')
socket.socket = NoSocket
socket.getaddrinfo = no_net
socket.gethostbyname = no_net
socket.gethostbyaddr = no_net
socket.getnameinfo = no_net
socket.create_connection = no_net
socket.socketpair = no_net
socket.fromfd = no_net
import pytest
raise SystemExit(pytest.main(['-c', '/dev/null', '--noconftest', '-q',
                              '-p', 'no:cacheprovider', '--disable-warnings']
                             + sys.argv[1:]))
'''


def test_final_candidate_snapshot_real_settings_and_memory_fetch(tmp_path):
    """This fixed candidate alone; no monkeypatched product matcher/reloader."""
    repo = Path(__file__).resolve().parents[2]
    source = tmp_path / 'candidate-source'
    source.mkdir()
    archive = tmp_path / 'candidate.tar'
    paths = [
        'lib', 'packages/tofu-search/tofu_search', 'runtime_path_policy.py',
        'tofu_workers', 'packages/tofu-search/tests/test_url_blocklist_trailing_slash.py',
        'tests/search/test_operator_ban_trailing_slash.py',
        'scripts/gen_packaged_search_runtime.py',
    ]
    with archive.open('wb') as stream:
        subprocess.run(['git', 'archive', '--format=tar', CANDIDATE, '--', *paths],
                       cwd=repo, check=True, stdout=stream)
    with tarfile.open(archive) as bundle:
        bundle.extractall(source, filter='data')

    old = subprocess.run(['git', 'show', f'{OLD_PIN}:lib/search/url_blocklist.py'],
                         cwd=repo, check=True, capture_output=True).stdout
    old_path = tmp_path / 'old_matcher.py'
    old_path.write_bytes(old)

    # Strict generator contract, not a partial body comparison.
    authority = (source / 'lib/search/url_blocklist.py').read_bytes()
    packaged = (source / 'packages/tofu-search/tofu_search/generated_url_blocklist.py').read_bytes()
    digest = hashlib.sha256(authority).hexdigest()
    header = (f'# Generated by scripts/gen_packaged_search_runtime.py; do not edit.\n'
              f'# Authority: lib/search/url_blocklist.py (MIT); copyright (c) 2026 Tofu contributors.\n'
              f'# Source SHA256: {digest}\n').encode()
    assert packaged == header + authority
    assert digest == '48aeb9d99856715f4c4a8189b0c64d1db66a0ef65334775033ed574cfcead322'

    prior = runpy.run_path(str(Path(__file__).with_name('test_independent_ban_fix_blob_audit.py')))
    direct = prior['CASES'] + prior['SCOPE_CASES'] + EXTRA
    redirects = [(*item, False) for item in prior['REDIRECT_CASES']] + MORE_REDIRECTS
    vector_path = tmp_path / 'vectors.json'
    vector_path.write_text(json.dumps({'direct': direct, 'redirects': redirects},
                                      ensure_ascii=False), encoding='utf-8')
    for name in ('home', 'temp', 'sandbox'):
        (tmp_path / name).mkdir()
    env = {
        'HOME': str(tmp_path / 'home'), 'TMPDIR': str(tmp_path / 'temp'),
        'PATH': '/usr/bin:/bin', 'PYTHONNOUSERSITE': '1', 'PYTHONDONTWRITEBYTECODE': '1',
        'PYTHONPATH': f'{source}{os.pathsep}{source / "packages/tofu-search"}',
        'TOFU_DATA_DIR': str(tmp_path / 'sandbox/data'),
        'AUDIT_CANDIDATE_SOURCE': str(source), 'AUDIT_OLD_MATCHER': str(old_path),
        'AUDIT_VECTORS': str(vector_path),
    }
    child = subprocess.run([sys.executable, '-c', CHILD], cwd=source, env=env,
                           text=True, capture_output=True, check=False)
    assert child.returncode == 0, f'child exit={child.returncode}\n{child.stdout}\n{child.stderr}'
    line = next(line for line in child.stdout.splitlines() if line.startswith('AUDIT_RESULT='))
    result = json.loads(line.removeprefix('AUDIT_RESULT='))
    assert result['direct_cases'] == 59
    assert result['redirect_cases'] == 9
    assert result['unblock_scenarios'] == 2
    assert result['fetch_calls'] == 188
    assert result['compat_comparisons'] == 2880
    assert result['compat_differences'] == []
    assert result['operation_socket_dns_attempts'] == []

    # Also run the exact two author test files extracted from this Git object.
    # This is supporting evidence, separate from our independent 59+9 matrix.
    author_env = dict(env, PYTEST_DISABLE_PLUGIN_AUTOLOAD='1')
    author = subprocess.run([
        sys.executable, '-c', AUTHOR_RUNNER,
        str(source / 'packages/tofu-search/tests/test_url_blocklist_trailing_slash.py'),
        str(source / 'tests/search/test_operator_ban_trailing_slash.py'),
    ], cwd=source, env=author_env, text=True, capture_output=True, check=False)
    assert author.returncode == 0, f'author exit={author.returncode}\n{author.stdout}\n{author.stderr}'
    result['author_suite_stdout'] = author.stdout
    (tmp_path / 'final-candidate-audit.json').write_text(
        json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
    print('FINAL_CANDIDATE_AUDIT_SUMMARY=' + json.dumps({
        'candidate': CANDIDATE, 'old': OLD_PIN,
        'authority_sha256': digest, 'strict_generated_mirror': True,
        **{key: result[key] for key in ('direct_cases', 'redirect_cases',
            'unblock_scenarios', 'fetch_calls', 'transport_sends',
            'startup_socket_attempts_blocked', 'operation_socket_dns_attempts',
            'compat_comparisons', 'compat_differences')},
    }, ensure_ascii=False))
    selected = {'restricted-sibling', 'restricted-child',
                'prefix_boundary_explicit', 'trailing_slash_child_refused',
                'wild-dot-root', 'wild-dot-sibling', 'wild-dot-raw-match',
                'wild-dot-double-encoded-parent-sibling'}
    print('FINAL_CANDIDATE_SELECTED=' + json.dumps(
        [row for row in result['direct'] if row['id'] in selected], ensure_ascii=False))
    print('FINAL_CANDIDATE_REDIRECTS=' + json.dumps(result['redirects'], ensure_ascii=False))
    print('FINAL_CANDIDATE_UNBLOCK=' + json.dumps(result['unblock'], ensure_ascii=False))
    print('FINAL_CANDIDATE_AUTHOR_SUITE=' + author.stdout.strip())
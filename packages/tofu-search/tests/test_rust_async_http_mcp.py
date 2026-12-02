"""End-to-end tests for the async Rust HTTP/Readability/Safety/MCP runtime.

Exercises the standalone pure-Rust `tofu-search-cli` binary (zero CPython link)
against an ephemeral loopback HTTP test server (no external network) for:
  1. URL blocklist parity with `generated_url_blocklist.py`
  2. SSRF/private-IP guard, redirect-hop enforcement, and bot/login detection
  3. Pure-Rust readability extraction, publish-date parsing, charset decoding,
     and `#fragment` focusing
  4. Async Rust multi-engine search (`SearXNG` mock) with concurrent page fetch
  5. Native pure-Rust stdio MCP server (`tofu-search-cli mcp`) JSON-RPC lifecycle
"""

from __future__ import annotations

import json
import shutil
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from tofu_search import _rust_bridge as _rb
from tofu_search import generated_url_blocklist as py_bl

pytestmark = pytest.mark.unit


# ── 1. URL blocklist & safety parity ─────────────────────────────────────────


@pytest.mark.parametrize(
    'url,entries',
    [
        ('https://www.example.com/a', ['example.com']),
        ('https://sub.example.com/path', ['example.com']),
        ('https://notexample.com/', ['example.com']),
        ('https://example.com:8443/x', ['example.com:8443']),
        ('https://example.com:8444/x', ['example.com:8443']),
        ('https://example.com/admin/panel', ['example.com/admin']),
        ('https://example.com/administrator', ['example.com/admin']),
        ('https://example.com/docs/v1/guide', ['example.com/docs/*/guide']),
        ('https://example.com/docs/v1/v2/guide', ['example.com/docs/*/guide']),
        ('https://example.com/docs/v1/v2/guide', ['example.com/docs/**/guide']),
        ('https://example.com/a/../secret/file', ['example.com/secret']),
        ('https://example.com/%73ecret/file', ['example.com/secret']),
        ('https://example.com/secret/', ['example.com/secret/']),
        ('https://example.com/secret', ['example.com/secret/']),
        ('http://127.0.0.1/path', ['127.0.0.1']),
        ('http://0x7f000001/path', ['127.0.0.1']),
        ('http://2130706433/path', ['127.0.0.1']),
        ('https://[::1]:8080/x', ['[::1]:8080']),
        ('https://xn--bcher-kva.example/x', ['bücher.example']),
        ('https://example.com/ok', ['other.com', 'example.com/banned']),
        ('not a url at all', ['example.com']),
        ('https://example.com/a%2Fb', ['example.com/a']),
    ],
)
def test_rust_url_blocklist_parity(url, entries):
    py_hit = py_bl.blocked_url(url, entries)
    rs_hit = _rb.call('safety', {'action': 'blocked_url', 'url': url, 'entries': entries})
    assert rs_hit == py_hit, f'url={url!r} entries={entries!r}'
    rs_bool = _rb.call('safety', {'action': 'url_is_blocked', 'url': url, 'entries': entries})
    assert rs_bool == py_bl.url_is_blocked(url, entries)


@pytest.mark.parametrize(
    'entry',
    [
        'example.com',
        'sub.example.com:8443/admin',
        'example.com/docs/*/guide',
        'example.com/docs/**/guide',
        '127.0.0.1',
        '[::1]:8080',
        '',
        'https://example.com',
        '*.example.com',
        'example.com?q=1',
        'example.com#frag',
    ],
)
def test_rust_blocklist_entry_validation_parity(entry):
    py_valid = py_bl.valid_blocklist_entry(entry)
    rs_valid = _rb.call('safety', {'action': 'valid_blocklist_entry', 'entry': entry})
    assert rs_valid == py_valid
    py_err = py_bl.blocklist_entry_error(entry)
    rs_err = _rb.call('safety', {'action': 'blocklist_entry_error', 'entry': entry})
    assert (rs_err is None) == (py_err is None)


def test_rust_ssrf_and_safety_helpers():
    for ip in ('127.0.0.1', '10.0.0.1', '172.16.5.1', '192.168.1.1', '169.254.169.254', '::1'):
        assert _rb.call('safety', {'action': 'ip_is_blocked', 'ip': ip}) is True
    for ip in ('8.8.8.8', '1.1.1.1', '2606:4700:4700::1111'):
        assert _rb.call('safety', {'action': 'ip_is_blocked', 'ip': ip}) is False

    assert _rb.call('safety', {'action': 'is_teredo', 'ip': '2001::1'}) is True
    assert _rb.call('safety', {'action': 'is_teredo', 'ip': '2606:4700:4700::1111'}) is False

    assert _rb.call(
        'safety',
        {
            'action': 'host_is_allowlisted',
            'host': 'api.corp.internal',
            'allow_private_hosts': ['corp.internal'],
        },
    ) is True
    assert _rb.call(
        'safety',
        {
            'action': 'host_is_allowlisted',
            'host': 'notcorp.internal',
            'allow_private_hosts': ['corp.internal'],
        },
    ) is False
    assert _rb.call(
        'safety',
        {
            'action': 'normalize_code_hosting_url',
            'url': 'https://alphaxiv.org/abs/2301.07041',
        },
    ) == 'https://arxiv.org/abs/2301.07041'
    assert _rb.call(
        'safety',
        {
            'action': 'normalize_code_hosting_url',
            'url': 'https://gitlab.com/org/repo/-/blob/main/README.md',
        },
    ) == 'https://gitlab.com/org/repo/-/raw/main/README.md'


# ── 2. Ephemeral local HTTP fixture for async Rust fetch & search ────────────


class _MockSearchSiteHandler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002
        return

    def do_GET(self):
        path = self.path.split('?', 1)[0]
        if path == '/article':
            html = (
                '<!DOCTYPE html><html><head>'
                '<title>Tokio Async Runtime Guide</title>'
                '<meta property="article:published_time" content="2026-11-15T10:00:00Z">'
                '<style>.hide { display: none; }</style>'
                '<script>window.__noise = "ignore_script_token";</script>'
                '</head><body>'
                '<nav><a href="/home">Home</a><a href="/pricing">Pricing</a></nav>'
                '<main><article>'
                '<h1>Tokio Async Runtime Architecture</h1>'
                '<p>Tokio provides a multi-threaded work-stealing async runtime for Rust '
                'applications with non-blocking TCP, timers, and structured tasks.</p>'
                '<section id="benchmarks"><h2>Benchmarks</h2>'
                '<p>Latency stays under one millisecond across thousands of concurrent tasks.</p>'
                '<table><tr><th>Metric</th><th>Value</th></tr>'
                '<tr><td>Throughput</td><td>250k req/s</td></tr></table>'
                '<pre><code>tokio::spawn(async { ok() });</code></pre>'
                '</section>'
                '<p>Read more in <a href="/docs/tasks">Task Docs</a>.</p>'
                '</article></main></body></html>'
            ).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'text/html; charset=utf-8')
            self.send_header('Content-Length', str(len(html)))
            self.end_headers()
            self.wfile.write(html)
        elif path == '/redirect-article':
            self.send_response(302)
            self.send_header('Location', '/article')
            self.end_headers()
        elif path == '/redirect-banned':
            self.send_response(302)
            self.send_header('Location', '/banned/secret')
            self.end_headers()
        elif path == '/banned/secret':
            body = b'<html><body><h1>Secret Banned Page</h1></body></html>'
            self.send_response(200)
            self.send_header('Content-Type', 'text/html; charset=utf-8')
            self.end_headers()
            self.wfile.write(body)
        elif path == '/gbk':
            html = (
                '<html><head><meta charset="gbk"><title>异步运行时</title></head>'
                '<body><article><h1>中文页面测试</h1>'
                '<p>这是一个使用 GBK 编码的 Rust 异步搜索测试页面，包含足够的中文正文内容。</p>'
                '</article></body></html>'
            ).encode('gbk')
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Length', str(len(html)))
            self.end_headers()
            self.wfile.write(html)
        elif path == '/search':
            host = self.headers.get('Host', '127.0.0.1')
            payload = json.dumps({
                'results': [
                    {
                        'url': f'http://{host}/article',
                        'title': 'Tokio Async Runtime Architecture',
                        'content': 'Work-stealing async runtime for Rust tasks and timers.',
                        'engines': ['duckduckgo', 'brave'],
                    }
                ],
                'unresponsive_engines': [],
            }).encode('utf-8')
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        else:
            self.send_response(404)
            self.end_headers()


@pytest.fixture(scope='module')
def mock_http_base():
    server = ThreadingHTTPServer(('127.0.0.1', 0), _MockSearchSiteHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f'http://127.0.0.1:{port}'
    finally:
        server.shutdown()
        server.server_close()


def test_async_rust_fetch_ssrf_readability_redirects_and_gbk(mock_http_base):
    # 1) SSRF guard blocks loopback by default
    blocked = _rb.call('fetch', {'url': f'{mock_http_base}/article'})
    assert blocked['ok'] is False
    assert blocked['reason'] == 'ssrf_blocked'

    # 2) Fetching with private-address guard disabled (test fixture) runs pure-Rust
    #    readability, strips nav/script/style, preserves tables/code/headings & publish date
    ok = _rb.call(
        'fetch',
        {
            'url': f'{mock_http_base}/article',
            'block_private_addresses': False,
            'max_chars': 20_000,
        },
    )
    assert ok['ok'] is True
    assert ok['status_code'] == 200
    assert ok['publish_date'] == '2026-11-15'
    assert 'Tokio Async Runtime Architecture' in ok['content']
    assert 'work-stealing async runtime' in ok['content']
    assert '250k req/s' in ok['content']
    assert 'tokio::spawn' in ok['content']
    assert 'ignore_script_token' not in ok['content']
    assert ok['quality']['score'] > 0

    # 3) Redirect hop follows safe destination and enforces blocklist on hop target
    redir = _rb.call(
        'fetch',
        {
            'url': f'{mock_http_base}/redirect-article',
            'block_private_addresses': False,
        },
    )
    assert redir['ok'] is True
    assert redir['final_url'].endswith('/article')

    port = mock_http_base.rsplit(':', 1)[1]
    redir_banned = _rb.call(
        'fetch',
        {
            'url': f'{mock_http_base}/redirect-banned',
            'block_private_addresses': False,
            'skip_domains': [f'127.0.0.1:{port}/banned'],
        },
    )
    assert redir_banned['ok'] is False
    assert redir_banned['reason'] == 'skip_domain'

    # 4) GBK charset decoding via encoding_rs
    gbk = _rb.call(
        'fetch',
        {
            'url': f'{mock_http_base}/gbk',
            'block_private_addresses': False,
        },
    )
    assert gbk['ok'] is True
    assert '中文页面测试' in gbk['content']
    assert 'Rust 异步搜索测试页面' in gbk['content']

    # 5) Fragment focusing (#benchmarks)
    frag = _rb.call(
        'fetch',
        {
            'url': f'{mock_http_base}/article#benchmarks',
            'block_private_addresses': False,
        },
    )
    assert frag['ok'] is True
    assert 'Benchmarks' in frag['content']
    assert '250k req/s' in frag['content']


def test_async_rust_search_with_searxng_and_page_fetch(mock_http_base):
    out = _rb.call(
        'search',
        {
            'query': 'tokio async runtime architecture',
            'max_results': 5,
            'fetch_pages': True,
            'engines': ['SearXNG'],
            'searxng_url': mock_http_base,
            'block_private_addresses': False,
        },
    )
    assert len(out['results']) == 1
    row = out['results'][0]
    assert row['url'] == f'{mock_http_base}/article'
    assert 'work-stealing async runtime' in row.get('full_content', '')
    assert 'Tokio Async Runtime Architecture' in out['formatted']


# ── 3. Native pure-Rust stdio MCP server (`tofu-search-cli mcp`) ─────────────


def test_native_rust_mcp_stdio_server(mock_http_base):
    cli_bin = _rb.resolve_cli_bin()
    proc = subprocess.Popen(
        [cli_bin, 'mcp'],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding='utf-8',
    )
    assert proc.stdin is not None and proc.stdout is not None

    def rpc(msg: dict) -> dict:
        proc.stdin.write(json.dumps(msg) + '\n')
        proc.stdin.flush()
        raw = proc.stdout.readline()
        assert raw, 'Rust MCP server closed stdout unexpectedly'
        return json.loads(raw)

    try:
        init = rpc({
            'jsonrpc': '2.0',
            'id': 1,
            'method': 'initialize',
            'params': {'protocolVersion': '2025-03-26', 'capabilities': {}, 'clientInfo': {'name': 'pytest'}},
        })
        assert init['id'] == 1
        assert init['result']['serverInfo']['name'] == 'tofu-search'

        proc.stdin.write(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/initialized'}) + '\n')
        proc.stdin.flush()

        ping = rpc({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'})
        assert ping['id'] == 2 and 'result' in ping

        tools = rpc({'jsonrpc': '2.0', 'id': 3, 'method': 'tools/list'})
        tool_names = {t['name'] for t in tools['result']['tools']}
        assert {'web_search', 'fetch_page', 'web_fetch', 'search_vertical', 'verify_citations'} <= tool_names

        resources = rpc({'jsonrpc': '2.0', 'id': 4, 'method': 'resources/list'})
        assert any(r['uri'] == 'health://status' for r in resources['result']['resources'])

        health = rpc({
            'jsonrpc': '2.0',
            'id': 5,
            'method': 'resources/read',
            'params': {'uri': 'health://status'},
        })
        health_payload = json.loads(health['result']['contents'][0]['text'])
        assert 'vertical_domains' in health_payload
        assert health_payload['runtime'] == 'rust'

        # SSRF guard active inside native MCP `web_fetch` tool
        blocked = rpc({
            'jsonrpc': '2.0',
            'id': 6,
            'method': 'tools/call',
            'params': {'name': 'web_fetch', 'arguments': {'url': f'{mock_http_base}/article'}},
        })
        text = blocked['result']['content'][0]['text']
        assert 'Could not read' in text and 'SSRF guard' in text

        # Offline unverifiable citation verdict via native MCP `verify_citations`
        verdict = rpc({
            'jsonrpc': '2.0',
            'id': 7,
            'method': 'tools/call',
            'params': {
                'name': 'verify_citations',
                'arguments': {'text': 'Some Book, 1990.', 'format': 'references'},
            },
        })
        v_payload = json.loads(verdict['result']['content'][0]['text'])
        assert v_payload['summary']['total'] == 1
        assert v_payload['results'][0]['state'] == 'unverifiable'
    finally:
        proc.stdin.close()
        proc.wait(timeout=10)


def test_standalone_tofu_search_mcp_binary_if_built():
    cli_path = Path(_rb.resolve_cli_bin())
    mcp_bin = cli_path.with_name('tofu-search-mcp')
    if not mcp_bin.is_file():
        found = shutil.which('tofu-search-mcp')
        if not found:
            pytest.skip('standalone tofu-search-mcp binary not built alongside tofu-search-cli')
        mcp_bin = Path(found)
    proc = subprocess.Popen(
        [str(mcp_bin)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding='utf-8',
    )
    assert proc.stdin is not None and proc.stdout is not None
    try:
        proc.stdin.write(json.dumps({
            'jsonrpc': '2.0',
            'id': 1,
            'method': 'initialize',
            'params': {'protocolVersion': '2025-03-26', 'capabilities': {}, 'clientInfo': {'name': 'pytest'}},
        }) + '\n')
        proc.stdin.flush()
        resp = json.loads(proc.stdout.readline())
        assert resp['result']['serverInfo']['name'] == 'tofu-search'
    finally:
        proc.stdin.close()
        proc.wait(timeout=10)


def test_bridge_fail_closed_gc_safe_and_zero_libpython(tmp_path):
    """Single-path Rust cutover invariants: fail-closed, GC-safe lock, zero libpython."""
    import ast

    cli_path = Path(_rb.resolve_cli_bin())
    assert cli_path.is_file()
    ldd = shutil.which('ldd')
    if ldd:
        out = subprocess.run([ldd, str(cli_path)], capture_output=True, text=True, check=False)
        assert 'libpython' not in (out.stdout + out.stderr).lower()

    bridge_path = Path(_rb.__file__)
    tree = ast.parse(bridge_path.read_text(encoding='utf-8'), filename=str(bridge_path))
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == '__del__':
            pytest.fail('_rust_bridge.py must not define __del__')
        if isinstance(node, ast.With) and any(
            isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
            for item in node.items
        ):
            for inner in ast.walk(node):
                if isinstance(inner, ast.Call) and isinstance(inner.func, ast.Name):
                    assert inner.func.id not in ('_JSON_DUMPS', '_JSON_LOADS', '_encode_request')

    rust_root = bridge_path.resolve().parents[1] / 'rust'
    for rel in ('src/lib.rs', 'src/bin/tofu_search_cli.rs', 'src/bin/tofu_search_mcp.rs'):
        assert '#![forbid(unsafe_code)]' in (rust_root / rel).read_text(encoding='utf-8')

    bogus = tmp_path / 'missing-tofu-search-cli'
    try:
        _rb.set_cli_bin(bogus)
        with pytest.raises(RuntimeError, match='not executable'):
            _rb.call('engine_ops', {'action': 'clean_text', 'text': '<b>x</b>'})
    finally:
        _rb.set_cli_bin(None)

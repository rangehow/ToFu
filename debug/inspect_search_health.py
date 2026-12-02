#!/usr/bin/env python3
"""Read-only diagnostic inspector for Tofu's web search & fetch health.

Checks in one pass (without leaking any API keys or proxy credentials):
  1. Local outbound egress & mihomo controller health (including /rules size).
  2. Local DNS / SSRF status on key domains.
  3. Configured search providers (free engines, SearXNG, gateway, BYOK APIs)
     and current circuit-breaker state.
  4. Optional live probes (--live) across free engines, keyless verticals, and
     official API readers, printing exact latency, result count, and failures.

Usage:
    python3 debug/inspect_search_health.py              # offline config/proxy check
    python3 debug/inspect_search_health.py --live       # run live probes (~15s)
    python3 debug/inspect_search_health.py --json       # machine-readable JSON
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import socket
import sys
import time

_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))
_PKG_ROOT = _REPO_ROOT / 'packages' / 'tofu-search'
if _PKG_ROOT.is_dir() and str(_PKG_ROOT) not in sys.path:
    sys.path.insert(0, str(_PKG_ROOT))


def _check_proxy_and_mihomo() -> dict:
    info: dict = {
        'env_proxy_configured': bool(
            os.environ.get('https_proxy') or os.environ.get('HTTPS_PROXY')
            or os.environ.get('http_proxy') or os.environ.get('HTTP_PROXY')
        ),
        'mihomo_controller': None,
    }
    try:
        from lib.http_transport.proxy_rotation import MihomoController, discover_local_controller
        local = discover_local_controller()
        if local is not None:
            ctrl = MihomoController(local.base_url, local.secret)
            t0 = time.monotonic()
            rules = ctrl.rules()
            elapsed_ms = int((time.monotonic() - t0) * 1000)
            info['mihomo_controller'] = {
                'url': local.base_url,
                'pid': local.pid,
                'rules_count': len(rules),
                'rules_read_ms': elapsed_ms,
                'ok': True,
            }
    except Exception as exc:
        info['mihomo_controller'] = {'ok': False, 'error': f'{type(exc).__name__}: {exc}'}
    return info


def _check_dns_ssrf() -> list[dict]:
    from concurrent.futures import ThreadPoolExecutor
    from tofu_search.fetch.utils import _host_is_safe, verified_host_scope

    hosts = ['www.bing.com', 'en.wikipedia.org', 'api.openalex.org', 'news.ycombinator.com']

    def _probe(host: str) -> dict:
        with verified_host_scope():
            t0 = time.monotonic()
            addrs: list[str] = []
            dns_err = ''
            try:
                addrs = sorted({info[4][0] for info in socket.getaddrinfo(host, None)})[:4]
            except OSError as exc:
                dns_err = str(exc)
            safe = _host_is_safe(host)
            return {
                'host': host,
                'safe': safe,
                'addrs': addrs,
                'dns_error': dns_err,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
            }

    with ThreadPoolExecutor(max_workers=len(hosts)) as pool:
        return list(pool.map(_probe, hosts))


def _check_config() -> dict:
    from tofu_search import _native_kernels, get_config
    from tofu_search.fetch.readers import get_readers
    from tofu_search.search.engines.gateway import configured_byok_providers
    from tofu_search.search.vertical import list_domains

    cfg = get_config()
    byok = [name for name, _key in configured_byok_providers(cfg)]
    return {
        'native_rust_loaded': _native_kernels.native is not None,
        'native_reason': _native_kernels.reason,
        'python_version': sys.version.split()[0],
        'free_engines_policy': cfg.free_engines,
        'searxng_self_hosted': bool(cfg.searxng_url),
        'gateway_configured': bool(cfg.gateway_url and cfg.gateway_api_key and cfg.gateway_sources),
        'gateway_sources': list(cfg.gateway_sources) if cfg.gateway_url else [],
        'byok_providers': byok,
        'vertical_domains': list_domains(),
        'readers': [getattr(r, 'name', type(r).__name__) for r in get_readers()],
    }


def _run_live_probes() -> dict:
    from concurrent.futures import ThreadPoolExecutor
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch.readers import get_reader
    from tofu_search.search.engines.bing import search_bing
    from tofu_search.search.engines.brave import search_brave
    from tofu_search.search.engines.ddg import search_ddg_html
    from tofu_search.search.engines.gateway import configured_byok_providers, search_byok_provider
    from tofu_search.search.engines.marginalia import search_marginalia
    from tofu_search.search.engines.searxng import search_searxng
    from tofu_search.search.vertical import search_vertical_domain

    has_proxy = bool(
        os.environ.get('https_proxy') or os.environ.get('HTTPS_PROXY')
        or os.environ.get('http_proxy') or os.environ.get('HTTP_PROXY')
    )
    # When an explicit proxy is configured on a host without direct egress,
    # probe the active proxy path directly so rate-limited engines fail fast
    # instead of waiting on dead direct TCP connects.
    probe_cfg = SearchConfig(search_deadline_secs=10, proxy_dual_attempt=not has_proxy)

    engine_probes = [
        ('Bing', lambda: search_bing('Python asyncio TaskGroup documentation', max_results=5)),
        ('DDG-HTML', lambda: search_ddg_html('Python asyncio TaskGroup', max_results=5)),
        ('Brave', lambda: search_brave('Python asyncio TaskGroup', max_results=5)),
        ('SearXNG', lambda: search_searxng('Python asyncio TaskGroup', max_results=5)),
        ('Marginalia', lambda: search_marginalia('Python asyncio', max_results=5)),
    ]
    for name, _key in configured_byok_providers():
        engine_probes.append((
            f'API:{name}',
            lambda _n=name: search_byok_provider(_n, 'Python asyncio TaskGroup', max_results=5),
        ))

    def _probe_engine(spec):
        name, fn = spec
        t0 = time.monotonic()
        try:
            with bind_call_config(probe_cfg):
                rows = fn()
            return {
                'name': name,
                'ok': bool(rows),
                'count': len(rows) if isinstance(rows, list) else 0,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
                'top_title': (rows[0].get('title', '')[:60] if isinstance(rows, list) and rows else ''),
                'error': str(getattr(rows, 'reason', '')) if not isinstance(rows, list) else '',
            }
        except Exception as exc:
            return {
                'name': name,
                'ok': False,
                'count': 0,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
                'error': f'{type(exc).__name__}: {str(exc)[:120]}',
            }

    vertical_specs = (
        ('academic', '1706.03762'),
        ('code', 'Python asyncio TaskGroup'),
        ('news', 'AI search'),
        ('reference', 'Retrieval-augmented generation'),
        ('finance', 'AAPL'),
    )

    def _probe_vertical(spec):
        domain, query = spec
        t0 = time.monotonic()
        try:
            res = search_vertical_domain(domain, query)
            return {
                'domain': domain,
                'query': query,
                'ok': bool(res and res.get('content')),
                'chars': len(res.get('content', '')) if res else 0,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
                'sources': [s.get('source', '') for s in (res or {}).get('sources', [])],
            }
        except Exception as exc:
            return {
                'domain': domain, 'query': query, 'ok': False, 'chars': 0,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
                'error': f'{type(exc).__name__}: {str(exc)[:120]}',
            }

    reader_urls = (
        'https://en.wikipedia.org/wiki/Python_(programming_language)',
        'https://stackoverflow.com/questions/231767/what-does-the-yield-keyword-do-in-python',
        'https://doi.org/10.48550/arXiv.1706.03762',
    )

    def _probe_reader(url):
        t0 = time.monotonic()
        reader = get_reader(url)
        try:
            text = reader.read(url, max_chars=4000, timeout=10) if reader else None
            return {
                'reader': getattr(reader, 'name', 'none'),
                'url': url,
                'ok': bool(text),
                'chars': len(text or ''),
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
            }
        except Exception as exc:
            return {
                'reader': getattr(reader, 'name', 'none'),
                'url': url, 'ok': False, 'chars': 0,
                'elapsed_ms': int((time.monotonic() - t0) * 1000),
                'error': f'{type(exc).__name__}: {str(exc)[:120]}',
            }

    with ThreadPoolExecutor(max_workers=12) as pool:
        eng_futs = [pool.submit(_probe_engine, s) for s in engine_probes]
        vert_futs = [pool.submit(_probe_vertical, s) for s in vertical_specs]
        read_futs = [pool.submit(_probe_reader, u) for u in reader_urls]
        engine_results = [f.result() for f in eng_futs]
        vertical_results = [f.result() for f in vert_futs]
        reader_results = [f.result() for f in read_futs]

    return {
        'engines': engine_results,
        'verticals': vertical_results,
        'readers': reader_results,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Inspect Tofu web search & fetch health.')
    parser.add_argument('--live', action='store_true', help='Run live network probes.')
    parser.add_argument('--json', action='store_true', help='Emit JSON report.')
    args = parser.parse_args(argv)

    report = {
        'proxy': _check_proxy_and_mihomo(),
        'config': _check_config(),
        'dns_ssrf': _check_dns_ssrf(),
    }
    if args.live:
        report['live'] = _run_live_probes()

    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0

    cfg = report['config']
    print(f"Python: {cfg['python_version']}  Rust native: {cfg['native_rust_loaded']} ({cfg['native_reason']})")
    print(f"Proxy env: {report['proxy']['env_proxy_configured']}  Mihomo: {report['proxy']['mihomo_controller']}")
    print(f"Free policy: {cfg['free_engines_policy']}  BYOK: {cfg['byok_providers'] or 'none'}  "
          f"SearXNG self-hosted: {cfg['searxng_self_hosted']}")
    print(f"Verticals ({len(cfg['vertical_domains'])}): {', '.join(cfg['vertical_domains'])}")
    print(f"Readers ({len(cfg['readers'])}): {', '.join(cfg['readers'])}")
    print('\nDNS / SSRF:')
    for row in report['dns_ssrf']:
        status = 'SAFE' if row['safe'] else 'BLOCKED'
        print(f"  {row['host']:24s} {status:7s} {row['elapsed_ms']:4d}ms addrs={row['addrs']} err={row['dns_error']}")
    if 'live' in report:
        print('\nLive Engines:')
        for row in report['live']['engines']:
            status = 'OK' if row['ok'] else 'FAIL'
            detail = row.get('top_title') or row.get('error') or ''
            print(f"  {row['name']:14s} {status:4s} n={row['count']:2d} {row['elapsed_ms']:5d}ms  {detail}")
        print('\nLive Verticals:')
        for row in report['live']['verticals']:
            status = 'OK' if row['ok'] else 'FAIL'
            print(f"  {row['domain']:10s} {status:4s} {row['chars']:6d} chars {row['elapsed_ms']:5d}ms  {row.get('sources') or row.get('error')}")
        print('\nLive Official API Readers:')
        for row in report['live']['readers']:
            status = 'OK' if row['ok'] else 'FAIL'
            print(f"  {row['reader']:14s} {status:4s} {row['chars']:6d} chars {row['elapsed_ms']:5d}ms  {row['url']}")
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

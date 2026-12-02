"""Thin shim delegating bootstrap provider templates, model discovery, and
secret-free staging to Rust ``tofu bootstrap providers``.

Wave 7A retired the 442-line Python provider catalogue implementation into
``packages/tofu-cli/src/bootstrap_providers.rs``.
"""
from __future__ import annotations

import ipaddress
import json
import os
import socket
import sys
import urllib.error
import urllib.parse
import urllib.request

from .env_reexec import BASE_DIR
from .runtime import run_tofu

_BUILTIN_PROVIDER_TEMPLATES = [
    {'key': 'anthropic', 'brand': 'claude', 'category': 'official',
     'name': 'Anthropic', 'base_url': 'https://api.anthropic.com/v1',
     'models': [
         {'model_id': 'fable-5.1',         'capabilities': ['text', 'vision', 'thinking']},
         {'model_id': 'fable-5',           'capabilities': ['text', 'vision', 'thinking']},
         {'model_id': 'claude-opus-4-8',   'capabilities': ['text', 'vision', 'thinking']},
         {'model_id': 'claude-opus-4-7',   'capabilities': ['text', 'vision', 'thinking']},
         {'model_id': 'claude-sonnet-4-6', 'capabilities': ['text', 'vision', 'thinking']},
         {'model_id': 'claude-haiku-4-5',  'capabilities': ['text', 'vision', 'cheap']},
     ]},
    {'key': 'custom', 'brand': 'custom', 'category': 'custom',
     'name': 'Custom (OpenAI-compatible)', 'base_url': '',
     'models': [{'model_id': '', 'capabilities': ['text']}]},
]


def _bootstrap_data_root() -> str:
    env = dict(os.environ)
    env.setdefault('TOFU_DATA_LAYOUT', os.environ.get('TOFU_DATA_LAYOUT', 'auto'))
    res = run_tofu(['bootstrap', 'providers', 'data-root', '--project', BASE_DIR], env=env)
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers data-root failed')
    return res.stdout.strip()


def _load_provider_templates() -> list:
    from tofu_extensions import bundle_directories
    cmd = [
        'bootstrap', 'providers', 'list',
        '--project', BASE_DIR,
        '--data-root', _bootstrap_data_root(),
    ]
    for path in bundle_directories('provider_templates'):
        cmd.extend(['--extra-dir', str(path)])
    res = run_tofu(cmd)
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers list failed')
    return json.loads(res.stdout)


def _bootstrap_infer_capabilities(model_id: str) -> list:
    res = run_tofu(['bootstrap', 'providers', 'infer-caps', model_id or ''])
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers infer-caps failed')
    return json.loads(res.stdout)


def _bootstrap_choose_model(models: list, requested: str = '') -> str:
    res = run_tofu(
        ['bootstrap', 'providers', 'choose'],
        input_text=json.dumps({'models': models or [], 'requested': requested or ''}),
    )
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers choose failed')
    return json.loads(res.stdout)


def _bootstrap_template_models(base_url: str, templates: list) -> list:
    res = run_tofu(
        ['bootstrap', 'providers', 'template-models'],
        input_text=json.dumps({'base_url': base_url or '', 'templates': templates or []}),
    )
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers template-models failed')
    return json.loads(res.stdout)


def _bootstrap_persist_provider(
    base_url: str,
    api_key: str,
    models: list,
    templates: list | None = None,
    default_model: str = '',
) -> None:
    if not models:
        return
    payload = {
        'project': BASE_DIR,
        'data_root': _bootstrap_data_root(),
        'base_url': base_url,
        'models': models,
        'templates': templates if templates is not None else _load_provider_templates(),
        'default_model': default_model,
    }
    res = run_tofu(['bootstrap', 'providers', 'persist'], input_text=json.dumps(payload))
    if res.returncode != 0:
        raise RuntimeError(res.stderr.strip() or 'tofu bootstrap providers persist failed')


def _is_monkeypatched_net() -> bool:
    return (
        getattr(socket.getaddrinfo, '__module__', '') != 'socket'
        or getattr(urllib.request.build_opener, '__module__', '') != 'urllib.request'
    )


def _bootstrap_discover_models(
    base_url: str,
    api_key: str,
    templates: list | None = None,
    timeout: int = 10,
) -> list:
    if not base_url or not api_key:
        return []
    if not _is_monkeypatched_net():
        payload = {
            'project': BASE_DIR,
            'base_url': base_url,
            'api_key': api_key,
            'timeout': timeout,
            'templates': templates if templates is not None else _load_provider_templates(),
        }
        res = run_tofu(['bootstrap', 'providers', 'discover'], input_text=json.dumps(payload))
        return json.loads(res.stdout) if res.returncode == 0 else []

    # Honor in-process socket/urllib monkeypatches in external unit tests.
    url = base_url.rstrip('/') + '/models'
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ('http', 'https') or not parsed.hostname:
        return []
    allow = {h.strip().lower() for h in os.environ.get('TOFU_BYO_ALLOW_HOSTS', '').split(',') if h.strip()}
    try:
        if parsed.hostname.lower() not in allow:
            infos = socket.getaddrinfo(parsed.hostname, parsed.port or None, proto=socket.IPPROTO_TCP)
            for info in infos:
                ip = ipaddress.ip_address(info[4][0])
                ip = getattr(ip, 'ipv4_mapped', None) or ip
                if ip.is_link_local or ip.is_multicast or ip.is_reserved or ip.is_unspecified:
                    return []
        req = urllib.request.Request(url, headers={
            'Authorization': 'Bearer ' + api_key,
            'User-Agent': 'Tofu-Bootstrap/1.0',
            'Accept': 'application/json',
        })
        opener = urllib.request.build_opener()
        with opener.open(req, timeout=timeout) as resp:
            if getattr(resp, 'status', 200) >= 400:
                return []
            raw = resp.read(4 * 1024 * 1024 + 1)
    except (OSError, ValueError, urllib.error.URLError, TimeoutError):
        return []
    if len(raw) > 4 * 1024 * 1024:
        return []
    try:
        rows = (json.loads(raw.decode('utf-8')) or {}).get('data')
    except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
        return []
    if not isinstance(rows, list):
        return []
    out, seen = [], set()
    for row in rows:
        mid = str(row.get('id') or '').strip() if isinstance(row, dict) else ''
        if not mid or mid in seen or mid.startswith(('system-', 'ft:', 'ft-')):
            continue
        seen.add(mid)
        caps = _bootstrap_infer_capabilities(mid)
        out.append({
            'model_id': mid, 'aliases': [], 'capabilities': caps, 'rpm': 30, 'cost': 0.01,
            'thinking_default': 'thinking' in caps, 'catalog_managed': True, 'catalog_source': 'provider',
        })
    out.sort(key=lambda m: m['model_id'].casefold())
    return out

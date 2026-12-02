"""GitHub / Code vertical — GitHub repositories, crates.io, and Stack Overflow search."""

import base64
from html import unescape as _html_unescape
import os
import re
from importlib import import_module

import requests

from tofu_search.search.vertical.base import _FETCH_FAILED, _HEADERS, logger

base = import_module('tofu_search.search.vertical.base')  # leaf, not via package: base.py

TYPE = 'github'
DOMAIN = 'code'

_EXPLICIT_RE = re.compile(
    r'^(?:github[:\s]+|gh[:\s]+)([a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+)', re.IGNORECASE)
_CRATES_RE = re.compile(
    r'^(?:crates?|cargo)[:\s]+([a-zA-Z0-9_-]+)$', re.IGNORECASE)
_BARE_RE = re.compile(r'^([a-zA-Z][a-zA-Z0-9_-]+)/([a-zA-Z][a-zA-Z0-9_.-]+)$')
_FILE_EXTS = ('.py', '.js', '.ts', '.go', '.rs', '.rb', '.java', '.c', '.h',
              '.txt', '.md', '.yml', '.yaml', '.toml', '.cfg', '.sh', '.css', '.html')
_API_UA = 'TofuSearch/0.12 (+https://github.com/tofu-search)'


def _gh_headers():
    headers = {**_HEADERS, 'User-Agent': _API_UA, 'Accept': 'application/vnd.github.v3+json'}
    token = (os.environ.get('GITHUB_TOKEN') or os.environ.get('GH_TOKEN') or '').strip()
    if token:
        headers['Authorization'] = f'Bearer {token}'
    return headers


def detect(q):
    """Detect a GitHub repo or crates.io package identifier."""
    m = _EXPLICIT_RE.match(q)
    if m:
        return (TYPE, m.group(1), {})
    m = _CRATES_RE.match(q)
    if m:
        return (TYPE, m.group(1), {'registry': 'crates'})
    # Bare owner/repo (conservative: must look like a repo, not a file path).
    m = _BARE_RE.match(q)
    if m and not any(m.group(2).endswith(ext) for ext in _FILE_EXTS):
        return (TYPE, q, {})
    return None


def _search_crate(crate_name):
    d = base._fetch_json(
        f'https://crates.io/api/v1/crates/{crate_name}',
        headers={'User-Agent': _API_UA, 'Accept': 'application/json'},
        label='crates.io',
    )
    if d is _FETCH_FAILED or not isinstance(d, dict):
        return None
    crate = d.get('crate') or {}
    name = crate.get('name') or crate_name
    version = crate.get('max_stable_version') or crate.get('newest_version') or ''
    desc = (crate.get('description') or '').strip()
    downloads = crate.get('downloads') or 0
    recent = crate.get('recent_downloads') or 0
    repo = crate.get('repository') or ''
    docs = crate.get('documentation') or f'https://docs.rs/{name}'
    url = f'https://crates.io/crates/{name}'
    parts = [f'## {name} ({version}) — Rust Crate']
    if desc:
        parts.append(f'**Description**: {desc}')
    parts.append(f'**Downloads**: {downloads:,} total ({recent:,} recent)')
    if repo:
        parts.append(f'**Repository**: {repo}')
    parts.append(f'**Docs**: {docs}')
    parts.append(f'**URL**: {url}')
    return {
        'domain': DOMAIN, 'type': TYPE, 'identifier': name,
        'content': '\n'.join(parts), 'source': 'crates.io',
        'items': [{'title': f'{name} {version}', 'snippet': desc[:240], 'url': url,
                   'type': TYPE, 'source': 'crates.io'}],
    }


def _search_code_free_text(query):
    """Search GitHub repositories and Stack Overflow Q&A for free-text dev queries."""
    items = []
    parts = [f'## Developer Search: "{query}"', '']

    gh_data = base._fetch_json(
        'https://api.github.com/search/repositories',
        params={'q': query, 'sort': 'stars', 'order': 'desc', 'per_page': '6'},
        headers=_gh_headers(), label='GitHub Search',
    )
    if gh_data is not _FETCH_FAILED and isinstance(gh_data, dict):
        repos = gh_data.get('items') or []
        if repos:
            parts.append('### Top GitHub Repositories')
            for repo in repos[:6]:
                full_name = repo.get('full_name') or ''
                url = repo.get('html_url') or ''
                if not full_name or not url:
                    continue
                stars = int(repo.get('stargazers_count') or 0)
                lang = repo.get('language') or ''
                desc = (repo.get('description') or '').strip()
                meta = f'{stars:,}★' + (f', {lang}' if lang else '')
                parts.append(f'- **{full_name}** ({meta}) — {desc[:180]}\n  {url}')
                items.append({
                    'title': f'{full_name} ({meta})',
                    'snippet': desc[:240],
                    'url': url,
                    'type': TYPE,
                    'source': 'GitHub',
                })

    so_data = base._fetch_json(
        'https://api.stackexchange.com/2.3/search/advanced',
        params={'q': query, 'site': 'stackoverflow', 'order': 'desc',
                'sort': 'relevance', 'pagesize': '6'},
        headers={'User-Agent': _API_UA, 'Accept': 'application/json'},
        label='Stack Overflow Search',
    )
    if so_data is not _FETCH_FAILED and isinstance(so_data, dict):
        questions = so_data.get('items') or []
        if questions:
            parts.append('\n### Stack Overflow Questions')
            for q in questions[:6]:
                title = _html_unescape((q.get('title') or '').strip())
                url = q.get('link') or ''
                if not title or not url:
                    continue
                score = int(q.get('score') or 0)
                ans = int(q.get('answer_count') or 0)
                accepted = ' ✓' if q.get('is_answered') else ''
                tags = ', '.join((q.get('tags') or [])[:4])
                parts.append(f'- **{title}** (score {score}, {ans} answers{accepted}) [{tags}]\n  {url}')
                items.append({
                    'title': title,
                    'snippet': f'score {score}, {ans} answers [{tags}]',
                    'url': url,
                    'type': TYPE,
                    'source': 'Stack Overflow',
                })

    if not items:
        return None
    return {
        'domain': DOMAIN, 'type': TYPE, 'identifier': query,
        'content': '\n'.join(parts), 'source': 'GitHub + Stack Overflow',
        'items': items,
    }


def search(identifier, params):
    """Look up a GitHub repository, crates.io crate, or free-text dev query."""
    params = params or {}
    if params.get('registry') == 'crates':
        return _search_crate(identifier)
    if params.get('mode') == 'search':
        return _search_code_free_text(identifier)
    try:
        d = base._fetch_json(
            f'https://api.github.com/repos/{identifier}',
            headers=_gh_headers(), label='GitHub',
        )
        if d is _FETCH_FAILED:
            return None

        full_name = d.get('full_name', identifier)
        description = d.get('description', '')
        stars = d.get('stargazers_count', 0)
        forks = d.get('forks_count', 0)
        language = d.get('language', '')
        lic = (d.get('license') or {})
        license_name = lic.get('spdx_id', '') or lic.get('name', '') if isinstance(lic, dict) else ''
        topics = d.get('topics', [])
        created = d.get('created_at', '')[:10]
        updated = d.get('updated_at', '')[:10]
        html_url = d.get('html_url', f'https://github.com/{identifier}')
        open_issues = d.get('open_issues_count', 0)

        parts = [f'## {full_name}']
        if description:
            parts.append(f'**Description**: {description}')
        parts.append(f'**Stars**: {stars:,}  |  **Forks**: {forks:,}  |  **Issues**: {open_issues:,}')
        if language:
            parts.append(f'**Language**: {language}')
        if license_name:
            parts.append(f'**License**: {license_name}')
        if topics:
            parts.append(f'**Topics**: {", ".join(topics[:10])}')
        parts.append(f'**Created**: {created}  |  **Updated**: {updated}')
        parts.append(f'**URL**: {html_url}')

        # Fetch README (separate request, best-effort)
        try:
            r2 = base.http_get(
                f'https://api.github.com/repos/{identifier}/readme',
                headers=_gh_headers(),
                timeout=8,
            )
            if r2.ok:
                content = base64.b64decode(r2.json().get('content', '')).decode('utf-8', errors='replace')
                if content:
                    parts.append(f'\n--- README ---\n{content[:2500]}')
        except (requests.RequestException, ValueError) as e:
            # ValueError covers JSON decode + base64 decode failures.
            logger.debug('[Vertical] GitHub README fetch skipped for %s: %s',
                         identifier, e)

        return {'domain': DOMAIN, 'type': TYPE, 'identifier': identifier,
                'content': '\n'.join(parts), 'source': 'GitHub'}
    except Exception as e:
        logger.warning('[Vertical] GitHub lookup failed for %s: %s', identifier, e)
        return None

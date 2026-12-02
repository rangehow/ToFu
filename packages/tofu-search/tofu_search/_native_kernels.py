"""Native text and structured-retrieval kernels when this installation ships them.

``tofu_search._native`` is the Rust extension built by ``rust/pyproject.toml``
(maturin). The pure-Python build and a source checkout have no extension; their
modules keep the Python implementations, which are also the parity oracle in
``tests/test_native_parity.py``. A present but unloadable extension is an
installation fault and raises instead of silently selecting the slower path.

The kernels reproduce CPython 3.12.13+ ``html.parser``/``urllib.parse``
behaviour (the interpreter that recorded the corpus golden); 3.12.0-3.12.12
and other minor versions parse malformed documents differently. On those
interpreters the extension is ignored, so the Python implementation remains
the safe path even if a wheel was installed for another interpreter.

The selected backend is recorded once per process: a source copy without the
extension falls back silently, and a deployment cannot otherwise prove which
backend a serving process chose.
"""

from html import unescape as _html_unescape
import importlib
import json
import logging
import re
import sys
from urllib.parse import parse_qs, unquote, urlsplit
import xml.etree.ElementTree as ET

_log = logging.getLogger('tofu_search.native_kernels')
_native_path = None


def supports_python(version_info) -> bool:
    version = tuple(version_info[:3])
    return (3, 12, 13) <= version < (3, 13)


if supports_python(sys.version_info):
    try:
        native = importlib.import_module('tofu_search._native')
    except ModuleNotFoundError as error:
        if error.name != 'tofu_search._native':
            raise
        native = None
        reason = 'extension-absent'
    else:
        _native_path = getattr(native, '__file__', None)
        reason = 'loaded'
else:
    native = None
    reason = 'unsupported-interpreter'

_log.info('[NativeKernels] backend=%s reason=%s interpreter=%s extension=%s',
          'native' if native is not None else 'python',
          reason, sys.version.split()[0], _native_path)


# ═══════════════════════════════════════════════════════
#  Structured API / Feed / BYOK Provider Kernel Oracles
#  Authoritative runtime implementation: rust/src/structured.rs &
#  rust/src/providers_api.rs (exposed via tofu_search._native).
#  The Python functions below are the behavioral parity oracle used only when
#  the compiled Rust extension is absent or skipped on unsupported interpreters.
# ═══════════════════════════════════════════════════════

_TAG_RE = re.compile(r'<[^>]+>')


def _ws(text: str) -> str:
    return ' '.join((text or '').split())


def _collapse_blanks(text: str) -> str:
    lines: list[str] = []
    blank_run = 0
    in_code = False
    for raw in (text or '').replace('\r\n', '\n').split('\n'):
        stripped = raw.strip()
        if stripped == '```':
            in_code = not in_code
            blank_run = 0
            lines.append('```')
            continue
        if in_code:
            lines.append(raw.rstrip())
            continue
        if not stripped:
            blank_run += 1
            if blank_run <= 1 and lines:
                lines.append('')
        else:
            blank_run = 0
            lines.append(stripped)
    while lines and not lines[-1]:
        lines.pop()
    return '\n'.join(lines)


def _py_html_fragment_to_text(html: str) -> str:
    if not html:
        return ''
    out: list[str] = []
    in_pre = False
    pos = 0
    for m in _TAG_RE.finditer(html):
        out.append(html[pos:m.start()])
        pos = m.end()
        raw = m.group(0)[1:-1].strip().lower()
        closing = raw.startswith('/')
        name = raw.lstrip('/').split()[0].rstrip('/') if raw.lstrip('/') else ''
        if name == 'pre':
            in_pre = not closing
            out.append('\n```\n')
        elif name == 'code' and not in_pre:
            out.append('`')
        elif name in ('p', 'div', 'blockquote', 'h1', 'h2', 'h3', 'h4', 'tr'):
            out.append('\n\n')
        elif name == 'br':
            out.append('\n')
        elif name == 'li' and not closing:
            out.append('\n- ')
    out.append(html[pos:])
    return _collapse_blanks(_html_unescape(''.join(out)))


def _reconstruct_abstract_obj(obj) -> str:
    if not isinstance(obj, dict):
        return ''
    idx = obj.get('abstract_inverted_index') if 'abstract_inverted_index' in obj else obj
    if not isinstance(idx, dict):
        return ''
    positioned: list[tuple[int, str]] = []
    for word, positions in idx.items():
        if isinstance(positions, list):
            for p in positions:
                if isinstance(p, int) and p >= 0:
                    positioned.append((p, str(word)))
    if not positioned:
        return ''
    positioned.sort(key=lambda item: item[0])
    return _ws(' '.join(word for _, word in positioned))


def _py_reconstruct_openalex_abstract(json_text: str) -> str:
    try:
        return _reconstruct_abstract_obj(json.loads(json_text))
    except Exception:
        return ''


def _extract_openalex_work(item: dict) -> dict | None:
    if not isinstance(item, dict):
        return None
    title = _ws(item.get('display_name') or item.get('title') or '')
    if not title:
        return None
    oa_id_full = str(item.get('id') or '')
    wid = oa_id_full.rsplit('/', 1)[-1] if oa_id_full else ''
    year = str(item['publication_year']) if item.get('publication_year') is not None else ''
    citations = int(item.get('cited_by_count') or 0)
    raw_doi = str(item.get('doi') or '')
    doi = re.sub(r'^https?://doi\.org/', '', raw_doi)
    arxiv_id = ''
    if doi.lower().startswith('10.48550/arxiv.'):
        arxiv_id = doi[len('10.48550/arxiv.'):]
    primary = item.get('primary_location') or {}
    landing_url = str(primary.get('landing_page_url') or '')
    pdf_url = str(((item.get('open_access') or {}).get('oa_url'))
                  or primary.get('pdf_url') or '')
    if not arxiv_id:
        for cand in (landing_url, pdf_url):
            m = re.search(r'arxiv\.org/(?:abs|pdf)/(\d{4}\.\d{4,5}(?:v\d+)?)', cand)
            if m:
                arxiv_id = m.group(1)
                break
    if arxiv_id:
        url = f'https://arxiv.org/abs/{arxiv_id}'
    elif landing_url.startswith(('http://', 'https://')):
        url = landing_url
    elif doi:
        url = f'https://doi.org/{doi}'
    else:
        url = oa_id_full
    venue = str(((primary.get('source') or {}).get('display_name')) or '')
    authors: list[str] = []
    for a in (item.get('authorships') or [])[:12]:
        name = _ws(((a or {}).get('author') or {}).get('display_name') or '')
        if name:
            authors.append(name)
    return {
        'id': wid,
        'title': title,
        'year': year,
        'citations': citations,
        'doi': doi,
        'arxiv_id': arxiv_id,
        'url': url,
        'pdf_url': pdf_url,
        'authors': authors,
        'venue': venue,
        'abstract_text': _reconstruct_abstract_obj(item),
    }


def _py_parse_openalex_works(json_text: str, max_results: int = 15) -> list[dict]:
    try:
        root = json.loads(json_text)
    except Exception:
        return []
    if not isinstance(root, dict) or not isinstance(root.get('results'), list):
        return []
    out: list[dict] = []
    for item in root['results']:
        if len(out) >= max_results:
            break
        parsed = _extract_openalex_work(item)
        if parsed is not None:
            out.append(parsed)
    return out


def _py_format_openalex_work(json_text: str) -> str | None:
    try:
        root = json.loads(json_text)
    except Exception:
        return None
    w = _extract_openalex_work(root)
    if w is None:
        return None
    parts = [f"## {w['title']}"]
    if w['arxiv_id']:
        parts.append(f"**arXiv**: {w['arxiv_id']}")
    if w['doi']:
        parts.append(f"**DOI**: {w['doi']}")
    if w['year']:
        parts.append(f"**Published**: {w['year']}")
    if w['authors']:
        parts.append(f"**Authors**: {', '.join(w['authors'])}")
    if w['venue']:
        parts.append(f"**Venue**: {w['venue']}")
    if w['citations'] > 0:
        parts.append(f"**Citations**: {w['citations']}")
    if w['url']:
        parts.append(f"**URL**: {w['url']}")
    if w['pdf_url'] and w['pdf_url'] != w['url']:
        parts.append(f"**Open Access PDF**: {w['pdf_url']}")
    if w['abstract_text']:
        parts.append(f"\n**Abstract**: {w['abstract_text'][:2500]}")
    return '\n'.join(parts)


def _clean_feed_url(raw: str) -> str | None:
    url = _html_unescape((raw or '').strip())
    if 'bing.com/news/apiclick.aspx' in url:
        vals = parse_qs(urlsplit(url).query).get('url') or []
        if vals and vals[0]:
            url = unquote(vals[0])
    if not url.startswith(('http://', 'https://')):
        return None
    if any(ch.isspace() or ord(ch) < 32 for ch in url):
        return None
    return url


def _py_parse_rss_feed(xml_text: str, default_source: str = 'RSS',
                       max_results: int = 10) -> list[dict]:
    if not xml_text or max_results <= 0:
        return []
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError:
        return []

    def _local(tag: str) -> str:
        return tag.rsplit('}', 1)[-1].lower()

    items = [el for el in root.iter() if _local(el.tag) == 'item']
    is_atom = not items
    if is_atom:
        items = [el for el in root.iter() if _local(el.tag) == 'entry']

    out: list[dict] = []
    for item in items:
        if len(out) >= max_results:
            break
        fields: dict[str, str] = {}
        atom_href = ''
        for child in item:
            name = _local(child.tag)
            if name == 'link' and child.attrib.get('href') and not atom_href:
                atom_href = child.attrib['href']
            text = ''.join(child.itertext()).strip()
            if text and name not in fields:
                fields[name] = text
        title = _ws(_html_unescape(_py_html_fragment_to_text(fields.get('title', ''))))
        raw_link = (atom_href or fields.get('link', '')) if is_atom else (fields.get('link', '') or atom_href)
        url = _clean_feed_url(raw_link)
        if not title or not url:
            continue
        raw_desc = fields.get('description') or fields.get('summary') or fields.get('content') or ''
        snippet = _ws(_py_html_fragment_to_text(_html_unescape(raw_desc)))
        publisher = _ws(_html_unescape(fields.get('source', '')))
        pub_date = _ws(_html_unescape(
            fields.get('pubdate') or fields.get('published') or fields.get('updated') or ''))
        row = {
            'title': title[:200],
            'snippet': snippet[:500],
            'url': url,
            'source': f'{default_source} ({publisher})' if publisher else default_source,
        }
        if pub_date:
            row['published_date'] = pub_date
        out.append(row)
    return out


def _py_format_wikipedia_extract(json_text: str, url: str = '') -> str | None:
    try:
        root = json.loads(json_text)
    except Exception:
        return None
    pages = (root.get('query') or {}).get('pages')
    if isinstance(pages, list) and pages:
        page = pages[0]
    elif isinstance(pages, dict) and pages:
        page = next(iter(pages.values()))
    else:
        return None
    if not isinstance(page, dict) or 'missing' in page:
        return None
    title = str(page.get('title') or '').strip()
    extract = str(page.get('extract') or '').strip()
    if not extract:
        return None
    parts: list[str] = []
    if title:
        parts.append(f'# {title}')
    if url:
        parts.append(f'Source: {url}')
    parts.append('')
    parts.append(_collapse_blanks(extract))
    return '\n'.join(parts)


def _py_format_stackexchange_qa(question_json: str, answers_json: str = '') -> str | None:
    try:
        q_items = (json.loads(question_json) or {}).get('items') or []
    except Exception:
        return None
    if not q_items or not isinstance(q_items[0], dict):
        return None
    q = q_items[0]
    title = _html_unescape(str(q.get('title') or '').strip())
    body = _py_html_fragment_to_text(str(q.get('body') or ''))
    if not title and not body:
        return None
    score = int(q.get('score') or 0)
    tags = [str(t) for t in (q.get('tags') or []) if isinstance(t, str)]
    link = str(q.get('link') or '')
    parts: list[str] = []
    if title:
        parts.append(f'# {title}')
    meta = [f'Score: {score}']
    if tags:
        meta.append(f"Tags: {', '.join(tags)}")
    if link:
        meta.append(f'URL: {link}')
    parts.append(' | '.join(meta))
    if body:
        parts.append(f'\n## Question\n\n{body}')
    if answers_json:
        try:
            a_items = (json.loads(answers_json) or {}).get('items') or []
        except Exception:
            a_items = []
        ranked: list[tuple[bool, int, str]] = []
        for item in a_items:
            if not isinstance(item, dict):
                continue
            a_body = _py_html_fragment_to_text(str(item.get('body') or ''))
            if a_body:
                ranked.append((bool(item.get('is_accepted')), int(item.get('score') or 0), a_body))
        ranked.sort(key=lambda r: (r[0], r[1]), reverse=True)
        for idx, (accepted, a_score, a_body) in enumerate(ranked[:5], 1):
            badge = ' [Accepted]' if accepted else ''
            parts.append(f'\n## Answer {idx}{badge} (score {a_score})\n\n{a_body}')
    return '\n'.join(parts)


def _py_format_hn_thread(item_json: str, comments_json: list[str] | None = None) -> str | None:
    try:
        item = json.loads(item_json)
    except Exception:
        return None
    if not isinstance(item, dict):
        return None
    title = _html_unescape(str(item.get('title') or '').strip())
    text = _py_html_fragment_to_text(str(item.get('text') or ''))
    if not title and not text:
        return None
    author = str(item.get('by') or item.get('author') or 'unknown')
    score = int(item.get('score') if item.get('score') is not None else (item.get('points') or 0))
    url = str(item.get('url') or '')
    item_id = int(item.get('id') or 0)
    parts: list[str] = []
    if title:
        parts.append(f'# {title}')
    meta = [f'Author: {author}', f'Points: {score}']
    if item_id > 0:
        meta.append(f'HN: https://news.ycombinator.com/item?id={item_id}')
    if url:
        meta.append(f'Link: {url}')
    parts.append(' | '.join(meta))
    if text:
        parts.append(f'\n{text}')
    rendered: list[str] = []
    for child in (item.get('children') or [])[:12]:
        if isinstance(child, dict):
            c_text = _py_html_fragment_to_text(str(child.get('text') or ''))
            if c_text:
                rendered.append(f"### {child.get('author') or 'anon'}\n{c_text}")
    for raw in (comments_json or [])[:12]:
        try:
            c = json.loads(raw)
        except Exception:
            continue
        if not isinstance(c, dict) or c.get('deleted') or c.get('dead'):
            continue
        c_text = _py_html_fragment_to_text(str(c.get('text') or ''))
        if c_text:
            rendered.append(f"### {c.get('by') or 'anon'}\n{c_text}")
    if rendered:
        parts.append('\n## Top Comments\n')
        parts.append('\n\n'.join(rendered))
    return '\n'.join(parts)


def _py_format_github_item(item_json: str, comments_json: str = '',
                           kind: str = 'issue') -> str | None:
    try:
        item = json.loads(item_json)
    except Exception:
        return None
    if not isinstance(item, dict):
        return None
    title = str(item.get('title') or item.get('name') or item.get('tag_name') or '').strip()
    body = str(item.get('body') or '').strip()
    if not title and not body:
        return None
    prefix = {'pull': 'PR', 'release': 'Release'}.get(kind, 'Issue')
    parts = [f'# [{prefix}] {title}']
    meta: list[str] = []
    if item.get('state'):
        meta.append(f"State: {item['state']}")
    if item.get('tag_name'):
        meta.append(f"Tag: {item['tag_name']}")
    user = (item.get('user') or item.get('author') or {})
    if isinstance(user, dict) and user.get('login'):
        meta.append(f"Author: @{user['login']}")
    created = str(item.get('published_at') or item.get('created_at') or '')[:10]
    if created:
        meta.append(f'Date: {created}')
    if item.get('html_url'):
        meta.append(f"URL: {item['html_url']}")
    if meta:
        parts.append(' | '.join(meta))
    labels = [l.get('name') for l in (item.get('labels') or [])
              if isinstance(l, dict) and l.get('name')]
    if labels:
        parts.append(f"Labels: {', '.join(labels)}")
    if body:
        parts.append(f'\n{body}')
    if comments_json:
        try:
            comments = json.loads(comments_json)
        except Exception:
            comments = []
        if isinstance(comments, list):
            rendered: list[str] = []
            for c in comments[:12]:
                if not isinstance(c, dict):
                    continue
                c_body = str(c.get('body') or '').strip()
                if not c_body:
                    continue
                c_user = ((c.get('user') or {}).get('login')) or 'unknown'
                c_day = str(c.get('created_at') or '')[:10]
                rendered.append(f'### @{c_user} ({c_day})\n{c_body}')
            if rendered:
                parts.append('\n## Comments\n')
                parts.append('\n\n'.join(rendered))
    return '\n'.join(parts)


def _valid_http_url(url: str) -> bool:
    u = (url or '').strip()
    return (u.startswith(('http://', 'https://')) and len(u) <= 8192
            and not any(ch.isspace() or ord(ch) < 32 for ch in u))


def _py_build_provider_request(provider: str, query: str, max_results: int = 6,
                               freshness: str = '', full_content: bool = False,
                               api_key: str = '') -> dict:
    name = (provider or '').strip().lower()
    count = max(1, min(int(max_results or 6), 20))
    fresh = (freshness or '').strip().lower()
    key = (api_key or '').strip()
    if not key:
        raise ValueError(f'missing API key for provider {name}')
    if name == 'tavily':
        payload = {
            'query': query,
            'max_results': count,
            'search_depth': 'advanced' if full_content else 'basic',
            'include_raw_content': bool(full_content),
        }
        if fresh in ('day', 'week', 'month', 'year'):
            payload['time_range'] = fresh
        return {
            'method': 'POST',
            'url': 'https://api.tavily.com/search',
            'headers': {'Content-Type': 'application/json', 'Accept': 'application/json',
                        'Authorization': f'Bearer {key}'},
            'params': {},
            'body_json': json.dumps(payload, separators=(',', ':'), ensure_ascii=False),
        }
    if name == 'brave_api':
        params = {'q': query, 'count': str(count)}
        fmap = {'day': 'pd', 'week': 'pw', 'month': 'pm', 'year': 'py'}
        if fresh in fmap:
            params['freshness'] = fmap[fresh]
        return {
            'method': 'GET',
            'url': 'https://api.search.brave.com/res/v1/web/search',
            'headers': {'Accept': 'application/json', 'X-Subscription-Token': key},
            'params': params,
            'body_json': '',
        }
    if name == 'exa':
        contents = {'text': True, 'highlights': True} if full_content else {'highlights': True}
        payload = {'query': query, 'numResults': count, 'contents': contents}
        return {
            'method': 'POST',
            'url': 'https://api.exa.ai/search',
            'headers': {'Content-Type': 'application/json', 'Accept': 'application/json',
                        'x-api-key': key},
            'params': {},
            'body_json': json.dumps(payload, separators=(',', ':'), ensure_ascii=False),
        }
    if name == 'serper':
        payload = {'q': query, 'num': count}
        fmap = {'day': 'qdr:d', 'week': 'qdr:w', 'month': 'qdr:m', 'year': 'qdr:y'}
        if fresh in fmap:
            payload['tbs'] = fmap[fresh]
        return {
            'method': 'POST',
            'url': 'https://google.serper.dev/search',
            'headers': {'Content-Type': 'application/json', 'Accept': 'application/json',
                        'X-API-KEY': key},
            'params': {},
            'body_json': json.dumps(payload, separators=(',', ':'), ensure_ascii=False),
        }
    if name == 'bocha':
        payload = {'query': query, 'count': count, 'summary': True}
        fmap = {'day': 'oneDay', 'week': 'oneWeek', 'month': 'oneMonth', 'year': 'oneYear'}
        if fresh in fmap:
            payload['freshness'] = fmap[fresh]
        return {
            'method': 'POST',
            'url': 'https://api.bochaai.com/v1/web-search',
            'headers': {'Content-Type': 'application/json', 'Accept': 'application/json',
                        'Authorization': f'Bearer {key}'},
            'params': {},
            'body_json': json.dumps(payload, separators=(',', ':'), ensure_ascii=False),
        }
    raise ValueError(f'unsupported BYOK search provider: {name}')


def _py_parse_provider_response(provider: str, body_json: str,
                                max_results: int = 6) -> list[dict]:
    name = (provider or '').strip().lower()
    root = json.loads(body_json)
    if not isinstance(root, dict):
        raise ValueError(f'{name} response must be a JSON object')
    source = f'API:{name}'
    out: list[dict] = []

    if name == 'tavily':
        items = root.get('results')
        if not isinstance(items, list):
            raise ValueError('tavily response missing results array')
        for item in items:
            if len(out) >= max_results:
                break
            if not isinstance(item, dict):
                continue
            url = str(item.get('url') or '').strip()
            title = _ws(str(item.get('title') or ''))
            if not _valid_http_url(url) or not title:
                continue
            content = str(item.get('content') or '').strip()
            raw = str(item.get('raw_content') or '').strip()
            row = {'title': title[:200], 'snippet': _ws(content)[:500], 'url': url, 'source': source}
            full = raw or (content if len(content) >= 400 else '')
            if full:
                row['full_content'] = full
            if item.get('published_date'):
                row['published_date'] = str(item['published_date'])
            out.append(row)
        return out

    if name == 'brave_api':
        items = (root.get('web') or {}).get('results') if isinstance(root.get('web'), dict) else None
        if not isinstance(items, list):
            raise ValueError('brave_api response missing web.results array')
        for item in items:
            if len(out) >= max_results:
                break
            if not isinstance(item, dict):
                continue
            url = str(item.get('url') or '').strip()
            title = _ws(str(item.get('title') or ''))
            if not _valid_http_url(url) or not title:
                continue
            desc = _ws(str(item.get('description') or ''))
            extras = [s for s in (item.get('extra_snippets') or [])[:2] if isinstance(s, str)]
            for ex in extras:
                clean = _ws(ex)
                if clean:
                    desc = f'{desc} {clean}'.strip()
            row = {'title': title[:200], 'snippet': desc[:500], 'url': url, 'source': source}
            pub = item.get('page_age') or item.get('age')
            if pub:
                row['published_date'] = str(pub)
            out.append(row)
        return out

    if name == 'exa':
        items = root.get('results')
        if not isinstance(items, list):
            raise ValueError('exa response missing results array')
        for item in items:
            if len(out) >= max_results:
                break
            if not isinstance(item, dict):
                continue
            url = str(item.get('url') or '').strip()
            title = _ws(str(item.get('title') or ''))
            if not _valid_http_url(url) or not title:
                continue
            highlights = [_ws(s) for s in (item.get('highlights') or []) if isinstance(s, str) and _ws(s)]
            text = str(item.get('text') or '').strip()
            snippet = ' ... '.join(highlights) if highlights else _ws(text)
            row = {'title': title[:200], 'snippet': snippet[:500], 'url': url, 'source': source}
            if len(text) >= 200:
                row['full_content'] = text
            if item.get('publishedDate'):
                row['published_date'] = str(item['publishedDate'])
            out.append(row)
        return out

    if name == 'serper':
        items = root.get('organic')
        if not isinstance(items, list):
            raise ValueError('serper response missing organic array')
        for item in items:
            if len(out) >= max_results:
                break
            if not isinstance(item, dict):
                continue
            url = str(item.get('link') or '').strip()
            title = _ws(str(item.get('title') or ''))
            if not _valid_http_url(url) or not title:
                continue
            row = {'title': title[:200], 'snippet': _ws(str(item.get('snippet') or ''))[:500],
                   'url': url, 'source': source}
            if item.get('date'):
                row['published_date'] = str(item['date'])
            out.append(row)
        return out

    if name == 'bocha':
        wp = ((root.get('data') or {}).get('webPages') or {}) if isinstance(root.get('data'), dict) else {}
        items = wp.get('value') if isinstance(wp, dict) else None
        if not isinstance(items, list):
            raise ValueError('bocha response missing data.webPages.value array')
        for item in items:
            if len(out) >= max_results:
                break
            if not isinstance(item, dict):
                continue
            url = str(item.get('url') or '').strip()
            title = _ws(str(item.get('name') or ''))
            if not _valid_http_url(url) or not title:
                continue
            summary = str(item.get('summary') or '').strip()
            snippet_raw = str(item.get('snippet') or '').strip()
            row = {'title': title[:200], 'snippet': _ws(snippet_raw or summary)[:500],
                   'url': url, 'source': source}
            if len(summary) >= 300:
                row['full_content'] = summary
            if item.get('datePublished'):
                row['published_date'] = str(item['datePublished'])
            out.append(row)
        return out

    raise ValueError(f'unsupported BYOK search provider: {name}')


PYTHON_STRUCTURED_KERNELS = {
    'html_fragment_to_text': _py_html_fragment_to_text,
    'reconstruct_openalex_abstract': _py_reconstruct_openalex_abstract,
    'parse_openalex_works': _py_parse_openalex_works,
    'format_openalex_work': _py_format_openalex_work,
    'parse_rss_feed': _py_parse_rss_feed,
    'format_wikipedia_extract': _py_format_wikipedia_extract,
    'format_stackexchange_qa': _py_format_stackexchange_qa,
    'format_hn_thread': _py_format_hn_thread,
    'format_github_item': _py_format_github_item,
    'build_provider_request': _py_build_provider_request,
    'parse_provider_response': _py_parse_provider_response,
}


def _select(name: str):
    fn = getattr(native, name, None) if native is not None else None
    return fn if fn is not None else PYTHON_STRUCTURED_KERNELS[name]


html_fragment_to_text = _select('html_fragment_to_text')
reconstruct_openalex_abstract = _select('reconstruct_openalex_abstract')
parse_openalex_works = _select('parse_openalex_works')
format_openalex_work = _select('format_openalex_work')
parse_rss_feed = _select('parse_rss_feed')
format_wikipedia_extract = _select('format_wikipedia_extract')
format_stackexchange_qa = _select('format_stackexchange_qa')
format_hn_thread = _select('format_hn_thread')
format_github_item = _select('format_github_item')
build_provider_request = _select('build_provider_request')
parse_provider_response = _select('parse_provider_response')

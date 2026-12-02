"""arXiv URL/ID extraction + title/keyword search (Rust pure logic + thin HTTP edges)."""

import time
import xml.etree.ElementTree as ET
from urllib.parse import quote

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call
from lib.paper.arxiv_errors import ArxivQuerySyntaxError
from lib.paper.contracts import PAPER_TITLE_BATCH_MAX_IDS

logger = get_logger(__name__)


def http_get(*args, **kwargs):
    """Request-loaded HTTP seam retained for title-resolution tests."""
    from lib.http_transport.client import http_get as _http_get

    return _http_get(*args, **kwargs)


_ARXIV_API_URL = 'http://export.arxiv.org/api/query'
_ARXIV_EPRINT_URL = 'https://arxiv.org/e-print/'
_ARXIV_EPRINT_MAX_BYTES = 128 * 1024 * 1024
_ATOM_NS = {'atom': 'http://www.w3.org/2005/Atom'}
_ARXIV_TITLE_RETRIES = 2
_ARXIV_TITLE_RETRY_SLEEP = 1.5
_ARXIV_SEARCH_RETRIES = 3
_ARXIV_SEARCH_RETRY_SLEEP = 3.0


def _extract_arxiv_id(url_or_id):
    """Extract arXiv paper ID from various URL formats."""
    if not isinstance(url_or_id, str):
        return None
    return _rust_call('extract_arxiv_id', {'url_or_id': url_or_id})


def normalize_arxiv_id(value) -> str:
    """Return a bare, versionless arXiv id from model/library wire shapes."""
    return _rust_call('normalize_arxiv_id', {'value': value}, sanitize=True)


def fetch_eprint(url_or_id, destination, *, max_bytes: int = _ARXIV_EPRINT_MAX_BYTES):
    """Stream one arXiv e-print source archive to *destination* (bounded)."""
    from lib.http_transport.client import http_stream
    from lib.paper.builds.errors import BuildError

    arxiv_id = _extract_arxiv_id(url_or_id)
    if not arxiv_id:
        raise BuildError('arxiv_unavailable', 'Not a recognizable arXiv id or URL')
    url = _ARXIV_EPRINT_URL + arxiv_id
    written = 0
    try:
        with http_stream('GET', url, timeout=90) as resp:
            if getattr(resp, 'status_code', 200) != 200:
                raise BuildError('arxiv_unavailable',
                                 'arXiv returned HTTP %s for the source archive'
                                 % getattr(resp, 'status_code', '?'))
            length = resp.headers.get('Content-Length') if resp.headers else None
            if length and int(length) > max_bytes:
                raise BuildError('archive_limit', 'arXiv source archive exceeds the byte limit')
            with open(destination, 'wb') as target:
                for chunk in resp.iter_content(256 * 1024):
                    if not chunk:
                        continue
                    written += len(chunk)
                    if written > max_bytes:
                        raise BuildError('archive_limit',
                                         'arXiv source archive exceeds the byte limit')
                    target.write(chunk)
    except BuildError:
        raise
    except Exception as exc:
        raise BuildError('arxiv_unavailable',
                         'Cannot download the arXiv source archive: %s' % exc) from exc
    if not written:
        raise BuildError('arxiv_source_unavailable',
                         'This paper has no downloadable TeX source (PDF-only)')
    return destination


def _strip_arxiv_text(s):
    """Collapse whitespace/newlines in arXiv Atom title/summary fields."""
    return _rust_call('strip_arxiv_text', {'text': str(s or '')})


def _token_set(s):
    """Lowercase alphanumeric token set, for title-overlap scoring."""
    return set(_rust_call('arxiv_token_set', {'text': str(s or '')}))


def _rerank_by_title(query, results):
    """Re-rank arXiv results so on-topic titles beat arXiv's loose ``all:`` scoring."""
    return _rust_call('rerank_by_title', {'query': str(query or ''), 'results': list(results or [])}, sanitize=True)


def _fetch_title_via_api(arxiv_id):
    """Resolve a title via the arXiv Atom API. Returns '' on failure."""
    url = f'{_ARXIV_API_URL}?id_list={quote(arxiv_id)}&max_results=1'
    resp = http_get(url, timeout=15,
                    headers={'User-Agent': 'Mozilla/5.0 (compatible; TofuBot/1.0)'})
    resp.raise_for_status()
    root = ET.fromstring(resp.content)
    entry = root.find('atom:entry', _ATOM_NS)
    if entry is None:
        return ''
    title_el = entry.find('atom:title', _ATOM_NS)
    return _strip_arxiv_text(title_el.text if title_el is not None else '')


def fetch_arxiv_titles_batch(arxiv_ids):
    """Resolve at most 20 titles with exactly one Atom API request."""
    requested = []
    seen = set()
    for index, value in enumerate(arxiv_ids or ()):
        if index >= PAPER_TITLE_BATCH_MAX_IDS:
            raise ValueError(
                'arXiv title batch accepts at most '
                f'{PAPER_TITLE_BATCH_MAX_IDS} ids')
        normalized = normalize_arxiv_id(value)
        if not normalized or normalized in seen:
            continue
        seen.add(normalized)
        requested.append(normalized)
    if not requested:
        return {}

    id_list = quote(','.join(requested))
    url = (
        f'{_ARXIV_API_URL}?id_list={id_list}'
        f'&start=0&max_results={len(requested)}'
    )
    response = http_get(
        url, timeout=15,
        headers={'User-Agent': 'Mozilla/5.0 (compatible; TofuBot/1.0)'})
    response.raise_for_status()
    root = ET.fromstring(response.content)
    titles = {}
    requested_set = set(requested)
    for entry in root.findall('atom:entry', _ATOM_NS):
        id_element = entry.find('atom:id', _ATOM_NS)
        title_element = entry.find('atom:title', _ATOM_NS)
        normalized = normalize_arxiv_id(
            id_element.text if id_element is not None else '')
        if not normalized or normalized not in requested_set:
            continue
        title = _strip_arxiv_text(
            title_element.text if title_element is not None else '')
        if title:
            titles.setdefault(normalized, title)
    return titles


def _fetch_title_via_abs_page(arxiv_id):
    """Scrape the title from the arXiv abs HTML page (API fallback)."""
    url = f'https://arxiv.org/abs/{quote(arxiv_id)}'
    resp = http_get(url, timeout=15,
                    headers={'User-Agent': 'Mozilla/5.0 (compatible; TofuBot/1.0)'})
    resp.raise_for_status()
    return _rust_call('extract_title_from_abs_html', {'body': resp.text or ''})


def fetch_arxiv_title(arxiv_id):
    """Fetch a single paper's title from arXiv by ID — robust, multi-source."""
    arxiv_id = (arxiv_id or '').strip()
    if not arxiv_id:
        return ''

    for attempt in range(1, _ARXIV_TITLE_RETRIES + 1):
        try:
            title = _fetch_title_via_api(arxiv_id)
            if title:
                if attempt > 1:
                    logger.info('[Paper:arXiv:Title] API recovered title for %s on attempt %d',
                                arxiv_id, attempt)
                return title
            logger.warning('[Paper:arXiv:Title] API returned no title for %s (attempt %d/%d)',
                           arxiv_id, attempt, _ARXIV_TITLE_RETRIES)
        except Exception as e:
            logger.warning('[Paper:arXiv:Title] API lookup failed for %s (attempt %d/%d): %s',
                           arxiv_id, attempt, _ARXIV_TITLE_RETRIES, e)
        if attempt < _ARXIV_TITLE_RETRIES:
            time.sleep(_ARXIV_TITLE_RETRY_SLEEP)

    try:
        title = _fetch_title_via_abs_page(arxiv_id)
        if title:
            logger.info('[Paper:arXiv:Title] Recovered title for %s via abs-page fallback', arxiv_id)
            return title
        logger.warning('[Paper:arXiv:Title] abs-page fallback found no title for %s', arxiv_id)
    except Exception as e:
        logger.warning('[Paper:arXiv:Title] abs-page fallback failed for %s: %s', arxiv_id, e)

    logger.error('[Paper:arXiv:Title] All title sources exhausted for %s — '
                 'caller will fall back to bare arXiv:<id>', arxiv_id)
    return ''


def search_arxiv_explained(query, max_results=10):
    """Search arXiv by free-text query, returning ``(results, error)``."""
    from lib.search.search_runtime import ensure_search_runtime
    ensure_search_runtime()
    from tofu_search.search.vertical import arxiv as ts_arxiv

    query = (query or '').strip()
    if not query:
        return [], ''

    _rust_call('validate_arxiv_free_text_query', {'query': query})

    max_results = max(1, min(int(max_results or 10), 25))
    fetch_n = min(max_results * 2 + 5, 50)

    res = None
    for attempt in range(1, _ARXIV_SEARCH_RETRIES + 1):
        res = ts_arxiv.search_by_query(query, max_results=fetch_n)
        if res.get('outcome') != 'request_failed':
            if attempt > 1:
                logger.info('[Paper:arXiv:Search] recovered for %.80s on attempt %d',
                            query, attempt)
            break
        if attempt < _ARXIV_SEARCH_RETRIES:
            sleep_s = _ARXIV_SEARCH_RETRY_SLEEP * attempt
            logger.warning('[Paper:arXiv:Search] transient failure for %.80s '
                           '(attempt %d/%d): %s — retrying in %.1fs',
                           query, attempt, _ARXIV_SEARCH_RETRIES,
                           res.get('error'), sleep_s)
            time.sleep(sleep_s)
            continue
        logger.warning('[Paper:arXiv:Search] Query failed for %.120s: %s',
                       query, res.get('error'))
        return [], (res.get('error') or 'arXiv request failed')

    if not res or not res.get('ok'):
        return [], ((res or {}).get('error')
                    or 'query contained no usable search terms')
    if res.get('outcome') == 'no_matches':
        logger.info('[Paper:arXiv:Search] 0 results for %.120s (query ran clean)',
                    query)
        return [], ''

    results = _rerank_by_title(query, res['papers'])[:max_results]
    logger.info('[Paper:arXiv:Search] %d results for %.120s', len(results), query)
    return results, ''


def search_arxiv(query, max_results=10):
    """Search arXiv by free-text query. Thin adapter over ``tofu_search``."""
    results, _error = search_arxiv_explained(query, max_results)
    return results

"""lib/paper/citations.py — PID-anchored citation stack (Rust pure core + thin HTTP/file edges)."""
from __future__ import annotations

import os
import re
import time
from contextvars import ContextVar
from functools import lru_cache
from urllib.parse import quote

from lib.http_transport.client import http_get
from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call
from lib.paper.builds.errors import BuildError

logger = get_logger(__name__)

_OPENALEX_API = 'https://api.openalex.org'
_CROSSREF_API = 'https://api.crossref.org'
_DOI_ORG = 'https://doi.org'
_ARXIV_API = 'https://export.arxiv.org/api/query'
_MAILTO = 'tofu@localhost'
_HTTP_TIMEOUT_SECONDS = 20.0
_MAX_SEARCH_LIMIT = 25
_MAX_QUERY_CHARS = 300
_MAX_AUTHORS = 8

VERIFY_MAX_ENTRIES = 8
VERIFY_BUDGET_SECONDS = 25.0
_VERIFY_POLITE_DELAY_SECONDS = 0.15
_verification_deadline: ContextVar[float | None] = ContextVar('citation_verification_deadline', default=None)
_SIMILARITY_THRESHOLD = 0.85
_YEAR_TOLERANCE = 1

MAX_BIB_ENTRIES = 4096
MAX_BIB_BYTES = 4 * 1024 * 1024
_MAX_SOURCE_FILES = 512
_MAX_SOURCE_BYTES = 8 * 1024 * 1024
_MAX_WALK_DEPTH = 5
_MAX_TEX_BYTES = 2 * 1024 * 1024
_MAX_ANCHOR_CHARS = 300
_MIN_ANCHOR_CHARS = 4

_STRIP_COMMENTS = re.compile(r'(?<!\\)%[^\n]*')
_CITE = re.compile(
    r'\\(?:cite|citep|citet|citealt|citealp|citeauthor|citeyear|citeyearpar'
    r'|parencite|textcite|autocite|footcite|smartcite|supercite|nocite)'
    r'\s*(?:\[[^\]]{0,200}\])*\s*\{([^}]{1,2000})\}')

__all__ = [
    'search_works', 'fetch_bibtex', 'collect_entries', 'verify_entries',
    'append_bib_entries', 'insert_cite', 'default_bib_path',
    'bibliography_status', 'audit_document', 'rewrite_bibtex_key',
    'validate_key', 'propose_key',
]


# ── Pure-domain helpers (single-path Rust) ───────────────────────────

def _ascii(text: str) -> str:
    return _rust_call('ascii_fold', {'text': str(text or '')})


def _normalize_title(text: str) -> str:
    return _rust_call('normalize_title', {'text': str(text or '')})


def _title_similarity(a: str, b: str) -> float:
    return float(_rust_call('title_similarity', {'a': str(a or ''), 'b': str(b or '')}))


def _surname(display_name: str) -> str:
    return _rust_call('surname', {'display_name': str(display_name or '')})


def validate_key(key: str) -> str:
    """Return the key or raise BuildError('invalid_key')."""
    return _rust_call('validate_bib_key', {'key': str(key or '')})


def propose_key(work: dict) -> str:
    """firstauthorSurnameYear + first significant title word, ascii-only."""
    return _rust_call('propose_bib_key', {'work': work if isinstance(work, dict) else {}})


def rewrite_bibtex_key(bibtex: str, new_key: str) -> str:
    """Swap the entry-head key, keeping the rest of the entry byte-identical."""
    return _rust_call('rewrite_bibtex_key', {'bibtex': str(bibtex or ''), 'new_key': str(new_key or '')})


def _bibtex_key_of(bibtex: str) -> str:
    return _rust_call('bibtex_key_of', {'bibtex': str(bibtex or '')})


def _normalize_work(work: dict) -> dict:
    return _rust_call('normalize_work', {'work': work if isinstance(work, dict) else {}}, sanitize=True)


def _identifier_kind(identifier: str) -> tuple[str, str]:
    res = _rust_call('identifier_kind', {'identifier': str(identifier or '')})
    return res['kind'], res['value']


def _escape_field(value: str) -> str:
    return _rust_call('escape_bibtex_field', {'value': str(value or '')})


def _synthesize_bibtex(work: dict, raw_type: str = '') -> tuple[str, str]:
    res = _rust_call('synthesize_bibtex', {'work': work if isinstance(work, dict) else {}, 'raw_type': str(raw_type or '')})
    return res['bibtex'], res['key']


def collect_entries(bib_text: str, *, source_file: str = '') -> list[dict]:
    """Per-entry dicts {key, entry_type, line, doi, title, author, authors, year}."""
    return _rust_call('collect_bib_entries', {'bib_text': bib_text or '', 'source_file': str(source_file or '')})


def _classify(entry: dict, work: dict | None, similarity: float) -> dict:
    return _rust_call(
        'classify_citation',
        {'entry': entry if isinstance(entry, dict) else {}, 'work': work, 'similarity': float(similarity)},
        sanitize=True,
    )


def _crossref_item_to_work(item: dict) -> dict:
    return _rust_call('crossref_item_to_work', {'item': item if isinstance(item, dict) else {}}, sanitize=True)


def _bibliography_status_from_sources(sources, bib_rel: str) -> dict:
    pairs = [[str(rel), str(text)] for rel, text in sources]
    return _rust_call('bibliography_status_from_sources', {'sources': pairs, 'bib_rel': str(bib_rel or '')})


# ── HTTP boundary (the only network path) ────────────────────────────

def _get(url: str, *, params: dict | None = None, headers: dict | None = None,
         allow_404: bool = False):
    timeout = _HTTP_TIMEOUT_SECONDS
    deadline = _verification_deadline.get()
    if deadline is not None:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise BuildError('citation_deadline', 'Citation verification deadline exhausted')
        timeout = min(timeout, remaining)
    try:
        resp = http_get(url, params=params, headers=headers, timeout=timeout)
    except Exception as exc:
        raise BuildError(
            'citation_backend',
            'Literature backend unreachable (%s): %s'
            % (url.split('/')[2], exc.__class__.__name__)) from exc
    if resp.status_code == 404 and allow_404:
        return None
    if resp.status_code != 200:
        raise BuildError(
            'citation_backend',
            'Literature backend %s returned HTTP %d'
            % (url.split('/')[2], resp.status_code))
    return resp


def _get_json(url: str, *, params: dict | None = None,
              allow_404: bool = False) -> dict | None:
    resp = _get(url, params=params, allow_404=allow_404)
    if resp is None:
        return None
    try:
        data = resp.json()
    except ValueError as exc:
        raise BuildError('citation_backend', 'Literature backend returned non-JSON payload') from exc
    if not isinstance(data, dict):
        raise BuildError('citation_backend', 'Literature backend returned a non-object JSON payload')
    return data


@lru_cache(maxsize=256)
def _cached_openalex_work(path: str) -> dict | None:
    return _fetch_openalex_work(path)


def _fetch_openalex_work(path: str) -> dict | None:
    return _get_json('%s/works/%s' % (_OPENALEX_API, path),
                     params={'mailto': _MAILTO}, allow_404=True)


def _openalex_work_by_doi(doi: str) -> dict | None:
    fetch = _fetch_openalex_work if _verification_deadline.get() is not None else _cached_openalex_work
    return fetch('doi:%s' % quote(doi.lower(), safe=''))


def _openalex_work_by_id(openalex_id: str) -> dict | None:
    fetch = _fetch_openalex_work if _verification_deadline.get() is not None else _cached_openalex_work
    return fetch(quote(openalex_id, safe=''))


def search_works(query: str, *, limit: int = 8) -> list[dict]:
    """Search OpenAlex (250M works); returns normalized candidate dicts."""
    query = str(query or '').strip()[:_MAX_QUERY_CHARS]
    if not query:
        raise BuildError('citation_query', 'Search query is empty')
    try:
        limit = max(1, min(int(limit), _MAX_SEARCH_LIMIT))
    except (TypeError, ValueError):
        limit = 8
    data = _get_json('%s/works' % _OPENALEX_API, params={
        'search': query, 'per-page': limit, 'mailto': _MAILTO})
    results = (data or {}).get('results') or []
    return [_normalize_work(raw) for raw in results[:limit] if isinstance(raw, dict)]


def _crossref_bibtex(doi: str) -> str | None:
    resp = _get('%s/works/%s/transform/application/x-bibtex'
                % (_CROSSREF_API, quote(doi, safe='')),
                allow_404=True)
    if resp is None:
        return None
    text = (resp.text or '').strip()
    return text if _bibtex_key_of(text) else None


def _doi_org_bibtex(doi: str) -> str | None:
    resp = _get('%s/%s' % (_DOI_ORG, quote(doi, safe='')),
                headers={'Accept': 'application/x-bibtex'}, allow_404=True)
    if resp is None:
        return None
    text = (resp.text or '').strip()
    return text if _bibtex_key_of(text) else None


def fetch_bibtex(work_or_doi) -> tuple[str, str]:
    """Resolve one PID to (bibtex_text, cite_key)."""
    record = None
    raw_type = ''
    if isinstance(work_or_doi, dict):
        record = dict(work_or_doi)
        doi = str(record.get('doi') or '').strip()
        if not doi and record.get('openalex_id'):
            raw = _openalex_work_by_id(str(record['openalex_id']))
            if raw:
                raw_type = str(raw.get('type') or '')
                record = _normalize_work(raw)
                doi = record.get('doi') or ''
        if not doi:
            return _synthesize_bibtex(record, raw_type)
    else:
        kind, value = _identifier_kind(work_or_doi)
        if kind == 'openalex':
            raw = _openalex_work_by_id(value)
            if raw is None:
                raise BuildError('citation_not_found', 'OpenAlex has no work %s' % value)
            raw_type = str(raw.get('type') or '')
            record = _normalize_work(raw)
            doi = record.get('doi') or ''
        else:
            doi = value
    if doi:
        backend_error = None
        for fetcher in (_crossref_bibtex, _doi_org_bibtex):
            try:
                text = fetcher(doi)
            except BuildError as exc:
                backend_error = exc
                continue
            if text:
                return text, _bibtex_key_of(text)
        if record is None:
            raw = _openalex_work_by_doi(doi)
            if raw is not None:
                raw_type = str(raw.get('type') or '')
                record = _normalize_work(raw)
        if record is None:
            if backend_error is not None:
                raise backend_error
            raise BuildError('citation_not_found', 'No BibTeX source knows DOI %s' % doi[:160])
        return _synthesize_bibtex(record, raw_type)
    raise BuildError('citation_not_found', 'Work has no DOI and no usable OpenAlex record')


def _verify_via_crossref(entry: dict) -> tuple[bool, dict | None]:
    doi = str(entry.get('doi') or '').strip()
    title = str(entry.get('title') or '').strip()
    if doi:
        data = _get_json('%s/works/%s' % (_CROSSREF_API, quote(doi, safe='')),
                         params={'mailto': _MAILTO}, allow_404=True)
        if data is None:
            return True, None
        item = data.get('message')
        if not isinstance(item, dict):
            raise BuildError('citation_backend', 'Crossref returned malformed work payload')
        work = _crossref_item_to_work(item)
        sim = _title_similarity(title, work['display_name']) if title else 1.0
        return True, _classify(entry, work, sim)
    if not title:
        return False, None
    data = _get_json('%s/works' % _CROSSREF_API, params={
        'query.title': title[:_MAX_QUERY_CHARS], 'rows': 5, 'mailto': _MAILTO})
    message = (data or {}).get('message')
    if not isinstance(message, dict) or not isinstance(message.get('items'), list):
        raise BuildError('citation_backend', 'Crossref returned malformed search payload')
    best, best_sim = None, 0.0
    for item in message['items'][:5]:
        if not isinstance(item, dict):
            continue
        work = _crossref_item_to_work(item)
        sim = _title_similarity(title, work['display_name'])
        if sim > best_sim:
            best, best_sim = work, sim
    if best is None or best_sim < _SIMILARITY_THRESHOLD:
        return True, None
    return True, _classify(entry, best, best_sim)


def _verify_via_arxiv(entry: dict) -> tuple[bool, dict | None]:
    import xml.etree.ElementTree as ET
    title = str(entry.get('title') or '').strip()
    if not title:
        return False, None
    clean_q = re.sub(r'[^A-Za-z0-9\s]+', ' ', _ascii(title)).strip()
    if not clean_q:
        return False, None
    resp = _get(_ARXIV_API, params={'search_query': f'ti:"{clean_q[:200]}"', 'max_results': 5})
    if resp is None or not (resp.text or '').strip():
        raise BuildError('citation_backend', 'arXiv returned empty payload')
    ns = {'atom': 'http://www.w3.org/2005/Atom'}
    try:
        root = ET.fromstring(resp.text)
    except ET.ParseError as exc:
        raise BuildError('citation_backend', 'arXiv returned malformed XML') from exc
    if not str(root.tag).endswith('feed'):
        raise BuildError('citation_backend', 'arXiv returned non-feed XML')
    best, best_sim = None, 0.0
    for node in root.findall('atom:entry', ns)[:5]:
        t = ' '.join((node.findtext('atom:title', '', ns) or '').split())
        sim = _title_similarity(title, t)
        if sim > best_sim:
            pub = (node.findtext('atom:published', '', ns) or '')[:4]
            upd = (node.findtext('atom:updated', '', ns) or '')[:4]
            year_val: int | str = int(pub) if pub.isdigit() else ''
            entry_year = str(entry.get('year') or '')[:4]
            if (entry_year.isdigit() and pub.isdigit() and upd.isdigit()
                    and abs(int(entry_year) - int(pub)) > _YEAR_TOLERANCE
                    and abs(int(entry_year) - int(upd)) <= _YEAR_TOLERANCE):
                year_val = int(upd)
            authors = [
                {'author': {'display_name': ' '.join((a.findtext('atom:name', '', ns) or '').split())}}
                for a in node.findall('atom:author', ns)[:_MAX_AUTHORS]
            ]
            aid = (node.findtext('atom:id', '', ns) or '').rsplit('/abs/', 1)[-1]
            aid_clean = re.sub(r'v\d+$', '', aid)
            best = {
                'id': '',
                'doi': f'https://doi.org/10.48550/arXiv.{aid_clean}' if aid_clean else '',
                'display_name': t,
                'authorships': authors,
                'publication_year': year_val,
                'primary_location': {'source': {'display_name': 'arXiv'}},
                'is_retracted': False,
            }
            best_sim = sim
    if best is None or best_sim < _SIMILARITY_THRESHOLD:
        return True, None
    return True, _classify(entry, best, best_sim)


def _verify_one(entry: dict) -> dict:
    doi = str(entry.get('doi') or '').strip()
    title = str(entry.get('title') or '').strip()
    if not doi and not title:
        return {'key': entry.get('key') or '', 'status': 'skipped',
                'evidence': {'matched_title': '', 'matched_year': '',
                             'matched_venue': '', 'doi': '', 'openalex_id': '',
                             'similarity': 0.0},
                'note': 'entry has neither DOI nor title'}
    try:
        if doi:
            work = _openalex_work_by_doi(doi.lower())
            similarity = _title_similarity(title, str(work.get('display_name') or '')) if (work and title) else 0.0
            return _classify(entry, work, similarity)
        data = _get_json('%s/works' % _OPENALEX_API, params={
            'search': title[:_MAX_QUERY_CHARS], 'per-page': 5, 'mailto': _MAILTO})
        best, best_similarity = None, 0.0
        for raw in ((data or {}).get('results') or [])[:5]:
            if not isinstance(raw, dict):
                continue
            similarity = _title_similarity(title, str(raw.get('display_name') or ''))
            if similarity > best_similarity:
                best, best_similarity = raw, similarity
        if best is None or best_similarity < _SIMILARITY_THRESHOLD:
            return _classify(entry, None, best_similarity)
        return _classify(entry, best, best_similarity)
    except BuildError as openalex_err:
        if openalex_err.code != 'citation_backend':
            raise
        any_answered = False
        mismatch_row = None
        for fallback in (_verify_via_crossref, _verify_via_arxiv):
            try:
                answered, row = fallback(entry)
            except BuildError:
                continue
            if answered:
                any_answered = True
            if row is None:
                continue
            if row.get('status') in ('verified', 'retracted'):
                return row
            if row.get('status') == 'mismatch' and mismatch_row is None:
                mismatch_row = row
        if mismatch_row is not None:
            return mismatch_row
        if any_answered:
            return _classify(entry, None, 0.0)
        raise openalex_err


def verify_entries(entries: list[dict], *,
                   max_entries: int = VERIFY_MAX_ENTRIES,
                   budget_seconds: float = VERIFY_BUDGET_SECONDS) -> list[dict]:
    """Resolve each parsed entry against OpenAlex; never raises."""
    rows: list[dict] = []
    deadline = time.monotonic() + max(1.0, float(budget_seconds))
    for index, entry in enumerate(list(entries or [])):
        key = str((entry or {}).get('key') or '')
        if index >= max_entries:
            rows.append({'key': key, 'status': 'skipped', 'evidence': {},
                         'reason': 'entry_limit',
                         'note': 'beyond the %d-entry verification budget' % max_entries})
            continue
        if time.monotonic() >= deadline:
            rows.append({'key': key, 'status': 'skipped', 'evidence': {},
                         'reason': 'deadline',
                         'note': 'verification time budget exhausted'})
            continue
        token = _verification_deadline.set(deadline)
        try:
            rows.append(_verify_one(entry or {}))
        except Exception as exc:
            logger.info('[citations] verify skipped for %s: %s', key, exc)
            rows.append({'key': key, 'status': 'skipped', 'evidence': {},
                         'reason': 'backend_unavailable',
                         'note': 'backend unavailable: %s' % exc.__class__.__name__})
        finally:
            _verification_deadline.reset(token)
        if index + 1 < min(len(entries), max_entries):
            time.sleep(min(_VERIFY_POLITE_DELAY_SECONDS, max(0.0, deadline - time.monotonic())))
    return rows


# ── Bounded source walking / reading & journaled mutations ───────────

def _safe_join(base: str, rel_path: str) -> str:
    rel = str(rel_path or '').replace('\\', '/').lstrip('/')
    if not rel or rel.startswith('../') or '/../' in rel or rel == '..':
        raise BuildError('source_path', 'Path %r escapes the document root' % rel_path[:160])
    target = os.path.realpath(os.path.join(base, rel))
    root = os.path.realpath(base)
    if target != root and not target.startswith(root + os.sep):
        raise BuildError('source_path', 'Path %r escapes the document root' % rel_path[:160])
    return target


def _read_source_bytes(base: str, rel_path: str, cap: int) -> bytes:
    target = _safe_join(base, rel_path)
    with open(target, 'rb') as handle:
        data = handle.read(cap + 1)
    if len(data) > cap:
        raise BuildError('source_limit', '%s exceeds the %d-byte read budget' % (rel_path, cap))
    return data


def _read_text(base: str, rel_path: str, cap: int) -> str:
    return _read_source_bytes(base, rel_path, cap).decode('utf-8', errors='replace')


def _walk_sources(base: str, suffixes: tuple[str, ...], *, require_complete: bool = False) -> list[str]:
    root = os.path.realpath(base)
    found: list[str] = []
    try:
        def walk_error(error):
            if require_complete:
                raise error

        for current, dirs, files in os.walk(root, onerror=walk_error):
            rel_dir = os.path.relpath(current, root)
            depth = 0 if rel_dir == '.' else rel_dir.count(os.sep) + 1
            candidates = sorted(
                d for d in dirs
                if not d.startswith('.')
                and d not in ('node_modules', '__pycache__', 'venv', '.venv'))
            if require_complete and candidates:
                if depth >= _MAX_WALK_DEPTH:
                    raise BuildError('source_limit', 'Citation source walk exceeds the depth budget')
                if any(os.path.islink(os.path.join(current, d)) for d in candidates):
                    raise BuildError('source_path', 'Citation source walk cannot certify symlinked directories')
            dirs[:] = candidates if depth < _MAX_WALK_DEPTH else []
            for name in sorted(files):
                if name.lower().endswith(suffixes):
                    rel = name if rel_dir == '.' else '%s/%s' % (
                        rel_dir.replace(os.sep, '/'), name)
                    found.append(rel)
                    if require_complete and len(found) > _MAX_SOURCE_FILES:
                        raise BuildError('source_limit', 'Citation source walk exceeds the file budget')
                    if not require_complete and len(found) >= _MAX_SOURCE_FILES:
                        return found
    except OSError as exc:
        raise BuildError('source_path', 'Cannot walk document root: %s' % exc)
    return found


def append_bib_entries(base: str, rel_bib: str, entries: list[tuple[str, str]],
                       *, conv_id=None, task_id=None) -> dict:
    """Append deduplicated entries to a .bib under the document root."""
    from lib.project_mod.write_tools import tool_write_file
    rel = str(rel_bib or '').replace('\\', '/').lstrip('/')
    if not rel.lower().endswith('.bib'):
        raise BuildError('source_path', 'Bibliography target %r is not a .bib file' % rel[:160])
    target = _safe_join(base, rel)
    existed = os.path.isfile(target)
    existing_text = _read_text(base, rel, MAX_BIB_BYTES) if existed else ''
    plan = _rust_call('plan_append_bib_entries', {
        'existing_text': existing_text,
        'entries': [[str(b or ''), str(k or '')] for b, k in list(entries or [])],
        'max_entries': MAX_BIB_ENTRIES,
        'max_bytes': MAX_BIB_BYTES,
    })
    added = list(plan['added'])
    skipped = list(plan['skipped'])
    if not added:
        return {'ok': True, 'path': rel, 'added': [], 'skipped': skipped, 'created': False}
    result = tool_write_file(
        base, rel, plan['addition'], append=True, conv_id=conv_id, task_id=task_id,
        description='Append %d verified BibTeX entr%s'
        % (len(added), 'y' if len(added) == 1 else 'ies'))
    if not result.get('ok'):
        raise BuildError('write_failed', 'Journal write to %s failed: %s'
                         % (rel, str(result.get('error'))[:300]))
    return {'ok': True, 'path': rel, 'added': added, 'skipped': skipped, 'created': not existed}


def insert_cite(base: str, tex_path: str, anchor: str, key: str,
                *, position: str = 'after', conv_id=None, task_id=None) -> dict:
    """Insert ``\\cite{key}`` next to a unique anchor in a .tex file."""
    from lib.project_mod.write_tools import tool_apply_diff
    validate_key(key)
    rel = str(tex_path or '').replace('\\', '/').lstrip('/')
    if not rel.lower().endswith(('.tex', '.ltx')):
        raise BuildError('source_path', 'Citation target %r is not a .tex file' % rel[:160])
    anchor = str(anchor or '')
    if not (_MIN_ANCHOR_CHARS <= len(anchor) <= _MAX_ANCHOR_CHARS):
        raise BuildError('anchor_not_found', 'Anchor must be %d-%d characters'
                         % (_MIN_ANCHOR_CHARS, _MAX_ANCHOR_CHARS))
    text = _read_text(base, rel, _MAX_TEX_BYTES)
    plan = _rust_call('plan_insert_cite', {
        'tex_text': text,
        'rel_path': rel,
        'anchor': anchor,
        'key': key,
        'position': str(position or 'after'),
    })
    if plan.get('already_cited'):
        return {'ok': True, 'path': rel, 'key': key, 'inserted': False,
                'reason': 'already cited at the anchor'}
    result = tool_apply_diff(
        base, rel, anchor, plan['replace'], conv_id=conv_id, task_id=task_id,
        description='Insert \\cite{%s} after anchor' % key)
    if not result.get('ok'):
        raise BuildError('write_failed', 'Journal edit to %s failed: %s'
                         % (rel, str(result.get('error'))[:300]))
    return {'ok': True, 'path': rel, 'key': key, 'inserted': True}


def default_bib_path(base: str, main_file: str = '') -> str:
    """First existing .bib (preferring the main file's directory), else refs.bib."""
    bibs = _walk_sources(base, ('.bib',))
    main_dir = ''
    if main_file and '/' in main_file:
        main_dir = main_file.rsplit('/', 1)[0] + '/'
    for rel in bibs:
        if main_dir and rel.startswith(main_dir):
            return rel
    if bibs:
        return bibs[0]
    return (main_dir or '') + 'refs.bib'


def bibliography_status(base: str, bib_rel: str) -> dict:
    """Whether a bounded set of TeX sources wires this bibliography in."""
    def sources():
        for tex_rel in _walk_sources(base, ('.tex', '.ltx'))[:64]:
            try:
                yield tex_rel, _read_text(base, tex_rel, _MAX_TEX_BYTES)
            except (BuildError, OSError):
                continue
    return _bibliography_status_from_sources(sources(), bib_rel)


def audit_document(base: str, *, main_file: str = '',
                   max_entries: int = VERIFY_MAX_ENTRIES, cursor: str = '') -> dict:
    """Local citation checks and a source-bound, resumable verification page."""
    from .citation_audit_pages import audit_document as audit_page
    return audit_page(base, main_file=main_file, max_entries=max_entries, cursor=cursor)

"""Versioned registry of official venue templates (Rust-backed pure domain logic)."""
from __future__ import annotations

import base64
import functools
import hashlib
import io
import json
from pathlib import Path
import re
import time
import zipfile

from lib.research import _rust_bridge as _rb

__all__ = ['SCHEMA', 'CATALOGUE_PATH', 'TemplateRefused', 'TemplateUnverifiable',
           'load_catalogue', 'validate_catalogue', 'editions', 'edition', 'resolve',
           'fetch_pinned_kit', 'check_freshness', 'known_style_hashes',
           'STAGES', 'STATUSES', 'strip_root', 'verify_pinned_archive',
           'page_text', 'normalise', 'rule_quotes', 'http_download', 'pin_archive']

SCHEMA = 'tofu.venue-templates/1'
CATALOGUE_PATH = Path(__file__).with_name('venue_templates.json')
STAGES = ('submission', 'rebuttal', 'camera_ready')
STATUSES = ('pinned', 'not_released', 'superseded', 'unpinned', 'unverified')

_ARCHIVE_MAX_BYTES = 64 * 1024 * 1024
_FETCH_DEADLINE_S = 120


class TemplateRefused(ValueError):
    """No pinned official template for the requested edition; the message
    says why and what to do."""


class TemplateUnverifiable(TemplateRefused):
    """Source identity cannot be established; never a current/released verdict."""


@functools.lru_cache(maxsize=4)
def _load(path: str, mtime_ns: int) -> dict:
    return json.loads(Path(path).read_text(encoding='utf-8'))


def load_catalogue(path: str | Path | None = None) -> dict:
    path = Path(path or CATALOGUE_PATH)
    return _load(str(path), path.stat().st_mtime_ns)


def validate_catalogue(catalogue: dict) -> list[str]:
    """Every defect that would let a paper build on an unproven template."""
    return _rb.call('longform_validate_catalogue', {'catalogue': catalogue}, sanitize=True)


def editions(venue: str | None = None, catalogue: dict | None = None) -> list[dict]:
    cat = catalogue if catalogue is not None else load_catalogue()
    return _rb.call('longform_editions', {'venue': venue, 'catalogue': cat}, sanitize=True)


def edition(edition_id: str, catalogue: dict | None = None) -> dict:
    cat = catalogue if catalogue is not None else load_catalogue()
    return _rb.call('longform_edition', {'edition_id': edition_id, 'catalogue': cat}, sanitize=True)


def known_style_hashes(catalogue: dict | None = None) -> dict[str, list[str]]:
    """sha256 -> ids of the editions whose official kit ships that file."""
    cat = catalogue if catalogue is not None else load_catalogue()
    return _rb.call('longform_known_style_hashes', {'catalogue': cat}, sanitize=True)


def resolve(venue: str, year: int | str | None = None, *, track: str | None = None,
            paper_type: str | None = None, stage: str = 'submission',
            draft_on: str | None = None, catalogue: dict | None = None) -> dict:
    """The pinned edition and terms for one paper, or ``TemplateRefused``."""
    cat = catalogue if catalogue is not None else load_catalogue()
    return _rb.call(
        'longform_resolve_edition',
        {
            'venue': venue,
            'year': year,
            'track': track,
            'paper_type': paper_type,
            'stage': stage,
            'draft_on': draft_on,
            'catalogue': cat,
        },
        sanitize=True,
    )


def _terms(ed: dict, *, paper_type, track, stage) -> dict:
    res = _rb.call(
        'longform_resolve_edition',
        {
            'venue': ed['venue'],
            'year': ed.get('year'),
            'track': track,
            'paper_type': paper_type,
            'stage': stage,
            'draft_on': None,
            'catalogue': {'schema': SCHEMA, 'editions': [{**ed, 'status': 'pinned'}]},
        },
        sanitize=True,
    )
    return {
        'paper_type': res['paper_type'],
        'track': res['track'],
        'stage': res['stage'],
        'page_limit': res['page_limit'],
    }


def http_download(url: str) -> tuple[bytes, str]:
    """GET ``url`` through the shared network authority; (body, final URL)."""
    from lib.http_transport.client import http_get
    with http_get(url, timeout=_FETCH_DEADLINE_S, stream=True) as response:
        if response.status_code != 200:
            raise RuntimeError(f'{url}: HTTP {response.status_code}')
        body = bytearray()
        for chunk in response.iter_content(chunk_size=65536):
            if len(body) + len(chunk) > _ARCHIVE_MAX_BYTES:
                raise ValueError(f'{url}: response larger than {_ARCHIVE_MAX_BYTES} bytes')
            body.extend(chunk)
        return bytes(body), str(getattr(response, 'url', '') or url)


def strip_root(names: list[str]) -> list[str]:
    """Drop a top-level folder shared by every entry."""
    return _rb.call('longform_strip_root', {'names': list(names)})


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _verify_destination(ed: dict, requested: str, final: str) -> None:
    _rb.call(
        'longform_verify_destination',
        {'ed': ed, 'requested': requested, 'final_url': final},
        sanitize=True,
    )


def verify_pinned_archive(ed: dict, data: bytes, final_url: str) -> dict:
    """Single archive/member verifier shared by intake and freshness."""
    res = _rb.call(
        'longform_verify_pinned_archive',
        {
            'ed': ed,
            'data_b64': base64.b64encode(data).decode('ascii'),
            'final_url': final_url,
        },
        sanitize=True,
    )
    members = {k: base64.b64decode(v) for k, v in (res.get('members_b64') or {}).items()}
    return {'members': members, 'digest': res['digest'], 'note': res['note']}


def fetch_pinned_kit(ed: dict, destination: str | Path, *, download=http_download) -> dict:
    """Verify the whole pin before extracting; uses the freshness verifier too."""
    archive_pin = ed['archive']
    data, url = download(archive_pin['url'])
    verified = verify_pinned_archive(ed, data, url)
    digest, note = verified['digest'], verified['note']
    kit_dir = str(ed.get('kit_dir') or '')
    destination = Path(destination)
    sample_dir = destination / '_official_sample'
    destination.mkdir(parents=True, exist_ok=True)
    for leaf, content in verified['members'].items():
        if leaf in ed['files']:
            target = destination / leaf
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(content)
        target = sample_dir / leaf
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
    return {
        'venue': ed['venue'], 'edition': ed['id'], 'conference': ed['conference'],
        'family': ed.get('family') or ed['venue'], 'year': ed.get('year'),
        'landing_page': ed['archive_source']['source']['url'], 'source_url': archive_pin['url'],
        'final_url': url, 'upstream_commit': archive_pin.get('upstream_commit') or '',
        'archive_sha256': digest, 'pinned_archive_sha256': archive_pin['sha256'],
        'pinned_on': archive_pin['retrieved'], 'verification_note': note,
        'kit': kit_dir or '(archive root)', 'files': dict(ed['files']),
        'fetched_at': time.time(), 'engine': ed.get('engine') or 'pdflatex',
        'page_limit_source': f'{ed["page_limits_rule"]["source"]["url"]} '
                             f'("{ed["page_limits_rule"]["source"]["quote"]}")',
        'anonymity': ed['anonymity']['rule'],
        'unlimited_sections': list((ed.get('exempt_sections') or {}).get('headings') or ()),
        'required_sections': [row['heading'] for row in ed.get('required_sections') or []],
        'forbidden_packages': list(ed.get('forbidden_packages') or ()),
        'sample': ed.get('sample') or '', 'sample_dir': str(sample_dir),
    }


def _safe_archive_names(archive: zipfile.ZipFile) -> list[str]:
    names = archive.namelist()
    for name in names:
        if (name.startswith('/') or chr(92) in name
                or '..' in name.split('/') or re.match(r'^[A-Za-z]:', name)):
            raise TemplateRefused(f'unsafe archive member {name!r}; no kit extracted')
    return names


def pin_archive(url: str, *, kit_dir: str = '', suffixes: tuple[str, ...] = ('.sty', '.cls', '.bst'),
                sample: str = '', engine: str = 'pdflatex', workdir: str | Path,
                download=http_download) -> dict:
    """Measure a new edition's pin: archive sha256, kit file hashes, and layout."""
    from lib.longform.documents.conformance import measure_layout
    from lib.longform.documents.render import pdf_text
    data, final = download(url)
    archive = zipfile.ZipFile(io.BytesIO(data))
    names = _safe_archive_names(archive)
    commit = archive.comment.decode('ascii', 'replace').strip()
    files, sample_dir = {}, Path(workdir) / 'sample'
    for name, rel in zip(names, strip_root(names)):
        if name.endswith('/') or not rel.startswith(kit_dir):
            continue
        leaf = rel[len(kit_dir):]
        content = archive.read(name)
        target = sample_dir / leaf
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
        if '/' not in leaf and leaf.endswith(suffixes):
            files[leaf] = _sha(content)
    out = {'archive': {'url': url, 'final_url': final, 'sha256': _sha(data),
                       'retrieved': time.strftime('%Y-%m-%d', time.gmtime()),
                       'upstream_commit': commit if re.fullmatch(r'[0-9a-f]{40}', commit)
                       else ''},
           'kit_dir': kit_dir, 'files': files, 'sample': sample}
    if sample:
        out['layout'] = measure_layout(sample_dir, sample, engine)
        pdf = sample_dir / (Path(sample).stem + '.pdf')
        text = pdf_text(pdf) if pdf.is_file() else ''
        out['sample_anonymous_lines'] = [' '.join(line.split()) for line in text.splitlines()
                                         if 'anonymous' in line.casefold()][:6]
    return out


def page_text(raw: bytes) -> str:
    """Visible text of an HTML page or Markdown file, whitespace-normalised."""
    return str(_rb.call(
        'longform_page_text',
        {'raw_b64': base64.b64encode(raw).decode('ascii')},
    ))


def normalise(text: str) -> str:
    return str(_rb.call('longform_normalise_text', {'text': text or ''}))


def rule_quotes(ed: dict) -> list[tuple[str, str, str]]:
    """(rule, official URL, verbatim quote) for every cited rule of an edition."""
    rows = _rb.call('longform_rule_quotes', {'ed': ed}, sanitize=True)
    return [(a, b, c) for a, b, c in rows]


def check_freshness(ed: dict, *, download=http_download) -> dict:
    """Re-fetch the edition's official pages and archive; report what changed."""
    report = {'edition': ed['id'], 'conference': ed['conference'], 'status': ed['status'],
              'checked_at': time.strftime('%Y-%m-%d', time.gmtime()),
              'archive': None, 'rules': [], 'newer': [], 'released': []}
    pages: dict[str, str | Exception] = {}
    finals: dict[str, str] = {}
    responses: dict[str, tuple[bytes, str]] = {}

    def get(url):
        if url not in responses:
            body, final = download(url)
            _verify_destination(ed, url, final)
            responses[url] = body, final
        return responses[url]

    def text_of(url):
        if url not in pages:
            base, _, member = url.partition('#')
            try:
                body, finals[url] = get(base)
                if member:
                    archive = zipfile.ZipFile(io.BytesIO(body))
                    names = dict(zip(strip_root(archive.namelist()), archive.namelist()))
                    body = archive.read(names[member])
                pages[url] = page_text(body)
            except (RuntimeError, ValueError, OSError, KeyError, zipfile.BadZipFile) as exc:
                pages[url] = exc
        return pages[url]

    if ed['status'] in ('not_released', 'unpinned', 'unverified'):
        for row in ed.get('not_released_evidence') or []:
            text = text_of(row['url'])
            if isinstance(text, Exception):
                report['released'].append({'url': row['url'], 'now': str(text),
                                           'error': str(text), 'changed': False})
                continue
            was_ok = str(row['result']).startswith('HTTP 200')
            gone = bool(row.get('quote')) and normalise(row['quote']) not in text
            report['released'].append({'url': row['url'], 'now': 'HTTP 200',
                                       'changed': (not was_ok) or gone})
    else:
        try:
            data, final = get(ed['archive']['url'])
            verified = verify_pinned_archive(ed, data, final)
            report['archive'] = {'url': ed['archive']['url'], 'pinned': ed['archive']['sha256'],
                                 'now': verified['digest'], 'changed': False,
                                 'note': verified['note']}
        except TemplateUnverifiable as exc:
            report['archive'] = {'url': ed['archive']['url'], 'error': str(exc)}
        except TemplateRefused as exc:
            report['archive'] = {'url': ed['archive']['url'], 'changed': True,
                                 'error': str(exc)}
        except (RuntimeError, ValueError, OSError, zipfile.BadZipFile) as exc:
            report['archive'] = {'url': ed['archive']['url'], 'error': str(exc)}
        for name, url, quote in rule_quotes(ed):
            text = text_of(url)
            if isinstance(text, Exception):
                report['rules'].append({'rule': name, 'url': url, 'error': str(text)})
            else:
                report['rules'].append({'rule': name, 'url': url, 'quote': quote,
                                        'present': normalise(quote) in text})
    head = ed.get('upstream_head')
    if head:
        try:
            body = get(head['url'])[0].decode('utf-8', 'replace')
            match = re.search(head.get('pattern') or r'"sha":\s*"([0-9a-f]{40})"', body)
            now = match.group(1) if match else ''
            report['upstream_head'] = {'url': head['url'], 'pinned': head['commit'],
                                       'now': now, 'changed': now != head['commit']}
        except (RuntimeError, ValueError, OSError) as exc:
            report['upstream_head'] = {'url': head['url'], 'error': str(exc)}
    for url in ed.get('newer_edition_probes') or []:
        text = text_of(url)
        moved = finals.get(url, url).rstrip('/') != url.rstrip('/')
        report['newer'].append({
            'url': url, 'answers': not isinstance(text, Exception) and not moved,
            'availability': ('unverified' if isinstance(text, Exception) or moved
                             else 'page_answers_requires_review'),
            'unverifiable': moved or (isinstance(text, Exception)
            and not re.search(r'HTTP (404|410)\b', str(text))),
            'result': str(text) if isinstance(text, Exception)
            else f'redirected to {finals[url]}' if moved else 'HTTP 200'})
    changed = (bool(report['archive'] and report['archive'].get('changed'))
               or any(row.get('present') is False for row in report['rules'])
               or any(row['answers'] for row in report['newer'])
               or any(row['changed'] for row in report['released'])
               or bool((report.get('upstream_head') or {}).get('changed')))
    unverifiable = (bool(report['archive'] and report['archive'].get('error'))
                    or bool((report.get('upstream_head') or {}).get('error'))
                    or any(row.get('error') for row in report['rules'])
                    or any(row.get('error') for row in report['released']))
    unverifiable = (unverifiable or ed['status'] in ('unverified', 'unpinned')
                    or any(row.get('unverifiable') for row in report['newer']))
    report['scope'] = 'Pinned edition archive and recorded rules only; future-edition '
    report['scope'] += 'HTTP 404/410 is unknown availability, never proof of non-release.'
    report['verdict'] = 'changed' if changed else 'unverifiable' if unverifiable else 'current'
    return report

"""Citation truth gate: every cited key must resolve to a verified record.

Specification for ``lib/longform/documents/references.py`` and its delivery
use in ``pipeline._run_deliver``/``_gate_deliver``. Network is mocked at
``lib.paper.citations.http_get``; the verifier, its paging and the rule checks
run for real.
"""
from __future__ import annotations

import json
import shutil
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import unquote

import pytest

from lib.longform.documents import pipeline as pl
from lib.longform.documents import references
from lib.longform.documents.rules import rules_for
from lib.longform.documents.types import document_type
from lib.paper import citations

pytestmark = pytest.mark.unit

FIXTURES = Path(__file__).parent / 'fixtures'


class _Resp:
    def __init__(self, payload, status=200):
        self.status_code = status
        self._payload = payload

    def json(self):
        return self._payload


@pytest.fixture(autouse=True)
def _fast_verification(monkeypatch):
    monkeypatch.setattr(citations, '_VERIFY_POLITE_DELAY_SECONDS', 0.0)


def _entry(key, title, first_author, year, doi):
    return (f'@article{{{key},\n'
            f'  title = {{{title}}},\n'
            f'  author = {{{first_author} and Bob Coauthor}},\n'
            f'  year = {{{year}}},\n'
            f'  doi = {{{doi}}}\n'
            '}\n')


def _work(title, year, first_author, doi, *, retracted=False):
    return {'id': 'https://openalex.org/W123',
            'doi': f'https://doi.org/{doi}',
            'display_name': title,
            'publication_year': year,
            'authorships': [{'author': {'display_name': first_author}},
                            {'author': {'display_name': 'Bob Coauthor'}}],
            'primary_location': {'source': {'display_name': 'Venue'}},
            'is_retracted': retracted,
            'cited_by_count': 3}


def _corpus(size):
    entries, works = [], {}
    for index in range(size):
        key = f'k{index:02d}'
        title = f'Verified Paper {index:02d}'
        first = f'Author{index:02d}, Alice'
        year = 2000 + index
        doi = f'10.1000/verified.{index:02d}'
        entries.append(_entry(key, title, first, year, doi))
        works[doi] = _work(title, year, f'Alice Author{index:02d}', doi)
    return '\n'.join(entries), works


def _install(monkeypatch, works):
    def fake_get(url, *, params=None, headers=None, timeout=None, **kwargs):
        identifier = unquote(url.rsplit('/works/', 1)[1])
        assert identifier.lower().startswith('doi:'), url
        work = works.get(identifier[4:].lower())
        return _Resp(work) if work is not None else _Resp({}, status=404)
    monkeypatch.setattr(citations, 'http_get', fake_get)


def _cite(*keys):
    return {'main.tex': ' '.join(f'\\citep{{{key}}}' for key in keys)}


# ── the verifier contract ──────────────────────────────────────────────────

def test_all_28_cited_keys_verify_across_the_verification_pages(monkeypatch):
    bib, works = _corpus(28)
    _install(monkeypatch, works)
    report = references.check(_cite(*(f'k{index:02d}' for index in range(28))), bib)

    assert len(report['rows']) == 28
    assert {row['status'] for row in report['rows']} == {'verified'}
    assert report['failures'] == []
    assert report['checked'] == {'citations': 28, 'verified': 28}
    first = report['rows'][0]
    assert first['bib'] == {
        'title': 'Verified Paper 00',
        'authors': ['Author00, Alice', 'Bob Coauthor'],
        'year': '2000',
        'doi': '10.1000/verified.00'}
    assert first['evidence']['matched_title'] == 'Verified Paper 00'
    assert first['evidence']['matched_authors'] == ['Alice Author00', 'Bob Coauthor']


def test_changed_year_is_a_mismatch(monkeypatch):
    bib, works = _corpus(1)
    works['10.1000/verified.00']['publication_year'] = 2005
    _install(monkeypatch, works)
    report = references.check(_cite('k00'), bib)

    assert report['rows'][0]['status'] == 'mismatch'
    assert 'year 2000 vs 2005' in report['failures'][0]
    assert report['checked'] == {'citations': 1, 'verified': 0}


def test_changed_first_author_is_a_mismatch(monkeypatch):
    bib, works = _corpus(1)
    works['10.1000/verified.00']['authorships'][0]['author']['display_name'] = 'Mallory Other'
    _install(monkeypatch, works)
    report = references.check(_cite('k00'), bib)

    assert report['rows'][0]['status'] == 'mismatch'
    assert 'first author' in report['failures'][0]
    assert 'Author00, Alice' in report['failures'][0]


def test_dead_key_has_no_bibliography_entry(monkeypatch):
    bib, works = _corpus(1)
    _install(monkeypatch, works)
    report = references.check(_cite('k00', 'ghost2020'), bib)

    rows = {row['key']: row for row in report['rows']}
    assert rows['ghost2020']['status'] == 'not_found'
    assert rows['ghost2020']['reason'] == 'missing_bib_entry'
    assert rows['k00']['status'] == 'verified'
    assert any("'ghost2020' is not_found" in item for item in report['failures'])


def test_retracted_work_is_refused(monkeypatch):
    bib, works = _corpus(1)
    works['10.1000/verified.00']['is_retracted'] = True
    _install(monkeypatch, works)
    report = references.check(_cite('k00'), bib)

    assert report['rows'][0]['status'] == 'retracted'
    assert 'retracted' in report['failures'][0]


def test_unreachable_index_is_unverifiable_and_refused(monkeypatch):
    def offline(url, **kwargs):
        raise ConnectionError('offline')
    monkeypatch.setattr(citations, 'http_get', offline)
    bib, _works = _corpus(2)
    report = references.check(_cite('k00', 'k01'), bib)

    assert [row['status'] for row in report['rows']] == ['unverifiable', 'unverifiable']
    assert all('index was unavailable' in item for item in report['failures'])
    assert report['checked'] == {'citations': 2, 'verified': 0}


def test_verified_record_without_author_metadata_is_unverified(monkeypatch):
    doi = '10.1000/noauthor'
    bib = f'@article{{k0, title = {{A Paper}}, year = {{2020}}, doi = {{{doi}}}}}'
    _install(monkeypatch, {doi: _work('A Paper', 2020, 'Alice Author', doi)})
    report = references.check(_cite('k0'), bib)

    assert report['rows'][0]['status'] == 'unverified'
    assert report['rows'][0]['reason'] == 'missing_bib_metadata:authors'
    assert 'missing_bib_metadata:authors' in report['failures'][0]


def test_entry_without_doi_or_title_is_unverified(monkeypatch):
    bib = '@misc{opaque, author = {Doe, Jane}, year = {2020}}'
    report = references.check(_cite('opaque'), bib)

    assert report['rows'][0]['status'] == 'unverified'
    assert report['rows'][0]['reason'] == 'verification_skipped'


# ── deliver integration ────────────────────────────────────────────────────

def test_deliver_gate_refuses_a_non_verified_report(monkeypatch):
    bib, works = _corpus(1)
    works['10.1000/verified.00']['is_retracted'] = True
    _install(monkeypatch, works)
    report = references.check(_cite('k00'), bib)

    errors = pl._gate_deliver({}, {'provenance': {'unsourced': []},
                                  'references': report})
    assert errors == report['failures']


def test_deliver_gate_requires_a_citation_report():
    errors = pl._gate_deliver({}, {'provenance': {'unsourced': []}})
    assert errors == [
        'deliver.references: no citation verification report; delivery requires '
        'every cited key verified against the bibliography']


def test_deliver_refuses_before_writing_when_a_citation_is_refused(tmp_path, monkeypatch):
    ctx = {'paper_dir': str(tmp_path), 'workdir': str(tmp_path / 'work'),
           'brief': {'output_dir': 'delivered', 'title': 'Synthetic'},
           'doc_type': SimpleNamespace(needs_venue=False),
           'artifacts': {
               'dossier': {'bib': '@article{k0, title={T}, author={A}, year={2020}, '
                                   'doi={10.1/x}}',
                           'bib_keys': ['k0'], 'facts': [], 'figures': []},
               'render': {'sections': {'abstract': r'X~\citep{k0}.'}}}}
    report = {'rows': [{'key': 'k0', 'status': 'retracted', 'reason': '',
                        'bib': {}, 'evidence': {}}],
              'cited': ['k0'], 'checked': {'citations': 1, 'verified': 0},
              'failures': ["deliver.references: citation 'k0' is retracted: "
                           "the scholarly index marks the work as retracted"]}
    monkeypatch.setattr(pl, '_citation_check', lambda texts, bib: report)

    artifact = pl._run_deliver(ctx)
    assert artifact['refused'] is True
    assert artifact['failures'] == report['failures']
    assert not (tmp_path / 'delivered').exists()
    persisted = json.loads((tmp_path / 'work' / 'artifacts' / '11-deliver.json').read_text())
    assert persisted['references']['rows'][0]['status'] == 'retracted'


def test_deliver_references_rule_is_registered():
    rule = next(rule for rule in rules_for('paper') if rule.id == 'deliver.references')
    assert rule.kind == 'gate' and rule.stage == 'deliver'
    assert '0.85' in rule.text and '±1' in rule.text


# ── the existing local \cite-in-bib check still runs ───────────────────────

def _sample_ctx(tmp_path):
    paper = tmp_path / 'paper'
    shutil.copytree(FIXTURES / 'sample_paper', paper)
    brief = json.loads((paper / pl.BRIEF_FILE).read_text())
    ctx = {'paper_dir': str(paper), 'workdir': str(tmp_path / 'work'),
           'brief': brief, 'doc_type': document_type(brief['type']),
           'artifacts': {}}
    ctx['artifacts']['dossier'] = pl._run_dossier(ctx)
    return ctx


def test_unknown_cite_key_is_still_refused_by_the_section_check(tmp_path):
    ctx = _sample_ctx(tmp_path)
    errors = pl._section_check(ctx, 'introduction', r'X~\citep{ghost2020}.')
    assert any('cites unknown keys' in item and 'ghost2020' in item for item in errors)
    assert pl._section_check(
        ctx, 'introduction', r'X~\citep{kalamkar2019study}.') == []

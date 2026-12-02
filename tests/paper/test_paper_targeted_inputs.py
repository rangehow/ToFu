"""Targeted paper-body reads replace full-bookshelf research scans."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.paper.contracts import PAPER_SURVEY_MAX_PAPERS

pytestmark = pytest.mark.unit


def test_survey_requests_only_bounded_target_bodies(monkeypatch):
    import lib.paper.artifact_repository as artifacts
    import lib.paper.library_repository as library
    import lib.paper.survey as survey

    requested = []

    def targeted(self, arxiv_ids, *, max_text_chars=0):
        requested.extend(arxiv_ids)
        assert max_text_chars == 6_000
        return [
            library.PaperLibraryEntry(
                paper_id=f'p-{arxiv_id}', title=f'Paper {arxiv_id}',
                arxiv_id=arxiv_id, paper_hash=f'h-{arxiv_id}',
                parsed_text='x' * max_text_chars,
                parsed_text_length=10_000,
            )
            for arxiv_id in arxiv_ids
        ]

    monkeypatch.setattr(library.PaperLibraryRepository, 'by_arxiv_ids', targeted)
    monkeypatch.setattr(
        library.PaperLibraryRepository, 'list_entries',
        lambda self: (_ for _ in ()).throw(
            AssertionError('survey must not scan the full bookshelf')))

    offered = [f'2608.{index:05d}' for index in range(10_000)]
    loaded = survey._load_paper_inputs(
        offered, lang='en', user_id=7,
        max_papers=1_000_000, per_paper_chars=1_000_000)
    assert requested == offered[:PAPER_SURVEY_MAX_PAPERS]
    assert len(loaded) == PAPER_SURVEY_MAX_PAPERS
    assert all(len(row['content']) == 6_000 for row in loaded)


def test_survey_library_gate_resolves_only_bounded_referenced_ids(monkeypatch):
    import lib.paper.library_repository as library
    import lib.paper.survey as survey

    requested = []

    def targeted(self, arxiv_ids, *, max_text_chars=0):
        requested.extend(arxiv_ids)
        assert max_text_chars == 0
        return [
            library.PaperLibraryEntry(
                paper_id=f'p-{arxiv_id}', arxiv_id=arxiv_id,
                folder_id='wanted')
            for arxiv_id in arxiv_ids
        ]

    monkeypatch.setattr(library.PaperLibraryRepository, 'by_arxiv_ids', targeted)
    monkeypatch.setattr(
        library.PaperLibraryRepository, 'list_entries',
        lambda self: (_ for _ in ()).throw(
            AssertionError('library gate must not scan the full bookshelf')))
    offered = [f'2608.{index:05d}' for index in range(10_000)]
    got = survey._library_id_set(
        offered, user_id=7, folder_id='wanted')
    assert requested == offered[:PAPER_SURVEY_MAX_PAPERS]
    assert got == set(offered[:PAPER_SURVEY_MAX_PAPERS])


def test_survey_batch_report_failure_falls_back_without_per_paper_rpc(
        monkeypatch):
    import lib.paper.artifact_repository as artifacts
    import lib.paper.library_repository as library
    import lib.paper.survey as survey

    monkeypatch.setattr(
        library.PaperLibraryRepository, 'by_arxiv_ids',
        lambda self, arxiv_ids, **kwargs: [library.PaperLibraryEntry(
            paper_id='p1', arxiv_id='2608.00001', paper_hash='h1',
            parsed_text='bounded body')])
    monkeypatch.setattr(
        artifacts.PaperArtifactRepository, 'report_excerpts',
        lambda *args, **kwargs: (_ for _ in ()).throw(
            RuntimeError('sidecar unavailable')))
    monkeypatch.setattr(
        artifacts.PaperArtifactRepository, 'get_report',
        lambda *args, **kwargs: (_ for _ in ()).throw(
            AssertionError('batch failure must not fan out per-paper RPCs')))

    got = survey._load_paper_inputs(
        ['2608.00001'], lang='en', user_id=7)
    assert got[0]['source'] == 'parsed_text'
    assert got[0]['content'] == 'bounded body'


def test_batch_harvest_prefetches_once_and_skips_per_paper_probe(monkeypatch):
    import lib.paper.harvest as harvest

    ids = [f'2608.{index:05d}' for index in range(20)]
    probes = []

    def prefetch(arxiv_ids, user_id):
        probes.append((list(arxiv_ids), user_id))
        return {
            arxiv_id: {
                'id': f'p-{arxiv_id}', 'paper_hash': f'h-{arxiv_id}',
                'title': arxiv_id, 'parsed_text': 'body', 'page_count': 1,
            }
            for arxiv_id in arxiv_ids
        }

    monkeypatch.setattr(harvest, '_existing_rows_for_arxiv_ids', prefetch)
    monkeypatch.setattr(
        harvest, 'harvest_arxiv_id',
        lambda *args, **kwargs: (_ for _ in ()).throw(
            AssertionError('a prefetched cache hit must not probe/download')))

    result = harvest.harvest_arxiv_batch(ids, user_id=7)
    assert probes == [(ids, 7)]
    assert result['cache_hits'] == 20
    assert result['parsed'] == result['errors'] == 0


def test_batch_harvest_prefetch_miss_bypasses_duplicate_lookup(monkeypatch):
    import lib.paper.harvest as harvest

    calls = []
    monkeypatch.setattr(
        harvest, '_existing_rows_for_arxiv_ids', lambda arxiv_ids, user_id: {})

    def one(arxiv_id, **kwargs):
        calls.append((
            arxiv_id, kwargs.get('force_reparse'),
            kwargs.get('title_hint'), kwargs.get('allow_title_lookup')))
        return harvest.HarvestResult(arxiv_id, status='parsed')

    monkeypatch.setattr(harvest, 'harvest_arxiv_id', one)
    result = harvest.harvest_arxiv_batch(
        ['2608.00001', '2608.00002'], user_id=7,
        titles_by_arxiv_id={
            '2608.00001': 'One', '2608.00002': 'Two',
        })
    assert calls == [
        ('2608.00001', True, 'One', False),
        ('2608.00002', True, 'Two', False),
    ]
    assert result['parsed'] == 2


def test_batch_harvest_resolves_missing_titles_once_without_serial_fallback(
        monkeypatch):
    import lib.paper.arxiv as arxiv
    import lib.paper.harvest as harvest

    ids = ['2608.00001', '2608.00002']
    title_batches = []
    calls = []
    monkeypatch.setattr(
        harvest, '_existing_rows_for_arxiv_ids', lambda arxiv_ids, user_id: {})

    def titles(arxiv_ids):
        title_batches.append(list(arxiv_ids))
        return {'2608.00001': 'One'}

    def one(arxiv_id, **kwargs):
        calls.append((
            arxiv_id, kwargs['title_hint'], kwargs['allow_title_lookup']))
        return harvest.HarvestResult(
            arxiv_id, status='parsed',
            title=kwargs['title_hint'] or f'arXiv:{arxiv_id}')

    monkeypatch.setattr(arxiv, 'fetch_arxiv_titles_batch', titles)
    monkeypatch.setattr(harvest, 'harvest_arxiv_id', one)
    result = harvest.harvest_arxiv_batch(ids, user_id=7)

    assert title_batches == [ids]
    assert calls == [
        ('2608.00001', 'One', False),
        ('2608.00002', '', False),
    ]
    assert result['parsed'] == 2


def test_batch_harvest_rejects_oversize_before_storage_or_network(monkeypatch):
    import lib.paper.harvest as harvest

    consumed = []

    def offered():
        for index in range(10_000):
            consumed.append(index)
            yield f'2608.{index:05d}'

    monkeypatch.setattr(
        harvest, '_existing_rows_for_arxiv_ids',
        lambda *_args: (_ for _ in ()).throw(
            AssertionError('oversize input must fail before storage')))
    with pytest.raises(ValueError, match='at most 40'):
        harvest.harvest_arxiv_batch(offered(), user_id=7)
    assert consumed == list(range(41))

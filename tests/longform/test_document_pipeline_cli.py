"""The restored document-pipeline CLI is a thin wrapper over the library.

Each subcommand's argument mapping and exit status is specified here; the
pipeline stages and gates are tested by their own suites.
"""
from __future__ import annotations

import json

import pytest

from lib.longform.documents import conformance as cf
from lib.longform.documents import venue_registry as reg
from lib.production.stages import StageFailed
from scripts import document_pipeline as cli

pytestmark = pytest.mark.unit


def _brief(directory, **fields):
    data = {'type': 'paper', 'output_dir': 'out', 'title': 'T', 'audience': 'A',
            'goal': 'G', 'voice': 'V', 'lang': 'en', 'judge_model': 'judge',
            'venue': 'icml', 'project_lead': 'lead', 'topic': 'topic', **fields}
    (directory / 'document_brief.json').write_text(json.dumps(data), encoding='utf-8')
    return data


def _run_ready(tmp_path, monkeypatch, **brief_fields):
    doc = tmp_path / 'paper'
    doc.mkdir()
    _brief(doc, **brief_fields)
    (doc / 'dossier.json').write_text('{"facts": []}', encoding='utf-8')
    monkeypatch.setattr('lib.paper.latex_layout.latex_toolchain',
                        lambda: '/usr/bin/latexmk')
    return doc


def test_help_lists_every_documented_subcommand(capsys):
    with pytest.raises(SystemExit) as stopped:
        cli.main(['--help'])
    assert stopped.value.code == 0
    out = capsys.readouterr().out
    for name in ('run', 'status', 'rules', 'venues', 'check-venue', 'provenance',
                 'tex-check', 'conformance', 'venue-freshness', 'venue-pin'):
        assert name in out


def test_venues_lists_page_limits_and_anonymity(monkeypatch, capsys):
    row = {'id': 'x-2027', 'conference': 'X 2027', 'status': 'pinned',
           'page_limits': {'long': {'submission': 8, 'camera_ready': 9}},
           'anonymity': {'rule': 'double-blind: anonymous block'},
           'archive_source': {'source': {'url': 'https://x.example/cfp'}},
           'page_limits_rule': {'source': {'url': 'https://x.example/limits'}}}
    monkeypatch.setattr(reg, 'editions', lambda: [row])
    assert cli.main(['venues']) == 0
    out = capsys.readouterr().out
    assert 'x-2027' in out and 'submission 8' in out
    assert 'double-blind: anonymous block' in out
    assert 'https://x.example/cfp' in out


def test_rules_prints_the_registry(capsys):
    assert cli.main(['rules', 'paper']) == 0
    out = capsys.readouterr().out
    assert 'paper.official-template' in out
    assert 'origin:' in out


def test_status_lists_stage_artifacts_and_models(tmp_path, capsys):
    folder = tmp_path / 'artifacts'
    folder.mkdir()
    (folder / '01-intake.json').write_text('{}', encoding='utf-8')
    (folder / 'models.json').write_text(json.dumps([
        {'stage_call': 'draft:abstract', 'role': 'writer',
         'requested': 'w', 'reported': 'w'}]), encoding='utf-8')
    assert cli.main(['status', str(tmp_path)]) == 0
    out = capsys.readouterr().out
    assert '01 intake' in out and str(folder / '01-intake.json') in out
    assert 'draft:abstract' in out and 'reported=w' in out
    assert cli.main(['status', str(tmp_path / 'absent')]) == 1


def test_run_preflight_reports_missing_brief_as_setup(tmp_path, capsys):
    assert cli.main(['run', str(tmp_path)]) == 1
    err = capsys.readouterr().err
    assert 'FAILED (setup_error)' in err
    assert 'input:document_brief' in err


def test_run_delegates_overrides_and_maps_gate_refusal(tmp_path, monkeypatch, capsys):
    doc = _run_ready(tmp_path, monkeypatch)
    seen = {}

    def failing(doc_dir, workdir, **kwargs):
        seen.update({'doc_dir': doc_dir, 'workdir': workdir, **kwargs})
        raise StageFailed('draft', 'gate rejected the artifact', ['paper.no-fences: x'])

    monkeypatch.setattr('lib.longform.documents.pipeline.run_document_pipeline', failing)
    monkeypatch.setattr(cli, '_install_model_route', lambda model: seen.update(
        {'model': model}))
    code = cli.main(['run', str(doc), '--writer-model', 'writer-x',
                     '--portfolio-policy', 'owner-ccf-a',
                     '--workdir', str(tmp_path / 'work')])
    assert code == 2
    assert seen['doc_dir'] == str(doc.resolve())
    assert seen['workdir'] == str((tmp_path / 'work').resolve())
    assert seen['brief_overrides'] == {'writer_model': 'writer-x'}
    assert seen['portfolio_policy'] == 'owner-ccf-a'
    assert seen['model'] == {'endpoint': 'http://127.0.0.1:15000/v1/chat/completions',
                             'name': 'writer-x'}
    err = capsys.readouterr().err
    assert "REFUSED at stage 'draft'" in err
    assert 'paper.no-fences: x' in err


def test_run_maps_a_network_stage_failure_to_setup_exit(tmp_path, monkeypatch, capsys):
    doc = _run_ready(tmp_path, monkeypatch)

    from lib.http_transport.connection_setup import NetworkRoutesExhausted

    def failing(doc_dir, workdir, **kwargs):
        try:
            raise NetworkRoutesExhausted('no configured network route connected')
        except NetworkRoutesExhausted as exc:
            raise StageFailed('intake', 'NetworkRoutesExhausted: no route') from exc

    monkeypatch.setattr('lib.longform.documents.pipeline.run_document_pipeline', failing)
    monkeypatch.setattr(cli, '_install_model_route', lambda _model: None)
    assert cli.main(['run', str(doc)]) == 1
    assert 'FAILED (infra_error)' in capsys.readouterr().err


def test_run_delivered_summary(tmp_path, monkeypatch, capsys):
    doc = _run_ready(tmp_path, monkeypatch)
    monkeypatch.setattr(cli, '_install_model_route', lambda _model: None)
    monkeypatch.setattr(
        'lib.longform.documents.pipeline.run_document_pipeline',
        lambda *a, **k: {'deliver': {
            'pdf': '/out/paper.pdf', 'output_dir': '/out',
            'manifest': {'mode': 'written from the dossier',
                         'blind': {'verdict': 'preferred'},
                         'review': {'overall': 4},
                         'models_by_call': [{'role': 'writer', 'reported': 'writer-x'}]}}})
    assert cli.main(['run', str(doc)]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result['delivered'] == '/out/paper.pdf'
    assert result['blind'] == 'preferred'
    assert result['writers'] == ['writer-x']


def test_provenance_uses_workdir_parent_and_refuses_unsourced(tmp_path, monkeypatch, capsys):
    workdir = tmp_path / 'paper' / '.pipeline'
    workdir.mkdir(parents=True)
    seen = {}

    def audit(work, paper):
        seen.update({'workdir': work, 'paper_dir': paper})
        return {'workdir': work, 'stages': [], 'outputs': [],
                'unsourced': [{'kind': 'number', 'value': '7'}],
                'rounded': [], 'checked': {'numbers': 1, 'citations': 0}}

    monkeypatch.setattr('lib.longform.documents.pipeline.audit_provenance', audit)
    assert cli.main(['provenance', str(workdir)]) == 2
    assert seen['workdir'] == str(workdir)
    assert seen['paper_dir'] == str(workdir.resolve().parent)
    assert 'unsourced item(s)' in capsys.readouterr().err


def test_tex_check_maps_error_and_warning_rows_to_exit_2(tmp_path, monkeypatch, capsys):
    main = tmp_path / 'main.tex'
    main.write_text('\\documentclass{article}', encoding='utf-8')
    log = tmp_path / 'build' / 'main.log'
    log.parent.mkdir()
    log.write_text('', encoding='utf-8')
    rows = [{'severity': 'warning', 'code': 'length_exceeds_line',
             'message': 'too wide', 'file': 'main.tex', 'line': 3}]
    monkeypatch.setattr('lib.paper.checks.run_tex_checks', lambda *a, **k: rows)
    assert cli.main(['tex-check', str(main), '--log', str(log)]) == 2
    out = capsys.readouterr().out
    assert 'WARNING length_exceeds_line: too wide [main.tex:3]' in out
    monkeypatch.setattr('lib.paper.checks.run_tex_checks', lambda *a, **k: [
        {'severity': 'info', 'code': 'ok', 'message': 'fine', 'file': '', 'line': None}])
    assert cli.main(['tex-check', str(main), '--log', str(log)]) == 0


def test_conformance_delegates_and_exits_2_unless_submission_ready(tmp_path, monkeypatch,
                                                                  capsys):
    seen = {}
    resolved = {'edition': {'id': 'x-2027'}, 'stage': 'submission', 'track': 'main',
                'paper_type': 'long', 'page_limit': 8, 'submission_ready': False,
                'draft_label': 'DRAFT on earlier edition'}
    monkeypatch.setattr(reg, 'resolve', lambda *a, **k: resolved)
    monkeypatch.setattr(cf, 'check_paper', lambda *a, **k: seen.update(
        {'args': a, 'kwargs': k}) or {
        'rows': [{'ok': True, 'check': 'compile', 'detail': 'success'}],
        'passed': True, 'submission_ready': False,
        'draft_label': 'DRAFT on earlier edition'})
    code = cli.main(['conformance', str(tmp_path), '--venue', 'x', '--year', '2027',
                     '--track', 'main', '--paper-type', 'long',
                     '--identities', 'Name One, Name Two',
                     '--portfolio-policy', 'owner-ccf-a'])
    assert code == 2
    assert seen['kwargs']['identities'] == ['Name One', 'Name Two']
    assert seen['kwargs']['page_limit'] == 8
    assert seen['kwargs']['portfolio_policy'] == 'owner-ccf-a'
    assert 'PASS compile: success' in capsys.readouterr().out
    resolved['submission_ready'] = True
    monkeypatch.setattr(cf, 'check_paper', lambda *a, **k: {
        'rows': [], 'passed': True, 'submission_ready': True, 'draft_label': ''})
    assert cli.main(['conformance', str(tmp_path), '--venue', 'x', '--year', '2027']) == 0


def test_venue_freshness_exits_zero_only_when_all_current(monkeypatch, capsys):
    monkeypatch.setattr(reg, 'edition', lambda edition_id: {'id': edition_id})
    verdicts = {'icml-2027': 'current', 'neurips-2026': 'changed'}
    monkeypatch.setattr(reg, 'check_freshness', lambda ed: {
        'edition': ed['id'], 'verdict': verdicts[ed['id']]})
    assert cli.main(['venue-freshness', 'icml-2027']) == 0
    assert cli.main(['venue-freshness', 'icml-2027', 'neurips-2026']) == 2
    verdicts['neurips-2026'] = 'current'
    assert cli.main(['venue-freshness', 'icml-2027', 'neurips-2026']) == 0
    capsys.readouterr()


def test_check_venue_resolves_an_edition_or_a_single_pinned_venue():
    assert cli._resolve_edition('icml-2027') == 'icml-2027'
    assert cli._resolve_edition('icml') == 'icml-2027'
    assert cli._resolve_edition('acl') == 'acl-2027'
    with pytest.raises(reg.TemplateRefused):
        cli._resolve_edition('no-such-venue')


def test_check_venue_compiles_the_official_sample(tmp_path, monkeypatch, capsys):
    sample_dir = tmp_path / 'kit' / '_official_sample'
    sample_dir.mkdir(parents=True)
    (sample_dir / 'sample.tex').write_text('', encoding='utf-8')
    (sample_dir / 'sample.log').write_text('\nOverfull \\hbox (1.0pt too wide)\n',
                                           encoding='utf-8')
    monkeypatch.setattr('lib.longform.documents.venues.fetch_official_kit', lambda e, d: {
        'venue': 'icml', 'edition': e, 'year': 2027, 'landing_page': 'https://l',
        'source_url': 'https://a', 'upstream_commit': 'c', 'archive_sha256': 's',
        'files': {'icml2027.sty': 'h'}, 'sample': 'sample.tex',
        'sample_dir': str(sample_dir), 'engine': 'pdflatex',
        'anonymity': 'anonymous'})
    monkeypatch.setattr('lib.paper.latex_layout.compile_project', lambda *a, **k: {
        'status': 'success', 'errors': [], 'pdf': str(sample_dir / 'sample.pdf')})
    assert cli.main(['check-venue', 'icml-2027', '--workdir', str(tmp_path / 'kit')]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report['edition'] == 'icml-2027'
    assert report['overfull_boxes'] == 1
    assert report['page_limits']['regular']['submission'] == 8

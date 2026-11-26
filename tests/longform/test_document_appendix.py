"""Appendix evidence contract: structural, source-derived, mutation-sensitive."""
from __future__ import annotations

import json

import pytest

from lib.longform.documents import appendix as ap
from lib.longform.documents import pipeline as pl
from lib.longform.documents.types import document_type

SOURCE = r'''\documentclass{article}
\begin{document}
\section{Introduction}
We study rounding. Full per-cell results are in Appendix~\ref{app:cells}; dataset
statistics are in Appendix~\ref{app:data}; the unfinished arm is in
Appendix~\ref{app:missing}.
\section{Method}
Body text.
\bibliography{references}
\appendix
\section{Full per-cell results}
\label{app:cells}
\begin{table}[t]
\centering
\begin{tabular}{lrr}
\toprule
Arm & Loss & Accuracy \\
\midrule
fp32 & 3.112 & 41.8 \\
bf16 & 3.205 & 39.2 \\
\bottomrule
\end{tabular}
\caption{Every cell.}
\label{tab:cells}
\end{table}
\section{Dataset statistics}
\label{app:data}
The corpus is described in the declared data file.
\section{Unfinished arm}
\label{app:missing}
NOT-MEASURED: the 910C arm did not finish; no partial numbers are reported.
\end{document}
'''

PLAN = {
    'schema': ap.SCHEMA,
    'sections': [
        {'id': 'app:cells', 'title': 'Full per-cell results',
         'kind': 'per-cell-results',
         'evidence': [{'kind': 'table', 'label': 'tab:cells',
                       'path': 'results/cells.csv'}]},
        {'id': 'app:data', 'title': 'Dataset statistics', 'kind': 'dataset',
         'evidence': [{'kind': 'data', 'path': 'results/cells.csv'}]},
        {'id': 'app:missing', 'title': 'Unfinished arm', 'kind': 'ablations',
         'not_measured': 'the 910C arm did not finish'},
    ],
}

CSV = 'arm,loss,accuracy\nfp32,3.112,41.8\nbf16,3.205,39.2\n'


def _paper(tmp_path):
    paper = tmp_path / 'paper'
    (paper / 'results').mkdir(parents=True, exist_ok=True)
    (paper / 'results' / 'cells.csv').write_text(CSV, encoding='utf-8')
    return paper


def test_plan_schema_refuses_unknown_fields_and_missing_evidence(tmp_path):
    paper = _paper(tmp_path)
    plan = {'schema': ap.SCHEMA, 'sections': [
        {'id': 'app:x', 'title': 'X', 'evidance': []}]}
    errors = ap.plan_errors(plan, paper)
    assert any("fields ['evidance']" in error for error in errors)
    assert any('checkable artifact' in error for error in errors)


def test_plan_schema_refuses_a_table_checked_against_its_own_tex(tmp_path):
    paper = _paper(tmp_path)
    plan = {'schema': ap.SCHEMA, 'sections': [
        {'id': 'app:x', 'title': 'X', 'evidence': [
            {'kind': 'table', 'label': 'tab:x', 'path': 'paper/tables/x.tex'}]}]}
    (paper / 'paper' / 'tables').mkdir(parents=True)
    (paper / 'paper' / 'tables' / 'x.tex').write_text('3.205', encoding='utf-8')
    errors = ap.plan_errors(plan, paper)
    assert any('not the .tex that renders it' in error for error in errors)


def test_appendix_sections_are_source_derived_and_skip_a_cover_page():
    source = (r'\appendix' '\n'
              r'\section*{Appendix}' '\n'
              r'\section{Results}' '\n\\label{app:results}\n'
              r'\subsection{Detail}' '\n\\label{app:detail}\n'
              r'Text with a number 3.205.' '\n'
              r'\section{Proofs}' '\n\\label{app:proofs}\nProof.')
    sections = ap.appendix_sections(source)
    assert [row['label'] for row in sections] == ['app:results', 'app:proofs']


def test_audit_passes_a_planned_referenced_and_traceable_appendix(tmp_path):
    report = ap.audit(SOURCE, PLAN, _paper(tmp_path))
    assert report['failures'] == []
    assert report['present'] is True
    assert len(report['sections']) == 3


def test_one_changed_table_cell_fails_against_the_declared_data_file(tmp_path):
    broken = SOURCE.replace('bf16 & 3.205', 'bf16 & 3.206')
    report = ap.audit(broken, PLAN, _paper(tmp_path))
    assert any('3.206' in failure and 'results/cells.csv' in failure
               for failure in report['failures']), report['failures']


def test_table_values_may_round_to_the_written_precision(tmp_path):
    paper = _paper(tmp_path)
    (paper / 'results' / 'cells.csv').write_text('loss\n0.8734\n', encoding='utf-8')
    source = (r'\section{Introduction}See Appendix~\ref{app:cells}.' '\n'
              r'\appendix' '\n'
              r'\section{Results}' '\n' r'\label{app:cells}' '\n'
              r'\begin{table}\begin{tabular}{lr}loss & 0.873 \\ '
              r'\end{tabular}\end{table}' '\n')
    plan = {'schema': ap.SCHEMA, 'sections': [
        {'id': 'app:cells', 'title': 'Results',
         'evidence': [{'kind': 'table', 'label': 'tab:cells',
                       'path': 'results/cells.csv'}]}]}
    # The table has no tab: label, so label the float and re-run.
    source = source.replace(r'\end{table}', r'\label{tab:cells}\end{table}')
    assert ap.audit(source, plan, paper)['failures'] == []


def test_an_unreferenced_appendix_section_is_refused(tmp_path):
    broken = SOURCE.replace(r'Appendix~\ref{app:data}; ', '')
    report = ap.audit(broken, PLAN, _paper(tmp_path))
    assert any("'app:data' is never referenced" in failure
               for failure in report['failures']), report['failures']


def test_an_unplanned_appendix_section_is_refused(tmp_path):
    broken = SOURCE.replace(r'\section{Unfinished arm}',
                            r'\section{Extra gallery}' '\n'
                            r'\label{app:extra}' '\nMore prose.')
    report = ap.audit(broken, PLAN, _paper(tmp_path))
    assert any('app:extra' in failure and 'not planned' in failure
               for failure in report['failures']), report['failures']


def test_a_not_measured_section_must_print_the_marker(tmp_path):
    broken = SOURCE.replace('NOT-MEASURED: the 910C arm did not finish; ',
                            'The 910C arm did not finish; ')
    report = ap.audit(broken, PLAN, _paper(tmp_path))
    assert any('does not print NOT-MEASURED' in failure
               for failure in report['failures']), report['failures']


def test_a_paper_with_an_appendix_but_no_plan_is_refused(tmp_path):
    report = ap.audit(SOURCE, None, _paper(tmp_path))
    assert any('no appendix.json' in failure for failure in report['failures'])


def test_a_paper_without_an_appendix_needs_no_plan(tmp_path):
    source = r'\section{Introduction}No appendix here.'
    report = ap.audit(source, None, _paper(tmp_path))
    assert report['failures'] == [] and report['present'] is False


def test_plan_paths_bind_every_evidence_file_for_checkpointing():
    assert ap.plan_paths(PLAN) == ['results/cells.csv', 'results/cells.csv']


def test_dossier_gate_refuses_an_invalid_plan_and_accepts_a_valid_one(tmp_path):
    paper = _paper(tmp_path)
    ctx = {'paper_dir': str(paper), 'workdir': str(tmp_path),
           'brief': {'type': 'paper', 'draft': {'main': 'main.tex'}},
           'doc_type': document_type('paper')}
    art = {'facts': [], 'figures': [], 'number_gaps': {}, 'awaiting_owner': [],
           'appendix': PLAN}
    assert pl._gate_dossier(ctx, art) == []
    bad = json.loads(json.dumps(PLAN))
    bad['sections'][0]['evidence'][0]['path'] = 'results/missing.csv'
    art['appendix'] = bad
    assert any('does not exist' in error for error in pl._gate_dossier(ctx, art))


def _render_ctx(tmp_path, source):
    paper = _paper(tmp_path)
    work = tmp_path / 'work'
    (work / 'source').mkdir(parents=True)
    (work / 'source' / 'main.tex').write_text(source, encoding='utf-8')
    pdf = tmp_path / 'paper.pdf'
    pdf.write_bytes(b'%PDF-1.4\n')
    return {
        'paper_dir': str(paper), 'workdir': str(work),
        'brief': {'type': 'paper', 'title': 'T', 'venue': 'ICML',
                  'page_limit': 8, 'output_dir': 'out',
                  'draft': {'main': 'main.tex', 'pdf': str(pdf)}},
        'doc_type': document_type('paper'),
        'artifacts': {
            'intake': {'kit': {'edition': 'icml-2027', 'engine': 'pdflatex',
                               'files': {}, 'unlimited_sections': []},
                       'draft': {'main': 'main.tex', 'pdf': str(pdf), 'files': {},
                                 'stale_template_files': []}},
            'dossier': {'facts': [], 'figures': [], 'bib': '', 'bib_keys': [],
                        'number_gaps': {}, 'awaiting_owner': [], 'appendix': PLAN},
            'draft': {'files': {'main.tex': source}},
            'revise': {'files': {}},
        },
    }


def _wire_render(monkeypatch, tmp_path):
    pdf = tmp_path / 'paper.pdf'
    report = {'compile_status': 'success', 'pdf': str(pdf), 'pdf_sha256': 'x',
              'pages': 1, 'body_pages': 1, 'page_limit': 8, 'overfull': [],
              'undefined': [], 'failures': []}
    monkeypatch.setattr(pl, '_check_freshness', lambda edition: {'verdict': 'current'})
    from lib.longform.documents import render
    monkeypatch.setattr(render, 'compile_and_check', lambda build, **kwargs: dict(report))
    monkeypatch.setattr(pl, '_conformance', lambda ctx, build, main: {
        'passed': True, 'failures': [], 'pdf': str(pdf), 'pdf_sha256': 'x',
        'pages': 1, 'body_pages': 1})


def test_render_gate_refuses_a_mutated_appendix_table(tmp_path, monkeypatch):
    _wire_render(monkeypatch, tmp_path)
    ctx = _render_ctx(tmp_path, SOURCE.replace('bf16 & 3.205', 'bf16 & 3.206'))
    art = pl._run_render(ctx)
    assert any('paper.appendix-evidence' in item for item in art['failures'])
    assert any('3.206' in row['detail'] for row in art['appendix']['rows']
               if not row['ok'])
    assert pl._gate_render(ctx, art)


def test_render_gate_accepts_a_planned_traceable_appendix(tmp_path, monkeypatch):
    _wire_render(monkeypatch, tmp_path)
    ctx = _render_ctx(tmp_path, SOURCE)
    art = pl._run_render(ctx)
    assert art['appendix']['failures'] == []
    assert art['failures'] == []

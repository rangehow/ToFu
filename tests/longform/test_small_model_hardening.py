"""Small-model hardening specs for lib/longform/documents (no live LLM calls)."""
from __future__ import annotations

import json
import shutil
from pathlib import Path

import pytest

from lib.longform.documents import pipeline as pl
from lib.longform.documents.rules import latex_syntax_errors
from lib.longform.documents.types import document_type

pytestmark = pytest.mark.unit

FIXTURES = Path(__file__).parent / 'fixtures'


def test_latex_syntax_errors_catches_unescaped_percent_underscore_and_imbalance():
    # Live baseline failure mode: bare 61.5% silently truncates rendered LaTeX.
    errs = latex_syntax_errors('abstract', 'Pure BF16 stalls on 61.5% of updates.')
    assert any('unescaped "%"' in e for e in errs)

    # Escaped percent and full-line comments are valid.
    assert latex_syntax_errors(
        'abstract',
        r'% header comment' + '\n'
        + r'Pure BF16 stalls on 61.5\% of updates.%' + '\n'
        + r'We evaluate $x_i$ and \texttt{half_ulp}~\citep{kalamkar_2019}.'
    ) == []

    # Bare underscore outside math/code fails.
    u_errs = latex_syntax_errors('method', 'We run half_ulp selective rounding.')
    assert any('unescaped "_"' in e for e in u_errs)

    # Unclosed environment & unbalanced braces fail.
    e_errs = latex_syntax_errors('experiments', '\\begin{table}\nfoo {bar')
    assert any('unclosed environment' in e for e in e_errs)
    assert any('unbalanced curly braces' in e for e in e_errs)


def test_resilient_json_and_latex_parsers_handle_small_model_quirks():
    # Bracketed citation [1] before JSON + raw LaTeX backslashes inside JSON strings.
    raw = (
        'See [1] for details.\n```json\n'
        '[{"old": "61.5\\% of updates", "new": "61.5\\% of updates~\\citep{a}"}]\n'
        '```\nDone.'
    )
    parsed = pl._json_reply(raw)
    assert isinstance(parsed, list) and parsed[0]['old'].startswith('61.5')

    # Fenced latex fallback when <latex> tags are omitted.
    fenced = 'Here is the section:\n```latex\nWe reduce memory by 33.3\\%.\n```\n'
    assert pl._latex_blocks(fenced) == [('', 'We reduce memory by 33.3\\%.')]


def test_canonical_bib_key_and_submission_references_block(tmp_path):
    used = {'zhang2025stochastic'}
    key = pl._canonical_bib_key(
        {'authors': ['Li Zhang', 'Wei Chen'], 'year': 2025,
         'title': 'On the Stochastic Rounding of BF16 Weights'},
        used, 'c1',
    )
    assert key == 'zhang2025stochastica'

    ctx = {
        'brief': {'title': 'Demo Paper'},
        'artifacts': {
            'outline': {'sections': [{'id': 'intro', 'title': 'Intro', 'figures': []}]},
            'dossier': {
                'figures': [],
                'bib': (
                    '@article{kalamkar2019study,\n'
                    '  title = {A Study of BFLOAT16 for Deep Learning Training},\n'
                    '  author = {Dhiraj Kalamkar and Dheevatsa Mudigere},\n'
                    '  year = {2019}\n}\n'
                ),
            },
            'novelty': {'bib': ''},
        },
    }
    text = pl._submission_text(ctx, {'intro': r'Prior work~\citep{kalamkar2019study}.'})
    assert '### References' in text
    assert '[kalamkar2019study]' in text
    assert 'Dhiraj Kalamkar' in text


def test_draft_parallel_and_instant_section_micro_repair(tmp_path, monkeypatch):
    paper = tmp_path / 'paper'
    shutil.copytree(FIXTURES / 'sample_paper', paper)
    ctx = {
        'paper_dir': str(paper),
        'workdir': str(tmp_path / 'work'),
        'brief': json.loads((paper / pl.BRIEF_FILE).read_text()),
        'doc_type': document_type('paper'),
        'artifacts': {
            'intake': {'brief': json.loads((paper / pl.BRIEF_FILE).read_text()),
                       'kit': {'family': 'acl', 'page_limit': 8, 'files': {}},
                       'owner_directives': {'items': []}},
            'dossier': {
                'facts': [{'id': 'f1', 'kind': 'result', 'status': 'confirmed',
                           'text': 'Stale updates reach 61.5% in pure BF16.'}],
                'figures': [],
                'bib': '',
                'bib_keys': [],
            },
            'evidence': {'rows': [{'claim_id': 'f1', 'strength': 'strong'}]},
            'novelty': {'rows': [], 'bib': ''},
            'outline': {
                'sections': [
                    {'id': 'abstract', 'title': 'Abstract', 'takeaway': 't1', 'facts': ['f1'], 'figures': []},
                    {'id': 'introduction', 'title': 'Introduction', 'takeaway': 't2', 'facts': ['f1'], 'figures': []},
                    {'id': 'method', 'title': 'Method', 'takeaway': 't3', 'facts': ['f1'], 'figures': []},
                ],
                'notation': {'u_t': 'AdamW update vector'},
            },
        },
    }
    calls: list[str] = []

    def fake_chat(c, role, messages, label):
        calls.append(label)
        if label == 'draft:abstract':
            # Deliberately emit unescaped % to exercise instant micro-repair.
            return '<latex>Pure BF16 has 61.5% stale updates.</latex>'
        if label == 'draft-fix:abstract':
            return r'<latex>Pure BF16 has 61.5\% stale updates.</latex>'
        if label == 'draft:introduction':
            return r'<latex>Pure BF16 suffers 61.5\% stale updates.</latex>'
        if label == 'draft:method':
            return r'<latex>We round $u_t$ when updates reach 61.5\%.</latex>'
        raise AssertionError(label)

    monkeypatch.setattr(pl, '_chat', fake_chat)
    art = pl._run_draft(ctx)
    assert 'draft-fix:abstract' in calls
    assert calls[0] == 'draft:abstract'
    assert pl._gate_draft(ctx, art) == []
    assert r'61.5\%' in art['sections']['abstract']
    assert list(art['sections']) == ['abstract', 'introduction', 'method']


def test_revise_strips_leading_section_micro_repairs_and_converges_monotonically(tmp_path, monkeypatch):
    from lib.longform.documents.rules import rules_for
    paper = tmp_path / 'paper'
    shutil.copytree(FIXTURES / 'sample_paper', paper)
    brief = json.loads((paper / pl.BRIEF_FILE).read_text())
    checklist_rules = [r for r in rules_for('paper') if r.kind == 'checklist']
    rubric = document_type('paper').rubric

    def make_review(overall: int, score_val: int, fail_count: int, findings: list[dict]):
        return {
            'scores': {name: score_val for name, _m in rubric},
            'overall': overall,
            'checklist': [
                {'rule': r.id, 'pass': idx >= fail_count, 'quote': 'q'}
                for idx, r in enumerate(checklist_rules)
            ],
            'findings': findings,
            'summary': f'overall {overall}',
        }

    ctx = {
        'paper_dir': str(paper),
        'workdir': str(tmp_path / 'work'),
        'brief': brief,
        'doc_type': document_type('paper'),
        'artifacts': {
            'intake': {'brief': brief, 'kit': {'family': 'acl', 'page_limit': 8, 'files': {}},
                       'owner_directives': {'items': []}},
            'dossier': {
                'facts': [{'id': 'f1', 'kind': 'result', 'status': 'confirmed',
                           'text': 'Stale updates reach 61.5% and memory drops 33.3%.'}],
                'figures': [], 'bib': '', 'bib_keys': [],
            },
            'evidence': {'rows': [{'claim_id': 'f1', 'strength': 'strong'}]},
            'novelty': {'rows': [], 'bib': ''},
            'outline': {'sections': [
                {'id': 'introduction', 'title': 'Introduction', 'takeaway': 't1', 'facts': ['f1'], 'figures': []},
                {'id': 'conclusion', 'title': 'Conclusion', 'takeaway': 't2', 'facts': ['f1'], 'figures': []},
            ]},
            'draft': {'sections': {
                'introduction': r'Draft intro with 61.5\% stale updates.',
                'conclusion': r'Draft conclusion.',
            }},
            'critique': {
                'review': make_review(4, 4, 2, [
                    {'section': 'introduction', 'issue': 'missing contribution', 'fix': 'add it'},
                ]),
                'verdict': {'calibrated': False},
            },
        },
    }

    critique_iter = iter([
        make_review(6, 6, 1, [{'section': 'conclusion', 'issue': 'thin', 'fix': 'add memory saving'}]),
        make_review(8, 8, 0, []),
    ])
    calls: list[str] = []

    def fake_chat(c, role, messages, label):
        calls.append(label)
        content = messages[-1]['content']
        if label == 'revise:introduction':
            # Deliberately emit BOTH a leading \section heading AND bare 61.5%.
            return '<latex>\\section{Introduction}\nImproved intro: 61.5% stale updates solved.</latex>'
        if label == 'revise-fix:introduction':
            return r'<latex>\section{Introduction}\nImproved intro: 61.5\% stale updates solved.</latex>'
        if label == 'revise:conclusion':
            return r'<latex>Strong conclusion: memory drops 33.3\%.</latex>'
        if label == 'critique':
            return json.dumps(next(critique_iter))
        if label == 'revise-ab':
            pair = json.loads(content.split('Candidates:\n', 1)[1])
            p0, p1 = json.dumps(pair[0]), json.dumps(pair[1])
            # Prefer version with '33.3' > 'Improved intro' > draft.
            rank = lambda s: (2 if '33.3' in s else 1 if 'Improved intro' in s else 0)
            chosen = 0 if rank(p0) > rank(p1) else 1
            scores = [{'novelty': 4}, {'novelty': 4}]
            scores[chosen] = {'novelty': 8}
            return json.dumps({'winner': chosen + 1, 'scores': scores, 'reason': 'stronger'})
        raise AssertionError(label)

    monkeypatch.setattr(pl, '_chat', fake_chat)
    art = pl._run_revise(ctx)
    assert art['adopted'] is True
    assert len(art['rounds']) == 2
    assert 'revise-fix:introduction' in calls
    assert art['final_review']['overall'] == 8
    assert not art['sections']['introduction'].startswith('\\section')
    assert r'61.5\%' in art['sections']['introduction']
    assert r'33.3\%' in art['sections']['conclusion']


def test_committee_review_runs_three_specialists_and_area_chair():
    from lib.longform.documents.review import (
        PC_REVIEWER_ROLES, committee_review, format_committee_review_md,
    )
    rubric = document_type('paper').rubric
    seen_labels: list[tuple[str, str]] = []

    def fake_chat(messages, model, label):
        seen_labels.append((label, model))
        if label == 'pc:area_chair':
            return json.dumps({
                'decision': 'accept',
                'overall': 8,
                'confidence': 4,
                'consensus_strengths': ['Clear half-ULP mechanism'],
                'consensus_weaknesses': ['Single model scale'],
                'fatal_flaws': [],
                'revision_plan': [{'priority': 'medium', 'section': 'experiments', 'action': 'Add 350M scale'}],
                'meta_review': 'All three reviewers agree the mechanism is sound and clear.',
            }), model
        role_id = label.split(':', 1)[1]
        return json.dumps({
            'role': role_id,
            'scores': {name: 8 for name, _m in rubric},
            'overall': 8,
            'confidence': 4,
            'recommendation': 'accept',
            'strengths': [f'{role_id} strength'],
            'weaknesses': [f'{role_id} weakness'],
            'questions': [],
            'actionable_fixes': [],
            'summary': f'{role_id} summary',
        }), model

    report = committee_review(
        title='Half an ULP Decides',
        venue='ACL 2026',
        text='Paper full text here.',
        rubric=rubric,
        models=['gpt-5.5', 'gpt-6.1-sol'],
        chat_fn=fake_chat,
    )
    assert report['decision'] == 'accept'
    assert report['overall'] == 8
    assert report['mean_overall'] == 8.0
    assert len(report['reviewers']) == len(PC_REVIEWER_ROLES) == 3
    assert {m for _l, m in seen_labels} == {'gpt-5.5', 'gpt-6.1-sol'}
    md = format_committee_review_md(report)
    assert 'Simulated Program Committee Review' in md
    assert 'accept' in md


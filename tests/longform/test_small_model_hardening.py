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

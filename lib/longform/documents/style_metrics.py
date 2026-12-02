"""Style measurements shared by the paper-style corpus analysis and the lint gate (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

__all__ = ['METRICS', 'check', 'lexical', 'sentences', 'words', 'prose',
           'HEDGES', 'BOOSTERS', 'PROMO']

HEDGES = ('may', 'might', 'could', 'possibly', 'perhaps', 'suggest', 'suggests',
          'appear', 'appears', 'seem', 'seems', 'likely', 'potentially', 'somewhat',
          'relatively', 'presumably', 'arguably', 'probably', 'tend', 'tends',
          'approximately', 'roughly', 'partially', 'unclear', 'speculate')
BOOSTERS = ('clearly', 'significantly', 'substantially', 'dramatically', 'remarkably',
            'consistently', 'strongly', 'drastically', 'considerably', 'greatly',
            'always', 'definitely', 'undoubtedly', 'superior', 'surprisingly',
            'striking', 'strikingly', 'crucially', 'importantly')
PROMO = ('novel', 'sota', 'outperform', 'outperforms', 'outperforming',
         'unprecedented', 'groundbreaking', 'superior', 'first')


def sentences(text: str) -> list[str]:
    return _rb.call('longform_sentences', {'text': text or ''})


def words(text: str) -> list[str]:
    return _rb.call('longform_words', {'text': text or ''})


def lexical(text: str) -> dict:
    raw = _rb.call('longform_lexical', {'text': text or ''})
    return {
        k: (int(v) if k == 'n_words' else (float('nan') if v is None else float(v)))
        for k, v in raw.items()
    }


def contribution_list(text: str) -> int:
    return int(_rb.call('longform_contribution_list', {'text': text or ''}))


def finding_verbs_per_k(text: str) -> float:
    val = _rb.call('longform_finding_verbs_per_k', {'text': text or ''})
    return float('nan') if val is None else float(val)


def prose(latex: str) -> str:
    """Readable prose of a LaTeX section body, as a reader of the PDF sees it."""
    return str(_rb.call('longform_prose', {'latex': latex or ''}))


def _eval_metric(name: str):
    def _fn(text: str) -> float:
        val = _rb.call('longform_evaluate_metric', {'name': name, 'text': text or ''})
        return float('nan') if val is None else float(val)
    return _fn


METRICS = {
    name: _eval_metric(name)
    for name in (
        'words', 'sentences', 'sent_len_mean', 'hedge_per_k', 'booster_per_k',
        'promo_per_k', 'novel_per_k', 'we_per_k', 'passive_per_sent',
        'nominal_per_k', 'number_per_k', 'has_number', 'contribution_list',
        'finding_verbs_per_k',
    )
}


def check(metric: dict, section_text: str, plain: bool = False) -> str | None:
    """None if the section satisfies the metric, else an actionable message."""
    return _rb.call(
        'longform_check_style_metric',
        {'metric': metric, 'section_text': section_text or '', 'plain': bool(plain)},
        sanitize=True,
    )

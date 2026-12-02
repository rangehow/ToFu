"""Ground model-proposed candidates against authoritative arXiv records."""

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

from ..arxiv import _extract_arxiv_id, fetch_arxiv_title, search_arxiv

logger = get_logger(__name__)

_GROUND_ATTEMPT_MULTIPLIER = 2
_GROUND_SEARCH_DEPTH = 5


def _detect_lang(text):
    """Rough UI-language guess for the date-anchor clause: zh if any CJK char."""
    return _rust_call('detect_lang', {'text': text or ''})


def _norm_id(arxiv_id):
    """Strip a version suffix so ``2502.09992v3`` and ``2502.09992`` compare equal."""
    from ..arxiv import normalize_arxiv_id
    return normalize_arxiv_id(arxiv_id)


def _title_tokens(s):
    """Significant lowercase token set of a title (stopwords removed)."""
    return set(_rust_call('title_tokens', {'text': s or ''}))


def _title_grounded(claimed_title, real_title):
    """Is ``real_title`` a plausible match for the model's ``claimed_title``?"""
    return bool(_rust_call(
        'title_grounded',
        {'claimed_title': claimed_title or '', 'real_title': real_title or ''},
    ))


def _card_from_result(result, why='', venue=''):
    """Build a recommend card (search_arxiv result + why/venue annotations)."""
    return _rust_call(
        'card_from_result',
        {
            'result': sanitize_json(dict(result)),
            'why': why or '',
            'venue': venue or '',
        },
    )


def _ground_candidate(cand):
    """Resolve one model-proposed candidate to a REAL arXiv paper, or None."""
    title = (cand.get('title') or '').strip()
    raw_id = cand.get('arxiv_id')
    claimed_id = _extract_arxiv_id(raw_id) if raw_id else None
    why = cand.get('why') or ''
    venue = cand.get('venue') or ''

    results = search_arxiv(title, max_results=_GROUND_SEARCH_DEPTH) if title else []

    if claimed_id:
        for r in results:
            if _norm_id(r.get('arxiv_id')) == _norm_id(claimed_id):
                return _card_from_result(r, why, venue)

    if results and _title_grounded(title, results[0].get('title', '')):
        return _card_from_result(results[0], why, venue)

    if claimed_id:
        real_title = fetch_arxiv_title(claimed_id)
        if real_title:
            logger.debug('[Paper:Recommend] Grounded %s via direct id verify (search missed)',
                         claimed_id)
            return _card_from_result({
                'arxiv_id': claimed_id,
                'title': real_title,
                'authors': [],
                'summary': '',
                'published': '',
                'primary_category': '',
                'pdf_url': f'https://arxiv.org/pdf/{claimed_id}.pdf',
                'abs_url': f'https://arxiv.org/abs/{claimed_id}',
            }, why, venue)

    logger.debug('[Paper:Recommend] Dropped ungrounded candidate: %.120s (claimed id=%s)',
                 title or '(no title)', claimed_id)
    return None


def _ground_correction(correction, seen_ids):
    """Ground the optional correction block."""
    if not isinstance(correction, dict):
        return None
    note = (correction.get('note') or '').strip()
    if not note:
        return None
    out = {'note': note, 'paper': None}
    paper = correction.get('paper')
    if isinstance(paper, dict) and (paper.get('title') or paper.get('arxiv_id')):
        grounded = _ground_candidate(paper)
        if grounded and _norm_id(grounded['arxiv_id']) not in seen_ids:
            out['paper'] = grounded
        elif not grounded:
            logger.debug('[Paper:Recommend] Correction paper failed grounding: %.120s',
                         paper.get('title') or paper.get('arxiv_id') or '(unknown)')
    return out

"""lib/paper/ideate.py — breakthrough-idea discovery + anti-"A+B" gate (R3).

The auto-research recipe's stage 4 (docs/modules/ingest_media.md §3 阶段 4)
and its intellectual core: turn R2's library-verified open-gap map into
**genuinely novel** research ideas, and — the hard part — KILL the "A+B stitching"
ideas that a plain LLM produces by the dozen.

The gate is what makes this not a toy. It runs three passes on every idea, in
cost order (free structural checks first, LLM judging last):

  Gate ① — zero-LLM structural gate (:func:`_structural_gate`)
    Required fields non-empty (linked_gap_id / why_not_AB / core_mechanism /
    falsifiable_prediction / kind), and — the load-bearing rule — the idea's
    ``linked_gap_id`` MUST hit a real ``open_gaps[].id`` from R2. An idea that
    solves no library-verified gap is invalid: it invented its own problem, and
    a problem nobody has is exactly where A+B stitching hides. (Owner pin #2.)

  Gate ② — forced-neighbor-retrieval novelty (:func:`_novelty_prior_set`)
    Owner pin #1: **novelty is measured against a RETRIEVED neighbor set, not
    against what the model chose to cite.** Before judging, we ALWAYS run
    ``search_arxiv`` on a SANITIZED term query (never the mechanism prose —
    that returned 0/25 on-topic neighbours in production and one HTTP 500) and
    pull the top-K into the basis. The retrieved set and the model's
    self-reported prior_art are kept in SEPARATE fields and never merged: they
    have different provenance and different trustworthiness. The judge compares
    the mechanism against the CLOSEST retrieved paper and must label the delta
    mechanism-level vs parameter-level; a parameter-level delta (new dataset /
    new backbone / two modules glued) caps the novelty axis. When retrieval
    yields nothing the basis is ``none`` and the idea CANNOT be accepted — pin
    #1 does not hold, so a rubric score is not evidence of novelty.

  Gate ③ — four-axis rubric (:func:`_score_idea`, mirrors insight `_rubric`)
    novelty / falsifiability / mechanism_depth / value, each 1-5, mean must
    clear ``IDEATE_GATE_THRESHOLD`` (a single tunable constant, initial 4.0 to
    match insight — 宁缺毋滥). Grounding (recommend engine) strips ideas whose
    novelty rests on a hallucinated paper.

Every rejected idea — with its four-axis scores and the reason from EACH gate —
is preserved in the result's ``rejected`` list (and persisted under the
``ideate:<lang>`` report key) so the threshold can be calibrated from real
rejection distributions rather than guessed. (Owner requirement.)

The dispatcher, arXiv search, and title lookup are module dependencies. Tests
replace those exact consumer bindings, keeping the whole gate pipeline offline
without package facades or reflective self-imports.
"""

from __future__ import annotations

from dataclasses import dataclass
from itertools import islice
from typing import Callable, Optional

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

__all__ = [
    'generate_ideas', 'ideate_lang_key', 'IDEATE_GATE_THRESHOLD',
    'IDEATE_NOVELTY_RETRIEVAL_K', 'RUBRIC_AXES',
    '_structural_gate', '_novelty_prior_set', '_ground_idea_prior_art',
]

# ── Tunables (all single named constants — calibrate, never hardcode in logic) ──

# Four-axis mean an idea must clear to survive. 4.0 matches insight's headroom
# gate (宁缺毋滥). A SINGLE constant so the owner can calibrate from the real
# rejection distribution without touching gate logic; tests must NOT hardcode
# this value (they drive scores relative to it).
IDEATE_GATE_THRESHOLD = 4.0

# How many neighbors search_arxiv MUST contribute to the novelty prior set,
# unconditionally, regardless of what the model self-reported. Owner pin #1:
# novelty = f(retrieved set). K>=5.
IDEATE_NOVELTY_RETRIEVAL_K = 5

# Generation divergence — mirror insight's 0.45 (divergent but JSON-safe).
_IDEATE_TEMPERATURE = 0.45
_IDEATE_MAX_TOKENS = 8000
# The open-ended generation/research loop gets a token envelope. Per-idea
# Rubric judging is a judgement, not creative — deterministic.
_RUBRIC_TEMPERATURE = 0.0
_RUBRIC_MAX_TOKENS = 3000
# Self-reported prior art is audit context, never the novelty basis (the forced
# retrieved set owns that). Bound title verification so a malformed model list
# cannot turn one idea into hundreds of sequential arXiv probes.
_MAX_SELF_REPORTED_PRIOR_ART = 20

_IDEATE_LANG_PREFIX = 'ideate'

RUBRIC_AXES = ('novelty', 'falsifiability', 'mechanism_depth', 'value')

# Required non-empty fields on every idea (gate ①).
_REQUIRED_FIELDS = ('title', 'kind', 'linked_gap_id', 'corpus_anchor_id',
                    'corpus_delta', 'core_mechanism', 'novelty_claim',
                    'falsifiable_prediction', 'why_not_AB')
_VALID_KINDS = ('methodology', 'analysis')

#: Synonyms a real model emits for the two frozen kinds. Production evidence
#: (research_7a444f96c65d42b5): one run produced 'Methodology', 'Algorithm',
#: 'Architecture' and 'Novelty' — none of which matched the enum, and ALL SIX
#: ideas died at the structural gate before the novelty retrieval or the rubric
#: ever ran. `kind` picks the R5/R6 template; it is metadata, so it is coerced
#: here, never used to reject. Unmapped values fall back to 'methodology'.
_KIND_SYNONYMS = {
    'methodology': 'methodology', 'method': 'methodology', 'algorithm': 'methodology',
    'architecture': 'methodology', 'model': 'methodology', 'system': 'methodology',
    'technique': 'methodology', 'approach': 'methodology', 'framework': 'methodology',
    'novelty': 'methodology', 'theory': 'methodology',
    'analysis': 'analysis', 'empirical': 'analysis', 'empirical study': 'analysis',
    'study': 'analysis', 'evaluation': 'analysis', 'benchmark': 'analysis',
    'measurement': 'analysis', 'survey': 'analysis',
}
#: What an unmappable kind becomes (the more common template).
_KIND_FALLBACK = 'methodology'

# ── Retrieval-query construction (gate ②'s wire contract) ──────────────────
#
# Production evidence (research_7a444f96c65d42b5): sending `title + the whole
# core_mechanism` — 473-558 chars of prose with `*asterisks*`, commas and
# parentheses — as arXiv's `all:` query returned 0/25 on-topic neighbours
# (gravitational-wave catalogues for KV-cache ideas), the SAME papers in 5 of 6
# ideas, and one HTTP 500 from an unescaped `*`. A long prose query degrades
# `all:` into near-unconstrained matching that just returns the most-cited
# collaboration papers, so the novelty axis became a CONSTANT.

_MAX_RETRIEVAL_QUERY_CHARS = 160
_FALLBACK_QUERY_TERMS = 8
_DOMAIN_TERM_MIN_SHARE = 0.5


def sanitize_retrieval_query(raw, *, max_chars: int = _MAX_RETRIEVAL_QUERY_CHARS) -> str:
    """Make any candidate query safe and useful to send to a search API."""
    return _rust_call(
        'sanitize_retrieval_query',
        {'raw': raw if isinstance(raw, str) else None, 'max_chars': int(max_chars)},
    )


def _fallback_retrieval_query(idea: dict) -> str:
    """Zero-LLM query builder — derives terms from the title."""
    return _rust_call(
        'fallback_retrieval_query',
        {'idea': sanitize_json(idea) if isinstance(idea, dict) else {}},
    )


def build_retrieval_query(idea: dict) -> tuple:
    """Return ``(query, source)`` for one idea's neighbour retrieval."""
    q, src = _rust_call(
        'build_retrieval_query',
        {'idea': sanitize_json(idea) if isinstance(idea, dict) else {}},
    )
    return q, src


def split_identity_domain(queries) -> list:
    """Split each query's terms into identity vs domain across a batch."""
    return _rust_call(
        'split_identity_domain',
        {'queries': [q if isinstance(q, str) else '' for q in queries]},
    )


def assemble_arxiv_query(identity, domain, *, tier: int = 1) -> tuple:
    """Build the arXiv query string; return ``(query, mode)``.

    CONSTRUCTION LIVES IN tofu-search. This is a thin delegation to
    ``tofu_search.search.vertical.arxiv.build_query`` — the three measured
    syntax facts (quoted = exact phrase so novel terms recall zero; identity
    terms must be OR-ed not AND-ed; the domain leg stays a quoted phrase) are
    pinned by executable assertions in that package's
    ``tests/test_arxiv_query_syntax.py``, not by this comment. A comment cannot
    go red; that is exactly why the knowledge moved.

    Kept as a named function (rather than inlined at the call site) because
    three tests drive it directly as the ideate-side contract. It maps our
    ``tier`` (1 = title, 2 = abstract) onto the shared helper's ``field``, and
    re-labels the mode as ``fielded_t1``/``fielded_t2`` because the ladder in
    :func:`_novelty_prior_set` reports WHICH rung produced the basis.

    ``mode``: ``'fielded_t1'`` | ``'fielded_t2'`` | ``'domain'`` | ``'all'``.
    """
    from lib.search.search_runtime import ensure_search_runtime
    ensure_search_runtime()
    from tofu_search.search.vertical import arxiv as _ts

    field = 'ti' if tier <= 1 else 'abs'
    query, mode = _ts.build_query(identity, domain, field=field)
    if mode == 'fielded':
        return query, f'fielded_t{1 if tier <= 1 else 2}'
    if mode == 'domain':
        return query, 'domain'
    # 'terms' (no domain constraint) / 'empty' both read as the flat last rung.
    return query, 'all'


def _normalize_kind(raw) -> tuple:
    """Coerce a free-form ``kind`` into the frozen enum."""
    out, changed = _rust_call('normalize_kind', {'raw': sanitize_json(raw)})
    return out, bool(changed)


_ORIG_NORMALIZE_KIND = _normalize_kind


def ideate_lang_key(lang: str) -> str:
    """Composite ``paper_reports.lang`` key for a persisted ideate pass."""
    return _rust_call('ideate_lang_key', {'lang': lang or ''})


# ── id normalization (shared discipline) ───────────────────────────────────

def _norm_id(arxiv_id) -> str:
    """Strip a version suffix so ``2502.09992v3`` and ``2502.09992`` compare equal."""
    from lib.paper.arxiv import normalize_arxiv_id
    return normalize_arxiv_id(arxiv_id)


# ── Facade seams (monkeypatchable) ─────────────────────────────────────────

def dispatch_stream(*args, **kwargs):
    """Facade → real dispatcher. Patched by tests as ``ideate.dispatch_stream``."""
    from lib.llm_dispatch import dispatch_stream as _ds
    return _ds(*args, **kwargs)


def search_arxiv(query, max_results=10):
    """Facade → FREE-TEXT arXiv search. Patched by tests as ``ideate.search_arxiv``.

    NOT the gate ② seam — that is :func:`ts_search_by_query`. Gate ② has
    identity/domain legs to pass and must never flatten them into a string
    here; see that function's docstring for the regression this split prevents.
    """
    from lib.paper.arxiv import search_arxiv as _sa
    return _sa(query, max_results=max_results)


def ts_search_by_query(identity_terms, domain_terms=None, *, field='ti',
                       max_results=5):
    """Facade → STRUCTURED neighbour retrieval in tofu-search. Patched by tests.

    Gate ② uses this rather than :func:`search_arxiv` because the shared
    vertical is the SINGLE place that turns legs into arXiv syntax. Passing a
    pre-built query through the free-text entry point instead is what made a
    KV-cache idea come back with titanium-alloy papers: the free-text path
    sanitizes its input (correct for terms, destructive for built syntax).

    Returns the shared envelope, whose ``outcome`` separates ``no_matches``
    (asked properly, nothing there → widen the rung) from ``request_failed`` /
    ``unusable_query`` (not evidence about the literature at all).
    """
    from lib.search.search_runtime import ensure_search_runtime
    ensure_search_runtime()
    from tofu_search.search.vertical.arxiv import search_by_query as _sbq
    return _sbq(identity_terms, domain_terms, field=field,
                max_results=max_results)


def fetch_arxiv_title(arxiv_id):
    """Facade → arXiv title verify. Patched by tests as ``ideate.fetch_arxiv_title``."""
    from lib.paper.arxiv import fetch_arxiv_title as _ft
    return _ft(arxiv_id)


# ── Gate ①: zero-LLM structural gate ───────────────────────────────────────

def _structural_gate(idea: dict, valid_gap_ids: set) -> Optional[str]:
    """Return a rejection reason string if the idea fails the structural gate, else None."""
    return _rust_call(
        'structural_gate',
        {
            'idea': sanitize_json(idea),
            'valid_gap_ids': sorted(str(x) for x in (valid_gap_ids or ())),
        },
    )


# ── Gate ②: forced-neighbor-retrieval novelty prior set ────────────────────

def _novelty_prior_set(idea: dict, *, k: int = IDEATE_NOVELTY_RETRIEVAL_K,
                       batch_terms=None, retrieval_cache: Optional[dict] = None,
                       excluded_ids=None) -> dict:
    """Build the neighbor set the novelty judge MUST use (owner pin #1).

    ALWAYS runs ``search_arxiv`` on a SANITIZED term query and takes the top-k
    hits — this is the retrieved evidence the judge compares against, and it is
    kept STRICTLY SEPARATE from the model's self-reported prior_art.

    The two are never merged. Production shipped a ``merged_ids`` union in which
    the model's self-report (up to 257 ids) outnumbered the retrieved set (5) by
    50:1, and that union was what landed in the audit record — so the audit
    claimed a 41-paper basis while the judge actually saw 5 papers. Different
    provenance, different trustworthiness: they stay in different fields.

    When ``batch_terms`` (every idea's sanitized query in this pass) is given,
    the query is FIELDED so ideas that share a domain still retrieve different
    neighbours. Two ideas whose titles both ended in "KV Cache Compression"
    previously got byte-identical neighbour sets, which made the novelty axis a
    constant.

    Degradation chain, each step LOUD (never a silent empty basis):
      title-identity → abstract-identity → domain phrase → flat ``all:`` →
      ``novelty_basis='none'``. Widening the identity leg (rather than dropping
      straight to the flat bag of words) is what keeps a genuinely-new idea from
      reporting a false "no prior art".

    Returns::

        {
          'retrieved': [ {arxiv_id, title, summary}, ... ],  # from search_arxiv
          'retrieved_ids': ['id', ...],                       # the ACTUAL basis
          'self_reported_ids': ['id', ...],                   # idea.prior_art
          'retrieval_query': str,                             # what hit the wire
          'query_source': 'model'|'fallback',
          'query_mode': 'fielded_t1'|'fielded_t2'|'domain'|'all',
          'novelty_basis': 'retrieved'|'none',
        }

    ``novelty_basis='none'`` means the retrieval produced nothing, so pin #1
    cannot hold: the caller MUST NOT accept that idea on a rubric score alone.
    """
    title = (idea.get('title') or '').strip()
    # The ladder planner owns the structured rungs (fielded title → fielded
    # abstract → domain → flat terms). Python keeps the retrieval transport and
    # the exact-cache memo; Rust owns every identity/domain/query decision.
    plan = _rust_call(
        'plan_novelty_retrieval_ladder',
        {
            'idea': sanitize_json(idea),
            'k': int(k),
            'batch_terms': [str(term) for term in (batch_terms or ())],
            'excluded_ids': [str(value) for value in (excluded_ids or ())],
        },
    )
    query_source = plan['query_source']
    max_results = int(plan['max_results'])
    excluded = set(plan['excluded_ids'])
    attempts = [
        (rung['identity_terms'], rung['domain_terms'], rung['field'],
         rung['mode'])
        for rung in (plan.get('attempts') or [])
    ]

    def _search(ident, dom, field):
        """Retrieve via the shared vertical. Returns (papers, outcome)."""
        cache_key = (tuple(ident or ()), tuple(dom or ()), field, max_results)
        if retrieval_cache is not None and cache_key in retrieval_cache:
            cached_papers, cached_outcome, cached_query = retrieval_cache[cache_key]
            return ([dict(row) for row in cached_papers],
                    cached_outcome, cached_query)
        try:
            res = ts_search_by_query(
                ident, dom, field=field, max_results=max_results) or {}
        except Exception as e:
            logger.warning('[Paper:Ideate] novelty retrieval failed for %.60s: %s', title, e)
            return [], 'request_failed', ''
        out = []
        for h in (res.get('papers') or [])[:k]:
            aid = _norm_id(h.get('arxiv_id'))
            if aid:
                out.append({'arxiv_id': aid, 'title': h.get('title') or '',
                            'summary': (h.get('summary') or '')[:400]})
        outcome = res.get('outcome') or ''
        wire_query = res.get('query') or ''
        # A transport failure is transient and must remain retryable. Exact
        # successful/no-match/unusable outcomes are stable for this one run.
        if retrieval_cache is not None and outcome != 'request_failed':
            retrieval_cache[cache_key] = (
                tuple(dict(row) for row in out), outcome, wire_query)
        return out, outcome, wire_query

    rung_results = []
    for ident, dom, field, mode in attempts:
        retrieved, _outcome, wire_query = _search(ident, dom, field)
        rung_results.append(
            {'mode': mode, 'wire_query': wire_query, 'papers': retrieved})
        if any(row['arxiv_id'] not in excluded for row in retrieved):
            break
        # `no_matches` = asked properly, nothing there → widen the rung.
        # `request_failed` / `unusable_query` are NOT evidence about the
        # literature, so they must not be read as "no prior art" either.
        logger.warning('[Paper:Ideate] %s rung retrieved nothing for %.60s '
                       '(outcome=%s query=%r) — widening',
                       mode, title, _outcome, wire_query)

    prior = _rust_call(
        'finalize_novelty_prior_set',
        {
            'idea': sanitize_json(idea),
            'query_source': query_source,
            'k': int(k),
            'excluded_ids': sorted(excluded),
            'rung_results': rung_results,
        },
    )
    query = prior['retrieval_query']
    query_mode = prior['query_mode']
    retrieved_ids = prior['retrieved_ids']
    self_reported = prior['self_reported_ids']
    basis = prior['novelty_basis']
    if not query:
        logger.warning('[Paper:Ideate] no usable retrieval query for %.60s', title)
    if basis == 'none':
        logger.error('[Paper:Ideate] EMPTY novelty basis for %.60s (query=%r source=%s '
                     'mode=%s) — pin #1 cannot hold, this idea is unjudgeable',
                     title, query, query_source, query_mode)
    logger.info('[Paper:Ideate] novelty prior set for %.50s — retrieved=%d self=%d '
                'basis=%s mode=%s query=%r (%s)', title, len(retrieved_ids),
                len(self_reported), basis, query_mode, query, query_source)
    return prior


# ── Gate ②/③: the LLM judge (novelty + four-axis rubric in one dispatch) ────

def _parse_llm_json(content):
    from lib.llm.json_extract import extract_first_json_object
    return extract_first_json_object(content, log_prefix='[Paper:Ideate]', log=logger)


def _coerce_score(v):
    """Clamp a rubric score to an int in [1,5]; None on garbage."""
    return _rust_call('coerce_score', {'value': sanitize_json(v)})


def _judge_system_prompt(lang: str) -> str:
    """Stable rubric prefix shared by every per-idea judge in one run."""
    return _rust_call('judge_system_prompt', {'lang': lang or 'en'})


def _judge_evidence_prompt(idea: dict, prior_set: dict, gap: dict) -> str:
    """Dynamic evidence packet; no rubric policy is repeated in this block."""
    return _rust_call(
        'judge_evidence_prompt',
        {
            'idea': sanitize_json(idea),
            'prior_set': sanitize_json(prior_set),
            'gap': sanitize_json(gap) if gap else None,
        },
    )


def _judge_messages(idea: dict, prior_set: dict, gap: dict, lang: str) -> list:
    """Put immutable policy before per-idea evidence for prompt-cache reuse."""
    return _rust_call(
        'judge_messages',
        {
            'idea': sanitize_json(idea),
            'prior_set': sanitize_json(prior_set),
            'gap': sanitize_json(gap) if gap else None,
            'lang': lang or 'en',
        },
    )


def _score_idea(idea: dict, prior_set: dict, gap: dict, lang: str, *,
                model=None, abort=None, usage_meter=None,
                max_429_attempts: Optional[int] = None, model_budget_admit=None) -> Optional[dict]:
    """Judge one idea: novelty-vs-retrieved + four-axis rubric, one dispatch.

    Returns::
        {'scores': {axis: 1-5}, 'overall': float, 'mechanism_delta': str,
         'closest_neighbor': str, 'justifications': {...}, 'verdict': str,
         'novelty_capped': bool}
    or None on dispatch/parse failure. ``overall`` is recomputed here — never
    trust the model's arithmetic. A parameter-level mechanism_delta forces the
    novelty axis to min(score, 2) (the cap is applied HERE, deterministically,
    not left to the model).
    """
    from lib.agent_loop.agent_loop import AbortSignal
    from lib.llm.llm_errors import AbortedError
    from lib.paper.agent_loop_policy import PAPER_AGENT_ROUTE_MAX_RETRIES

    abort_signal = AbortSignal.from_callback(abort)
    buf = {'content': ''}
    if max_429_attempts is None:
        from runtime_guards import resolve_resource_budget
        max_429_attempts = resolve_resource_budget(
            'TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS', maximum=64)

    def _on_content(t):
        buf['content'] += t

    try:
        from lib.llm.stream_result import require_verified_provider_stream_result
        stream_result = require_verified_provider_stream_result(dispatch_stream(
            _judge_messages(idea, prior_set, gap, lang),
            on_content=_on_content, abort_check=abort_signal.is_set,
            prefer_model=model or None, strict_model=bool(model), capability='text',
            max_tokens=_RUBRIC_MAX_TOKENS, temperature=_RUBRIC_TEMPERATURE,
            thinking_enabled=False,
            max_retries=PAPER_AGENT_ROUTE_MAX_RETRIES,
            max_429_attempts=max_429_attempts,
            log_prefix='[Paper:Ideate:Judge]',
            **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {})),
            context='paper ideate judge')
        msg = stream_result.message
        _usage = stream_result.usage
    except AbortedError:
        raise
    except Exception as e:
        logger.error('[Paper:Ideate] judge dispatch failed: %s', e, exc_info=True)
        return None
    if usage_meter:
        usage_meter.record(_usage)

    content = buf['content'] or (msg.get('content') if isinstance(msg, dict) else '') or ''
    parsed = _parse_llm_json(content)
    if not isinstance(parsed, dict):
        logger.warning('[Paper:Ideate] unparseable judge reply for %.50s', idea.get('title'))
        return None

    scored = _rust_call('score_judge_parsed', {'parsed': sanitize_json(parsed)})
    if not scored:
        logger.warning('[Paper:Ideate] no valid axis scores for %.50s', idea.get('title'))
        return None
    if scored.get('novelty_capped'):
        logger.info('[Paper:Ideate] novelty capped to 2 (parameter-level delta) for %.50s',
                    idea.get('title'))
    return scored


# ── Grounding ──────────────────────────────────────────────────────────────

def _ground_idea_prior_art(idea: dict, *, title_cache: Optional[dict] = None) -> tuple:
    """Ground every arXiv id in the idea's prior_art; return (grounded, dropped).

    Reuses the arXiv seam. An id that cannot be grounded is removed from
    prior_art and counted — an idea whose novelty rests on hallucinated papers
    should not survive on their strength. Mutates ``idea['prior_art']`` in place.
    """
    plan = _rust_call(
        'prepare_prior_art_candidates', {'idea': sanitize_json(idea)})
    candidate_ids = plan.get('candidate_ids') or []
    title_map = {}
    for aid in candidate_ids:
        if title_cache is not None and aid in title_cache:
            title = title_cache[aid]
        else:
            try:
                title = fetch_arxiv_title(aid)
            except Exception as e:
                logger.debug('[Paper:Ideate] grounding lookup failed for %s: %s', aid, e)
                title = ''
            if title_cache is not None:
                title_cache[aid] = title or ''
        title_map[aid] = bool(title)
        if not title:
            logger.debug('[Paper:Ideate] dropped ungrounded prior_art id %s', aid)
    result = _rust_call(
        'prepare_prior_art_candidates',
        {
            'idea': sanitize_json(idea),
            'title_map': title_map,
        },
    )
    idea.update(result.get('idea_patch') or {})
    return result.get('grounded') or [], int(result.get('dropped') or 0)



@dataclass(frozen=True, slots=True)
class _PreparedIdeaJudge:
    """Immutable scheduling record; referenced evidence remains read-only."""

    raw_index: int
    idea: dict
    prior_set: dict
    gap: Optional[dict]
    prior_art_dropped: int


def _score_prepared_ideas(rows: list[_PreparedIdeaJudge], *, lang: str,
                          model=None, abort=None, usage_meter=None, model_budget_admit=None) -> list:
    """Judge every independent row on demand, preserving input order and context."""
    rows = list(rows or [])
    if not rows:
        return []

    from lib.llm_dispatch.conv_affinity import (
        conv_affinity, get_conv_affinity,
    )
    from runtime_guards import resolve_resource_budget

    affinity_key = get_conv_affinity()
    max_429_attempts = resolve_resource_budget(
        'TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS', maximum=64)

    def _one(row: _PreparedIdeaJudge):
        with conv_affinity(affinity_key):
            return _score_idea(
                row.idea, row.prior_set, row.gap, lang, model=model,
                abort=abort, usage_meter=usage_meter,
                max_429_attempts=max_429_attempts,
                **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {}))

    from lib.production.concurrency import owned_results
    from lib.llm.llm_errors import AbortedError
    results = [None] * len(rows)
    failures = {}
    def stopped():
        return bool(failures or (abort is not None and abort()))
    with owned_results(enumerate(rows), lambda item: _one(item[1]),
                       name='research-idea-judge', inherit_context=True,
                       should_stop=stopped) as outcomes:
        for (index, _row), future in outcomes:
            try:
                results[index] = future.result()
            except Exception as exc:
                logger.debug('research idea judge worker failed: %s', exc)
                failures[index] = exc
    if failures:
        raise failures[min(failures)]
    if abort is not None and abort():
        raise AbortedError('research idea judging aborted')
    return results


# ── Generation ─────────────────────────────────────────────────────────────

def _generate_raw_ideas(direction, open_gaps, reader_context, lang, *,
                        n_ideas=6, model=None, abort=None, on_tool_event=None,
                        usage_meter=None, user_id=None, revision_context: Optional[dict] = None, model_budget_admit=None) -> list:
    """Generate raw (un-gated) ideas anchored to R2's open_gaps.

    Single seam tests monkeypatch (``ideate._generate_raw_ideas``) to drive the
    gate pipeline offline. Mirrors insight/survey synthesis with the narrow
    research tool profile."""
    from lib.agent_loop.agent_loop import AbortSignal
    from lib.paper.agent_loop_policy import (
        PAPER_AGENT_ROUTE_MAX_RETRIES,
        run_guarded_paper_agent_loop,
    )
    from lib.paper.agent_usage import PaperAgentUsageMeter
    from lib.paper.prompts import date_anchor_clause
    from lib.paper.tools import (
        PaperToolResultBudgetV2,
        build_research_tool_schemas,
        freeze_paper_tool_epoch,
        make_paper_exec_shim,
        make_research_tool_executor,
    )

    usage_meter = usage_meter or PaperAgentUsageMeter.for_stage(
        'ideate', fallback_model=model or '')
    built = _rust_call(
        'build_ideate_generation_messages',
        {
            'direction': direction,
            'open_gaps': sanitize_json(open_gaps or {}),
            'reader_context': reader_context or '',
            'lang': lang or 'en',
            'n_ideas': int(n_ideas),
            'revision_context': sanitize_json(revision_context),
            'date_anchor': date_anchor_clause(lang),
        },
    )
    messages = built['messages']
    abort_signal = AbortSignal.from_callback(abort)
    paper_tools, paper_contracts = freeze_paper_tool_epoch(
        build_research_tool_schemas(), owner_user_id=user_id)
    _exec_shim = make_paper_exec_shim(
        task_id=built['task_id'],
        abort=abort_signal.is_set, owner_user_id=user_id,
        tool_contract_documents_by_name=paper_contracts)
    _result_budget = PaperToolResultBudgetV2(
        owner_user_id=user_id, model=model or '')
    contracts_by_round = {}
    _round = {'content': ''}
    _last = {'msg': None}

    def _dispatch(rnd, tools):
        from lib.llm.stream_result import ensure_provider_stream_result

        _round['content'] = ''

        def _on_content(t):
            _round['content'] += t

        effective_tools, contracts_by_round[rnd] = freeze_paper_tool_epoch(
            tools, owner_user_id=user_id)
        return ensure_provider_stream_result(dispatch_stream(
            messages, on_content=_on_content,
            abort_check=abort_signal.is_set,
            prefer_model=model or None, strict_model=bool(model),
            capability='text', tools=effective_tools,
            max_tokens=_IDEATE_MAX_TOKENS,
            temperature=_IDEATE_TEMPERATURE,
            thinking_enabled=False,
            max_retries=PAPER_AGENT_ROUTE_MAX_RETRIES,
            log_prefix='[Paper:Ideate]',
            **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {})))

    def _on_round_result(rnd, msg, finish, usage):
        _last['msg'] = msg

    def _begin_tool_round(rnd, msg):
        _round['content'] = ''
        messages.append(msg)

    from lib.paper.tools import execute_paper_tool
    _execute_tool = make_research_tool_executor(
        messages, user_question=built['user_question'], abort_signal=abort_signal,
        result_budget=_result_budget, exec_shim=_exec_shim,
        paper_tool_executor=execute_paper_tool, on_tool_event=on_tool_event,
        log_prefix='[Paper:Ideate]',
        contract_documents_for_round=contracts_by_round.get,
        **({'owner_user_id': user_id, 'model_budget_admit': model_budget_admit}
           if model_budget_admit is not None else {}))

    run_guarded_paper_agent_loop(
        context='Paper Ideate agent',
        usage_meter=usage_meter,
        abort=abort_signal,
        round_tools=paper_tools, dispatch=_dispatch, execute_tool=_execute_tool,
        on_round_result=_on_round_result, on_tool_round=_begin_tool_round,
        on_round_end=_result_budget.finish_round)

    content = _round['content']
    if not content and isinstance(_last['msg'], dict):
        content = _last['msg'].get('content') or ''
    parsed = _parse_llm_json(content)
    extracted = _rust_call(
        'extract_raw_ideas_list', {'parsed': sanitize_json(parsed)})
    if extracted.get('found'):
        return extracted.get('ideas') or []
    logger.warning('[Paper:Ideate] generation produced no idea list')
    return []


def _compact_gaps(open_gaps: dict) -> str:
    """Compact the open_gaps map to just the fields the generator needs."""
    return _rust_call('compact_gaps', {'open_gaps': sanitize_json(open_gaps or {})})


def _excluded_corpus_ids(open_gaps: dict) -> set:
    """Explicit survey exclusions are inspiration, never direct novelty evidence."""
    return set(_rust_call(
        'excluded_corpus_ids',
        {'open_gaps': sanitize_json(open_gaps or {})},
    ))


def _prepare_raw_for_repair(value):
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, dict):
        return {str(k): _prepare_raw_for_repair(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_prepare_raw_for_repair(v) for v in value]
    return type(value).__name__


def _repair_candidate(raw, open_gaps: dict) -> dict:
    """One bounded metadata pass. No fuzzy IDs or inferred semantic gap links."""
    idea = _rust_call(
        'repair_candidate',
        {
            'raw': _prepare_raw_for_repair(raw),
            'open_gaps': sanitize_json(open_gaps or {}),
        },
    )
    if _normalize_kind is not _ORIG_NORMALIZE_KIND and isinstance(raw, dict):
        orig_kind = raw.get('kind')
        new_kind, changed = _normalize_kind(orig_kind)
        idea['kind'] = new_kind
        if not changed:
            idea.pop('kind_normalized', None)
            idea['repair_records'] = [
                rec for rec in (idea.get('repair_records') or [])
                if rec.get('field') != 'kind'
            ]
    return idea


def _valid_gap_ids(open_gaps: dict) -> set:
    """The set of real open_gap ids an idea may link to (gate ① basis)."""
    return set(_rust_call('valid_gap_ids', {'open_gaps': sanitize_json(open_gaps or {})}))


def _gap_by_id(open_gaps: dict, gid: str) -> Optional[dict]:
    return _rust_call(
        'gap_by_id',
        {'open_gaps': sanitize_json(open_gaps or {}), 'gid': gid or ''},
    )


def _ideate_system_prompt(lang: str, n_ideas: int) -> str:
    return _rust_call(
        'ideate_system_prompt',
        {'lang': lang or 'en', 'n_ideas': int(n_ideas)},
    )


_ORIG_STRUCTURAL_GATE = _structural_gate


def _prepare_candidates_python(raw_result, open_gaps, n_ideas, offered_ideas):
    """Monkeypatch-compatible preparation path for patched gate/kind seams.

    The production path uses ``prepare_ideate_candidates_batch``. Tests replace
    ``_structural_gate`` or ``_normalize_kind`` through the module facade (the
    declared parity seam), so when either is replaced the same decisions must
    stay observable in Python. This path owns no policy of its own: every
    branch mirrors the Rust planner.
    """
    raw = list(raw_result[:n_ideas])
    overflow_audit = [
        dict(_repair_candidate(row, open_gaps),
             reject_stage='budget',
             reject_reason='candidate exceeds requested judging budget')
        for row in raw_result[n_ideas:n_ideas + 12]
    ]
    batch_terms = []
    for item in raw:
        if isinstance(item, dict):
            try:
                term, _ = build_retrieval_query(item)
            except Exception as error:
                logger.debug('retrieval-query build for the batch term '
                             'census failed: %s', error)
                term = ''
            if term:
                batch_terms.append(term)
    valid_gaps = _valid_gap_ids(open_gaps)
    excluded_ids = _excluded_corpus_ids(open_gaps)
    rejected_indexed = []
    survivors = []
    for raw_index, raw_idea in enumerate(raw):
        idea = _repair_candidate(raw_idea, open_gaps)
        reason = _structural_gate(idea, valid_gaps)
        if reason:
            rejected_indexed.append({
                'raw_index': raw_index,
                'record': {**idea, 'reject_stage': 'structural',
                           'reject_reason': reason},
            })
            continue
        gap = _gap_by_id(open_gaps, idea.get('linked_gap_id'))
        evidence_ids = {_norm_id(value) for value in
                        ((gap or {}).get('evidence') or [])}
        evidence_ids.discard('')
        anchor_id = _norm_id(idea.get('corpus_anchor_id'))
        if (evidence_ids and anchor_id not in evidence_ids) \
                or anchor_id in excluded_ids:
            reason = (f'corpus_anchor_id {anchor_id!r} is not evidence for '
                      f'linked gap {idea.get("linked_gap_id")!r}')
            rejected_indexed.append({
                'raw_index': raw_index,
                'record': {**idea, 'reject_stage': 'structural',
                           'reject_reason': reason},
            })
            continue
        idea['corpus_anchor_id'] = anchor_id
        survivors.append({'raw_index': raw_index, 'idea': idea, 'gap': gap})
    return {
        'raw_count': len(raw),
        'offered_ideas': offered_ideas,
        'truncated_ideas': max(0, offered_ideas - len(raw)),
        'batch_terms': batch_terms,
        'excluded_ids': sorted(excluded_ids),
        'overflow_audit': overflow_audit,
        'rejected_indexed': rejected_indexed,
        'survivors': survivors,
    }


# ── Public entry ───────────────────────────────────────────────────────────

def generate_ideas(direction: str, open_gaps: dict, *, lang: str = 'en',
                   reader_context: str = '', n_ideas: int = 6,
                   threshold: Optional[float] = None, model: Optional[str] = None,
                   abort: Optional[Callable[[], bool]] = None,
                   on_tool_event: Optional[Callable[[dict], None]] = None,
                   user_id: Optional[int] = None,
                   revision_context: Optional[dict] = None, model_budget_admit=None) -> dict:
    """Generate ideas from R2's open-gap map and run the anti-A+B gate.

    Args:
        direction: the research direction.
        revision_context: optional structured feedback for generation only; never
            replaces the direction used for research identity or tool scope.
        open_gaps: the library-verified gap map from R2 (survey.build_survey's
            ``open_gaps`` — schema_version 1). Its ``open_gaps[].id`` set is the
            basis for the structural gate.
        lang / reader_context / n_ideas / model / abort / on_tool_event: as usual.
        threshold: override IDEATE_GATE_THRESHOLD (calibration only; defaults to
            the module constant).

    Returns:
        {
          'ok': bool,
          'direction': str, 'lang': str,
          'accepted': [ {idea..., 'scores', 'overall', 'mechanism_delta',
                         'closest_neighbor', 'prior_set_ids', ...}, ... ],
          'rejected': [ {idea..., 'reject_stage': 'structural'|'grounding'|'rubric',
                         'reject_reason', 'scores'?, 'overall'?}, ... ],
          'threshold': float,
          'error': str,
        }
    Every rejected idea keeps its scores + the gate that killed it, so the
    threshold can be calibrated from real data.
    """
    if model_budget_admit is not None and not callable(model_budget_admit):
        raise ValueError('model_budget_admit must be callable')
    from lib.research.contracts import normalize_research_idea_count
    from lib.research.telemetry import ResearchUsageMeter

    direction = (direction or '').strip()
    n_ideas = normalize_research_idea_count(n_ideas)
    thr = IDEATE_GATE_THRESHOLD if threshold is None else float(threshold)
    valid_gaps = _valid_gap_ids(open_gaps)
    usage_meter = ResearchUsageMeter('ideate', fallback_model=model or '')
    if not direction:
        return {'ok': False, 'error': 'empty direction', 'direction': '', 'lang': lang,
                'accepted': [], 'rejected': [], 'threshold': thr,
                'usage': usage_meter.snapshot()}
    if not valid_gaps:
        return {'ok': False, 'error': 'open_gaps has no verified gap ids (run survey first)',
                'direction': direction, 'lang': lang, 'accepted': [], 'rejected': [],
                'threshold': thr, 'usage': usage_meter.snapshot()}

    try:
        generation_kwargs = {
            'n_ideas': n_ideas, 'model': model, 'abort': abort,
            'on_tool_event': on_tool_event, 'usage_meter': usage_meter,
        }
        # Compatibility callers that do not persist result artifacts keep the
        # old monkeypatch seam. Production recipes always provide an owner.
        if user_id is not None:
            generation_kwargs['user_id'] = user_id
        if revision_context is not None:
            generation_kwargs['revision_context'] = revision_context
        if model_budget_admit is not None:
            generation_kwargs['model_budget_admit'] = model_budget_admit
        raw_result = _generate_raw_ideas(
            direction, open_gaps, reader_context, lang, **generation_kwargs)
    except Exception as e:
        from lib.agent_core.execution_budget import ModelBudgetAdmissionDenied
        if isinstance(e, ModelBudgetAdmissionDenied):
            raise
        from lib.llm.llm_errors import AbortedError
        if isinstance(e, AbortedError):
            return {'ok': False, 'error': 'aborted', 'direction': direction, 'lang': lang,
                    'accepted': [], 'rejected': [], 'threshold': thr,
                    'usage': usage_meter.snapshot()}
        logger.error('[Paper:Ideate] generation failed: %s', e, exc_info=True)
        return {'ok': False, 'error': f'generation failed: {e}', 'direction': direction,
                'lang': lang, 'accepted': [], 'rejected': [], 'threshold': thr,
                'usage': usage_meter.snapshot()}

    # The requested output count is also the downstream cost ceiling. A model
    # can ignore its prompt and return a much larger list; never fan that excess
    # into title probes, retrievals, and one rubric LLM call per row.
    if isinstance(raw_result, (list, tuple)):
        raw_values = list(raw_result)
    else:
        # Arbitrary iterators keep the historical one-row lookahead.
        raw_values = list(islice(raw_result or (), n_ideas + 1))
    offered_ideas = len(raw_values)
    use_python_gate = (
        _structural_gate is not _ORIG_STRUCTURAL_GATE
        or _normalize_kind is not _ORIG_NORMALIZE_KIND
    )
    if use_python_gate:
        prepared = _prepare_candidates_python(
            raw_values, open_gaps, n_ideas, offered_ideas)
    else:
        prepared = _rust_call(
            'prepare_ideate_candidates_batch',
            {
                'raw_result': sanitize_json(raw_values),
                'open_gaps': sanitize_json(open_gaps or {}),
                'n_ideas': int(n_ideas),
                'offered_ideas': int(offered_ideas),
            },
        )
    raw_count = int(prepared.get('raw_count') or 0)
    truncated_ideas = int(prepared.get('truncated_ideas') or 0)
    if truncated_ideas:
        logger.warning('[Paper:Ideate] model returned %d idea(s), requested %d; '
                       'discarded %d before downstream gates',
                       offered_ideas, n_ideas, truncated_ideas)

    prepared_judges: list[_PreparedIdeaJudge] = []
    # Exact run-local memoization only. These caches are bounded by the request
    # contract/model output and die with the job; no cross-owner state exists.
    _ground_title_cache = {}
    _retrieval_cache = {}
    excluded_ids = set(prepared.get('excluded_ids') or ())
    for survivor in prepared.get('survivors') or ():
        idea = survivor['idea']
        gap = survivor.get('gap')
        _grounded, dropped = _ground_idea_prior_art(
            idea, title_cache=_ground_title_cache)
        # Gate ② — forced-neighbor retrieval prior set
        prior_set = _novelty_prior_set(
            idea, batch_terms=prepared.get('batch_terms'),
            retrieval_cache=_retrieval_cache, excluded_ids=excluded_ids)
        idea['cross_domain_inspiration'] = prior_set.get(
            'cross_domain_inspiration', [])
        prepared_judges.append(_PreparedIdeaJudge(
            raw_index=int(survivor['raw_index']), idea=idea,
            prior_set=prior_set, gap=gap, prior_art_dropped=dropped))

    verdicts = _score_prepared_ideas(
        prepared_judges, lang=lang, model=model, abort=abort,
        usage_meter=usage_meter,
        **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {}))
    prepared_verdicts = [
        {
            'raw_index': prepared_judge.raw_index,
            'idea': prepared_judge.idea,
            'prior_set': prepared_judge.prior_set,
            'gap': prepared_judge.gap,
            'prior_art_dropped': prepared_judge.prior_art_dropped,
            'verdict': verdict,
        }
        for prepared_judge, verdict in zip(prepared_judges, verdicts)
    ]
    out = _rust_call(
        'settle_ideate_verdicts',
        {
            'direction': direction,
            'lang': lang,
            'threshold': thr,
            'raw_count': raw_count,
            'truncated_ideas': truncated_ideas,
            'overflow_audit': prepared.get('overflow_audit') or [],
            'rejected_indexed': prepared.get('rejected_indexed') or [],
            'prepared_verdicts': sanitize_json(prepared_verdicts),
            'usage': usage_meter.snapshot(),
        },
    )
    logger.info('[Paper:Ideate] done — direction=%.60s generated=%d accepted=%d '
                'rejected=%d thr=%.2f', direction, raw_count,
                len(out.get('accepted') or []), len(out.get('rejected') or []), thr)
    for record in out.get('accepted') or ():
        logger.info('[Paper:Ideate] ACCEPT %.50s overall=%.2f',
                    record.get('title'), float(record.get('overall') or 0.0))
    for record in out.get('rejected') or ():
        stage = record.get('reject_stage') or ''
        if stage == 'structural':
            logger.info('[Paper:Ideate] REJECT(structural) %.50s — %s',
                        record.get('title'), record.get('reject_reason') or '')
        elif stage == 'novelty_basis':
            logger.error('[Paper:Ideate] REJECT(novelty_basis) %.50s — empty basis',
                         record.get('title'))
        elif stage == 'rubric':
            logger.info('[Paper:Ideate] REJECT(rubric) %.50s — %s',
                        record.get('title'), record.get('reject_reason') or '')
    if out.get('degraded'):
        logger.error('[Paper:Ideate] DEGRADED — %s',
                     out.get('degraded_reason') or '')

    return out

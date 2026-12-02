"""lib/paper/survey.py — multi-paper fan-in survey + open-gap map (R2).

The auto-research recipe's stage 3 (docs/modules/ingest_media.md §3 阶段 3):
take the local library that ``harvest`` (R1) built and synthesize it into

  1. a human-readable **survey markdown**, and
  2. a machine-readable **``open_gaps.json``** — the FROZEN contract that R3's
     anti-"A+B" novelty gate consumes (schema_version 1, defined in the design
     doc). ``open_gaps[].id`` is R3's handle on "does this idea solve a REAL
     gap", so the shape is locked here and evolves only by version bump.

Three owner-pinned invariants this module enforces
--------------------------------------------------
**Pin #1 — the open-gap map is machine-checked against the local library.**
A zero-LLM structural gate (:func:`_verify_against_library`) walks every arXiv
id the survey cites in ``clusters[].papers`` / ``method_matrix[].paper`` /
``open_gaps[].evidence`` and confirms each resolves to a row in
``paper_library`` (the shelf R1 built). An id that does NOT resolve is STRIPPED
from its entry — this is the recommend grounding gate run in reverse: not
grounding a *new* citation, but verifying that a paper the survey *claims to
cover* is actually in the shelf. If an ``open_gap``'s evidence is stripped
empty, the whole gap is dropped (default posture: a citation to a paper we
never harvested is treated as a model fabrication, not a crawl miss — a real
crawl miss is surfaced separately as ``missing_ids`` for a follow-up harvest,
never silently folded into the gap map R3 trusts).

**Pin #2 — inputs come from the library/reports, never a re-parse.** The survey
feeds the model each paper's ALREADY-GENERATED report (``paper_reports``, zero
cost when present) or, failing that, a truncated slice of ``paper_library``'s
stored ``parsed_text``. It NEVER calls ``parse_pdf`` and NEVER regenerates a
per-paper report. Each paper is capped at ``_SURVEY_PER_PAPER_CHARS`` so N
papers can't blow the context.

**Pin #3 — citations in the prose are audited by the existing tool.** The
survey markdown's inline ``arXiv:<id>`` identifiers go through
``lib.paper.citation_audit.build_citation_audit`` verbatim; a suspicious
(unresolvable) identifier surfaces a citation-integrity card in the result meta.

The dispatcher and tool executor are module dependencies, so tests can replace
the exact consumer bindings without a package facade or import-time registry.
"""

from __future__ import annotations

import hashlib
from typing import Callable, Optional

from lib.identity import require_user_id
from lib.llm.llm_errors import AbortedError
from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json
from lib.paper.contracts import (
    PAPER_FANIN_MAX_PAPERS,
    PAPER_FANIN_MAX_TEXT_CHARS,
    PAPER_SURVEY_MAX_PAPERS,
    PAPER_SURVEY_WORKING_SET_PAPERS,
    PAPER_SURVEY_CONTEXT_CHARS,
    PAPER_SURVEY_EVIDENCE_SPAN_CHARS,
    PAPER_SURVEY_MAX_CLUSTERS,
    PAPER_SURVEY_MAX_GAPS,
    PAPER_SURVEY_MAX_GROUND_PROBES,
    PAPER_SURVEY_MAX_IDS_PER_ENTRY,
    PAPER_SURVEY_MAX_MATRIX_ROWS,
)

logger = get_logger(__name__)

__all__ = [
    'build_survey', 'survey_lang_key', 'OPEN_GAPS_SCHEMA_VERSION',
    '_verify_against_library', '_load_paper_inputs', '_extract_survey_ids',
    '_ensure_open_gap_ids',
]

# The frozen open_gaps.json schema version. R3 reads this; bump (never silently
# reshape) when the contract changes.
OPEN_GAPS_SCHEMA_VERSION = 1

# Per-paper input cap (chars) — keeps N papers inside the context window. A
# report is already distilled, so this is generous; raw parsed_text is the
# fallback and gets the same ceiling.
_SURVEY_PER_PAPER_CHARS = PAPER_FANIN_MAX_TEXT_CHARS

# How many library papers to feed the synthesis at most (a survey of hundreds
# is summarized from the most relevant slice, not the entire shelf).
_SURVEY_MAX_PAPERS = PAPER_SURVEY_MAX_PAPERS

_SURVEY_LANG_PREFIX = 'survey'


def survey_lang_key(lang: str) -> str:
    """Composite ``paper_reports.lang`` key for a persisted survey."""
    return _rust_call('survey_lang_key', {'lang': lang or ''})


# ── id normalization (shared discipline with recommend/_ground) ────────────

def _norm_id(arxiv_id) -> str:
    """Strip a version suffix so ``2502.09992v3`` and ``2502.09992`` compare equal."""
    from lib.paper.arxiv import normalize_arxiv_id
    return normalize_arxiv_id(arxiv_id)


def _ensure_open_gap_ids(gap_map: dict) -> dict:
    """Return a copy whose retained gaps have unique deterministic handles."""
    if not isinstance(gap_map, dict):
        return gap_map
    out = _rust_call('ensure_open_gap_ids', {'gap_map': sanitize_json(gap_map)})
    generated = out.get('generated_gap_ids') or []
    if generated:
        logger.info('[Paper:Survey] synthesized %d missing/duplicate gap handle(s): %s',
                    len(generated), ','.join(generated))
    return out


# ── Input loading (pin #2: reports/library only, never a re-parse) ─────────

def _load_paper_inputs(
    arxiv_ids,
    *,
    lang: str = 'en',
    user_id: int,
    per_paper_chars: int = _SURVEY_PER_PAPER_CHARS,
    max_papers: int = _SURVEY_MAX_PAPERS,
    abort=None,
) -> list:
    """Load existing reports or parsed text without reparsing any PDF."""
    from lib.paper.library_repository import PaperLibraryRepository

    user_id = require_user_id(user_id, context='paper survey input load')
    try:
        paper_limit = max(1, min(int(max_papers), _SURVEY_MAX_PAPERS))
        content_limit = max(1, min(int(per_paper_chars),
                                   _SURVEY_PER_PAPER_CHARS))
    except (TypeError, ValueError, OverflowError) as error:
        logger.warning('[Paper:Survey] invalid input budget: %s', error)
        return []
    requested_ids = []
    requested_seen = set()
    for index, raw in enumerate(arxiv_ids or ()):
        if index >= paper_limit:
            break
        normalized = _norm_id(raw)
        if not normalized or normalized in requested_seen:
            continue
        requested_seen.add(normalized)
        requested_ids.append(normalized)
        if len(requested_ids) >= paper_limit:
            break
    try:
        repository = PaperLibraryRepository(user_id)
        entries = []
        for start in range(0, len(requested_ids), PAPER_FANIN_MAX_PAPERS):
            if abort and abort():
                raise AbortedError('paper survey input load aborted')
            entries.extend(repository.by_arxiv_ids(
                requested_ids[start:start + PAPER_FANIN_MAX_PAPERS],
                max_text_chars=content_limit))
    except AbortedError:
        raise
    except Exception as error:
        logger.error(
            '[Paper:Survey] library input load failed: %s', error,
            exc_info=True,
        )
        return []

    entries_by_arxiv_id = {}
    for entry in entries:
        normalized = _norm_id(entry.arxiv_id)
        if normalized and entry.parsed_text:
            entries_by_arxiv_id.setdefault(normalized, entry)

    output = []
    seen = set()
    for raw in requested_ids:
        normalized = _norm_id(raw)
        if not normalized or normalized in seen:
            continue
        seen.add(normalized)
        if len(output) >= paper_limit:
            logger.info(
                '[Paper:Survey] input cap %d reached', paper_limit)
            break
        entry = entries_by_arxiv_id.get(normalized)
        if entry is None:
            logger.debug(
                '[Paper:Survey] %s not in library — skipped', normalized)
            continue

        # Reports are secondary model claims, never original-source evidence.
        content = entry.parsed_text
        source_kind = 'parsed_text'
        if not content.strip():
            continue
        output.append({
            'arxiv_id': normalized,
            'paper_hash': entry.paper_hash,
            'source_version': entry.arxiv_id,
            'parser_version': entry.parser_version,
            'source_total_chars': entry.parsed_text_length,
            'title': entry.title or f'arXiv:{normalized}',
            'source': source_kind,
            'content': content[:content_limit],
        })

    logger.info(
        '[Paper:Survey] loaded %d paper input(s) — %d reports, %d parsed text',
        len(output),
        sum(1 for paper in output if paper['source'] == 'report'),
        sum(1 for paper in output if paper['source'] == 'parsed_text'),
    )
    return output


# ── The library-verifiable structural gate (pin #1) ────────────────────────

def _library_id_set(candidate_ids=(), *, user_id: int,
                    folder_id: str = '') -> set:
    """Resolve only referenced arXiv ids against one owner's bookshelf."""
    from lib.paper.library_repository import PaperLibraryRepository

    user_id = require_user_id(user_id, context='paper survey library lookup')
    requested_ids = []
    requested_seen = set()
    for index, raw in enumerate(candidate_ids or ()):
        if index >= _SURVEY_MAX_PAPERS:
            break
        normalized = _norm_id(raw)
        if not normalized or normalized in requested_seen:
            continue
        requested_seen.add(normalized)
        requested_ids.append(normalized)
        if len(requested_ids) >= _SURVEY_MAX_PAPERS:
            break
    try:
        repository = PaperLibraryRepository(user_id)
        entries = []
        for start in range(0, len(requested_ids), PAPER_FANIN_MAX_PAPERS):
            entries.extend(repository.by_arxiv_ids(
                requested_ids[start:start + PAPER_FANIN_MAX_PAPERS]))
    except Exception as error:
        logger.error(
            '[Paper:Survey] library id-set query failed: %s',
            error,
            exc_info=True,
        )
        return set()

    ids = set()
    for entry in entries:
        if folder_id and entry.folder_id != folder_id:
            continue
        normalized = _norm_id(entry.arxiv_id)
        if normalized:
            ids.add(normalized)
    return ids


def _tier_ids(id_list, lib_ids: set, stripped: list, tiers: dict,
              ground_fn, ground_cache: dict, ground_state: dict,
              abort_check=None) -> list:
    """Classify each id into library / grounded / hallucinated (R2/R3 seam v2).

    Returns the kept ids (library + grounded). Records:
      * ``stripped`` (list): ids that are hallucinations (not in library, and
        ``ground_fn`` could not confirm them) — removed from the entry.
      * ``tiers`` (dict): id → 'library' | 'grounded' for every KEPT id.
      * ``ground_cache`` (dict): id → bool memo so a repeated id isn't
        re-grounded (one network probe per distinct id per verify pass).

    ``library`` (a pure DB-set hit) is checked first and is free; ``grounded``
    (``ground_fn`` confirms the paper exists) costs one title lookup and is the
    fallback that keeps a real-but-not-yet-harvested citation alive; anything
    else is a fabrication.
    """
    if not isinstance(id_list, (list, tuple)):
        return []
    if len(id_list) > PAPER_SURVEY_MAX_IDS_PER_ENTRY:
        ground_state['references_truncated'] += (
            len(id_list) - PAPER_SURVEY_MAX_IDS_PER_ENTRY)
    kept = []
    for raw in id_list[:PAPER_SURVEY_MAX_IDS_PER_ENTRY]:
        nid = _norm_id(raw)
        if not nid:
            # A dict entry with no salvageable id is an unverifiable CLAIM —
            # record it as stripped rather than silently skipping it.
            if isinstance(raw, dict):
                stripped.append(str(raw)[:80])
            continue
        if nid in lib_ids:
            kept.append(nid)
            tiers[nid] = 'library'
            continue
        # Not in the shelf — is it a real paper (grounded) or a hallucination?
        if nid not in ground_cache:
            if abort_check is not None and abort_check():
                raise AbortedError('paper survey grounding aborted')
            if ground_state['probes'] >= PAPER_SURVEY_MAX_GROUND_PROBES:
                ground_state['probes_suppressed'] += 1
                ground_cache[nid] = False
            else:
                ground_state['probes'] += 1
                try:
                    ground_cache[nid] = (
                        bool(ground_fn(nid)) if ground_fn else False)
                except Exception as error:
                    logger.debug(
                        '[Paper:Survey] grounding probe failed for %s: %s',
                        nid, error)
                    ground_cache[nid] = False
        if ground_cache[nid]:
            kept.append(nid)
            tiers[nid] = 'grounded'
        else:
            stripped.append(nid)
    return kept


def _verify_against_library(gap_map: dict, *, user_id: int,
                            folder_id: str = '', lib_ids: Optional[set] = None,
                            ground_fn=None, abort_check=None) -> dict:
    """Grade every arXiv id in an open-gap map into three tiers (R2/R3 seam v2).

    Walks ``clusters[].papers``, ``method_matrix[].paper``, and
    ``open_gaps[].evidence`` and classifies each id:
      * **library** — in ``paper_library`` (scoped to ``folder_id`` when given):
        the strongest evidence, a paper we actually harvested and read;
      * **grounded** — not in the shelf but ``ground_fn`` (arXiv title lookup)
        confirms it exists: kept, but the id is added to ``missing_ids`` as a
        follow-up-harvest signal;
      * **hallucination** — neither: stripped from the entry.

    Rules:
      * a ``cluster``'s ``papers`` keeps library+grounded ids;
      * a ``method_matrix`` row is dropped only if its paper is a hallucination
        (a real-but-unharvested paper row is kept);
      * an ``open_gap`` is DROPPED only when ALL its evidence is hallucination —
        a gap with any library OR grounded evidence survives. A gap whose kept
        evidence has ZERO ``library`` ids (grounded-only) is flagged
        ``low_confidence=True`` — it rests on papers we have not actually read,
        so R3 must discount it (see ideate).

    Returns a NEW dict with added meta:
      * ``stripped_ids`` — hallucinations removed (replay/debug);
      * ``missing_ids`` — grounded-but-unharvested ids to harvest next;
      * ``verification_budget`` — applied structure/probe ceilings and any
        truncation, so degraded model output remains observable;
      * per-gap: ``evidence_tiers`` / ``library_evidence_count`` /
        ``grounded_evidence_count`` / ``low_confidence``.

    With no ``ground_fn``, all candidates use one bounded batch request. Passing
    a custom function retains the per-id seam used by deterministic tests.
    """
    user_id = require_user_id(user_id, context='paper survey verification')
    if abort_check is not None and abort_check():
        raise AbortedError('paper survey verification aborted')
    if not isinstance(gap_map, dict):
        return {'schema_version': OPEN_GAPS_SCHEMA_VERSION, 'clusters': [],
                'method_matrix': [], 'open_gaps': [], 'stripped_ids': [],
                'missing_ids': []}
    if lib_ids is None:
        lib_ids = _library_id_set(
            _extract_survey_ids(gap_map), user_id=user_id,
            folder_id=folder_id)
    use_batch_grounding = ground_fn is None
    if use_batch_grounding:
        ground_fn = _fetch_arxiv_title

    out = dict(gap_map)
    out['schema_version'] = OPEN_GAPS_SCHEMA_VERSION
    stripped: list = []
    all_tiers: dict = {}      # id → 'library'|'grounded' across the whole map
    ground_cache: dict = {}   # id → bool, one probe per distinct id; bounded by construction (function-local per-run memo)
    ground_state = {
        'probes': 0,
        'probes_suppressed': 0,
        'references_truncated': 0,
        'batches': 0,
    }
    if use_batch_grounding:
        candidates = sorted(
            _extract_survey_ids(gap_map) - set(lib_ids)
        )[:PAPER_SURVEY_MAX_GROUND_PROBES]
        if candidates:
            if abort_check is not None and abort_check():
                raise AbortedError('paper survey grounding aborted')
            ground_state['probes'] = len(candidates)
            ground_state['batches'] = 1
            try:
                batch_titles = _fetch_arxiv_titles(candidates)
            except Exception as error:
                logger.warning(
                    '[Paper:Survey] batch grounding failed for %d id(s): %s',
                    len(candidates), error)
                batch_titles = {}
            if not isinstance(batch_titles, dict):
                batch_titles = {}
            ground_cache.update({
                arxiv_id: bool(batch_titles.get(arxiv_id))
                for arxiv_id in candidates
            })

    # clusters
    raw_clusters = gap_map.get('clusters')
    cluster_rows = raw_clusters if isinstance(raw_clusters, list) else []
    clusters = []
    for c in cluster_rows[:PAPER_SURVEY_MAX_CLUSTERS]:
        if not isinstance(c, dict):
            continue
        c2 = dict(c)
        c2['papers'] = _tier_ids(c.get('papers'), lib_ids, stripped, all_tiers,
                                 ground_fn, ground_cache, ground_state,
                                 abort_check)
        clusters.append(c2)
    out['clusters'] = clusters

    # method_matrix — a row IS a paper; drop only a hallucinated-paper row
    raw_matrix = gap_map.get('method_matrix')
    matrix_rows = raw_matrix if isinstance(raw_matrix, list) else []
    matrix = []
    for m in matrix_rows[:PAPER_SURVEY_MAX_MATRIX_ROWS]:
        if not isinstance(m, dict):
            continue
        kept = _tier_ids([m.get('paper')], lib_ids, stripped, all_tiers,
                         ground_fn, ground_cache, ground_state, abort_check)
        if kept:
            m2 = dict(m)
            m2['paper'] = kept[0]   # normalized bare id (salvaged if dict-shaped)
            matrix.append(m2)
    out['method_matrix'] = matrix

    # open_gaps — drop only when ALL evidence is hallucination; flag low_confidence
    raw_gaps = gap_map.get('open_gaps')
    gap_rows = raw_gaps if isinstance(raw_gaps, list) else []
    gaps = []
    dropped_gaps = 0
    for g in gap_rows[:PAPER_SURVEY_MAX_GAPS]:
        if not isinstance(g, dict):
            continue
        g2 = _normalize_gap(g)
        gap_tiers: dict = {}
        g2['evidence'] = _tier_ids(g.get('evidence'), lib_ids, stripped, gap_tiers,
                                   ground_fn, ground_cache, ground_state,
                                   abort_check)
        if not g2['evidence']:
            dropped_gaps += 1
            logger.info('[Paper:Survey] dropped hallucinated open_gap %s (all evidence '
                        'unresolvable): %.80s', g.get('id', '?'), g.get('gap', ''))
            continue
        lib_n = sum(1 for t in gap_tiers.values() if t == 'library')
        gnd_n = sum(1 for t in gap_tiers.values() if t == 'grounded')
        g2['evidence_tiers'] = {k: gap_tiers[k] for k in
                                {_norm_id(e) for e in g2['evidence']} if k in gap_tiers}
        g2['library_evidence_count'] = lib_n
        g2['grounded_evidence_count'] = gnd_n
        g2['reference_verification'] = {
            'support': 'identity_only',
            'closest_work': 'unverified',
            'counterevidence': 'unverified',
            'note': 'Preserved model claims; source existence does not establish entailment.',
        }
        g2['low_confidence'] = True  # identity verification is not entailment
        all_tiers.update(gap_tiers)
        if g2['low_confidence']:
            logger.info('[Paper:Survey] open_gap %s has unverified entailment '
                        '(%d grounded / %d library): %.60s', g.get('id', '?'),
                        gnd_n, lib_n, g.get('gap', ''))
        gaps.append(g2)
    out['open_gaps'] = gaps
    out = _ensure_open_gap_ids(out)

    # missing_ids = grounded (real but not yet in the shelf) → next harvest;
    # stripped_ids = hallucinations removed.
    missing = sorted({nid for nid, t in all_tiers.items() if t == 'grounded'})
    uniq_stripped = sorted(set(stripped))
    out['stripped_ids'] = uniq_stripped
    out['missing_ids'] = missing
    out['verification_budget'] = {
        'max_clusters': PAPER_SURVEY_MAX_CLUSTERS,
        'max_method_matrix_rows': PAPER_SURVEY_MAX_MATRIX_ROWS,
        'max_open_gaps': PAPER_SURVEY_MAX_GAPS,
        'max_ids_per_entry': PAPER_SURVEY_MAX_IDS_PER_ENTRY,
        'max_ground_probes': PAPER_SURVEY_MAX_GROUND_PROBES,
        'clusters_truncated': max(
            0, len(cluster_rows) - PAPER_SURVEY_MAX_CLUSTERS),
        'method_matrix_rows_truncated': max(
            0, len(matrix_rows) - PAPER_SURVEY_MAX_MATRIX_ROWS),
        'open_gaps_truncated': max(
            0, len(gap_rows) - PAPER_SURVEY_MAX_GAPS),
        'references_truncated': ground_state['references_truncated'],
        'ground_probes': ground_state['probes'],
        'ground_batches': ground_state['batches'],
        'ground_probes_suppressed': ground_state['probes_suppressed'],
    }
    if uniq_stripped or missing:
        logger.warning('[Paper:Survey] library gate — %d hallucination(s) stripped, '
                       '%d grounded-not-harvested → missing_ids, %d gap(s) dropped',
                       len(uniq_stripped), len(missing), dropped_gaps)
    return out


# ── Citation audit passthrough (pin #3) ────────────────────────────────────

def _audit_citations(survey_md: str) -> Optional[dict]:
    """Run the existing citation-hallucination audit on the survey prose.

    Verbatim reuse of ``lib.paper.citation_audit.build_citation_audit`` — returns
    a card payload only when a cited identifier is suspicious, else None."""
    try:
        from lib.paper.citation_audit import build_citation_audit
        return build_citation_audit(survey_md)
    except Exception as e:
        logger.warning('[Paper:Survey] citation audit failed: %s', e)
        return None


# ── LLM synthesis ──────────────────────────────────────────────────────────

def _parse_llm_json(content):
    from lib.llm.json_extract import extract_first_json_object
    return extract_first_json_object(content, log_prefix='[Paper:Survey]', log=logger)


def dispatch_stream(*args, **kwargs):
    """Dispatch one survey round; replace this consumer binding in tests."""
    from lib.llm_dispatch import dispatch_stream as _ds
    return _ds(*args, **kwargs)


def execute_paper_tool(*args, **kwargs):
    """Execute one survey research tool; replace this binding in tests."""
    from lib.paper.tools import execute_paper_tool as _ert
    return _ert(*args, **kwargs)


def _fetch_arxiv_title(arxiv_id):
    """Verify an arXiv title for the grounded-evidence tier.

    Patched by tests as ``survey._fetch_arxiv_title``. Returns '' when the id
    cannot be confirmed to exist (→ that id is a hallucination, stripped)."""
    try:
        from lib.paper.arxiv import fetch_arxiv_title as _ft
        return _ft(arxiv_id) or ''
    except Exception as e:
        logger.debug('[Paper:Survey] grounding title lookup failed for %s: %s', arxiv_id, e)
        return ''


def _fetch_arxiv_titles(arxiv_ids):
    """One-request grounding seam for the default survey verifier."""
    from lib.paper.arxiv import fetch_arxiv_titles_batch
    return fetch_arxiv_titles_batch(arxiv_ids)


def _survey_working_set(paper_inputs, direction, abort=None):
    """Rank bounded stored excerpts locally; never equate selection with full reading."""
    if abort and abort():
        raise AbortedError('paper survey retrieval aborted')
    return _rust_call(
        'survey_working_set',
        {
            'paper_inputs': sanitize_json(list(paper_inputs)),
            'direction': direction or '',
        },
    )


def _normalize_gap(row):
    """One compatibility seam for model field synonyms; uncertainty survives R3."""
    return _rust_call('normalize_gap', {'row': sanitize_json(row)})


def _survey_system_prompt(lang: str) -> str:
    """System prompt for the fan-in survey."""
    return _rust_call('survey_system_prompt', {'lang': lang or 'en'})


# ── Public entry ───────────────────────────────────────────────────────────

def build_survey(direction: str, arxiv_ids, *, lang: str = 'en', user_id: int,
                 folder_id: str = '', model: Optional[str] = None,
                 abort: Optional[Callable[[], bool]] = None,
                 on_tool_event: Optional[Callable[[dict], None]] = None,
                 workdir=None, model_budget_admit=None) -> dict:
    """Produce a fan-in survey + library-verified open-gap map for a direction.

    Args:
        direction: the research direction being surveyed (free text).
        arxiv_ids: the library papers to synthesize (ids harvested in R1).
        lang: 'en' | 'zh' — survey language + the ``paper_reports`` lang used to
            find already-generated per-paper reports.
        user_id: owner scope.
        folder_id: the research task's library folder; scopes the verifiable-id
            set to this shelf when given (else the whole library).
        model / abort / on_tool_event: forwarded to the synthesis loop.

    Returns:
        {
          'ok': bool,
          'direction': str,
          'lang': str,
          'survey_md': str,                 # human-readable survey
          'open_gaps': { ...schema v1... }, # library-gated gap map (R3 input)
          'citation_audit': dict | None,    # suspicious-citation card, if any
          'inputs_used': int,               # papers actually fed to synthesis
          'error': str,                     # set when ok is False
        }
    """
    from lib.research.telemetry import ResearchUsageMeter

    from lib.agent_core.execution_budget import ModelBudgetAdmissionDenied
    if model_budget_admit is not None and not callable(model_budget_admit):
        raise ValueError('model_budget_admit must be callable')
    user_id = require_user_id(user_id, context='paper survey')
    direction = (direction or '').strip()
    usage_meter = ResearchUsageMeter('survey', fallback_model=model or '')
    if not direction:
        return {'ok': False, 'error': 'empty direction', 'direction': '',
                'lang': lang, 'survey_md': '', 'open_gaps': {}, 'citation_audit': None,
                'inputs_used': 0, 'usage': usage_meter.snapshot()}

    try:
        inputs = _load_paper_inputs(arxiv_ids, lang=lang, user_id=user_id, abort=abort)
    except AbortedError:
        return {'ok': False, 'error': 'aborted', 'inputs_used': 0,
                'open_gaps': {}, 'survey_md': '', 'usage': usage_meter.snapshot()}
    if abort and abort():
        return {'ok': False, 'error': 'aborted', 'inputs_used': 0,
                'open_gaps': {}, 'survey_md': '', 'usage': usage_meter.snapshot()}
    if not inputs:
        logger.warning('[Paper:Survey] no library inputs for direction=%.80s (harvest first?)',
                       direction)
        return {'ok': False, 'error': 'no library papers to survey (run harvest first)',
                'direction': direction, 'lang': lang, 'survey_md': '',
                'open_gaps': {}, 'citation_audit': None, 'inputs_used': 0,
                'usage': usage_meter.snapshot()}

    corpus_inputs = inputs
    from lib.research.survey_hierarchy import BoundedCalls, map_reduce
    from lib.research.entailment import assess_gaps
    calls = BoundedCalls(dispatch_stream, _parse_llm_json, usage_meter,
                         direction=direction + '\n' + lang, user_id=user_id,
                         model=model, abort=abort, workdir=workdir,
                         model_budget_admit=model_budget_admit,
                         sources=[(p['arxiv_id'], p.get('source_version'),
                                   p.get('parser_version'),
                                   hashlib.sha256(p['content'].encode()).hexdigest())
                                  for p in corpus_inputs])
    try:
        survey_md, raw_gap_map, inputs, evidence_cards, batch_failures = map_reduce(
            corpus_inputs, direction, calls,
            lambda papers, query: _survey_working_set(papers, query, abort))
    except ModelBudgetAdmissionDenied:
        raise
    except Exception as e:
        if isinstance(e, AbortedError):
            logger.info('[Paper:Survey] aborted during synthesis')
            return {'ok': False, 'error': 'aborted', 'direction': direction, 'lang': lang,
                    'survey_md': '', 'open_gaps': {}, 'citation_audit': None,
                    'inputs_used': len(inputs), 'usage': usage_meter.snapshot()}
        logger.error('[Paper:Survey] synthesis failed: %s', e, exc_info=True)
        return {'ok': False, 'error': f'synthesis failed: {e}', 'direction': direction,
                'lang': lang, 'survey_md': '', 'open_gaps': {}, 'citation_audit': None,
                'inputs_used': len(inputs), 'usage': usage_meter.snapshot(),
                'batch_failures': getattr(e, 'failures', [])}

    # Pin #1 — library-verifiable structural gate (zero LLM).
    # The stage input list is the authoritative corpus. ``paper_library`` has
    # one mutable folder_id per paper, so concurrent/repeated research runs can
    # legitimately move/cache the same row under a different folder between
    # harvest and survey. Re-querying by folder here downgraded papers we had
    # just read to merely "grounded" (and made most gaps low-confidence).
    # Passing the exact loaded ids makes evidence provenance stable under that
    # race and matches the harvest→survey data contract.
    surveyed_ids = {_norm_id(p.get('arxiv_id')) for p in inputs if isinstance(p, dict)}
    surveyed_ids.discard('')
    try:
        gap_map = _verify_against_library(
            raw_gap_map, user_id=user_id, folder_id=folder_id,
            lib_ids=surveyed_ids, abort_check=abort)
    except AbortedError:
        logger.info('[Paper:Survey] aborted during evidence verification')
        return {
            'ok': False, 'error': 'aborted', 'direction': direction,
            'lang': lang, 'survey_md': '', 'open_gaps': {},
            'citation_audit': None, 'inputs_used': len(inputs),
            'usage': usage_meter.snapshot(),
        }
    gap_map.setdefault('schema_version', OPEN_GAPS_SCHEMA_VERSION)
    gap_map['direction'] = direction
    gap_map['lang'] = lang
    gap_map['library_folder_id'] = folder_id
    gap_map['surveyed_count'] = len(inputs)
    gap_map['surveyed_arxiv_ids'] = sorted(surveyed_ids)
    corpus_ids = {_norm_id(p['arxiv_id']) for p in corpus_inputs}
    gap_map['coverage'] = {
        'mode': 'hierarchical_all_admitted_excerpts', 'corpus_count': len(corpus_inputs),
        'complete': len(inputs) == len(corpus_inputs),
        'batch_failures': batch_failures, 'cache_hits': calls.cache_hits,
        'selected_count': len(inputs), 'selected_arxiv_ids': sorted(surveyed_ids),
        'unread_arxiv_ids': sorted(corpus_ids - surveyed_ids),
        'full_papers_read': 0, 'source_prefix_chars': _SURVEY_PER_PAPER_CHARS,
        'max_corpus_papers': PAPER_SURVEY_MAX_PAPERS,
        'max_working_set_papers': PAPER_SURVEY_WORKING_SET_PAPERS,
        'max_context_chars': PAPER_SURVEY_CONTEXT_CHARS,
    }
    gap_map['evidence_cards'] = evidence_cards
    try:
        assess_gaps(gap_map.get('open_gaps', []), evidence_cards,
                    {p['arxiv_id']: p for p in corpus_inputs}, calls)
    except AbortedError:
        return {'ok': False, 'error': 'aborted', 'inputs_used': len(inputs),
                'open_gaps': gap_map, 'survey_md': survey_md, 'usage': usage_meter.snapshot()}
    if batch_failures:
        for gap in gap_map.get('open_gaps', []):
            gap['assessment_incomplete'] = True
            gap['low_confidence'] = True
            if gap.get('status') != 'closed':
                gap['status'] = 'uncertain'
    matrix_ids = {_norm_id(row.get('paper')) for row in
                  (gap_map.get('method_matrix') or []) if isinstance(row, dict)}
    matrix_ids.discard('')
    covered = surveyed_ids & matrix_ids
    gap_map['method_matrix_coverage'] = {
        'covered': len(covered), 'total': len(surveyed_ids),
        'ratio': round(len(covered) / len(surveyed_ids), 3) if surveyed_ids else 0.0,
        'missing_arxiv_ids': sorted(surveyed_ids - covered),
    }

    # Pin #3 — citation audit on the prose.
    audit = _audit_citations(survey_md)

    logger.info('[Paper:Survey] done — direction=%.60s inputs=%d clusters=%d gaps=%d '
                'stripped=%d citation_suspicious=%s', direction, len(inputs),
                len(gap_map.get('clusters', [])), len(gap_map.get('open_gaps', [])),
                len(gap_map.get('stripped_ids', [])),
                bool(audit and audit.get('suspicious')))

    return {'ok': True, 'direction': direction, 'lang': lang, 'survey_md': survey_md,
            'open_gaps': gap_map, 'citation_audit': audit, 'inputs_used': len(inputs),
            'usage': usage_meter.snapshot(), 'error': ''}


def _extract_survey_ids(gap_map: dict) -> set:
    """All version-normalized arXiv ids referenced anywhere in a gap map."""
    if not isinstance(gap_map, dict):
        return set()
    return set(_rust_call('extract_survey_ids', {'gap_map': sanitize_json(gap_map)}))

"""Definition-backfill second pass — CURE the glossary gaps the audit flags.

``terminology_audit`` makes the gap VISIBLE (step 1): it labels the failure with
a warning card. This module CURES it (step 2). When the audit returns gaps, a
bounded, PURE-BODY-CONTEXT LLM call generates definitions for the missing /
dangling terms, and an addendum glossary table is appended to the report — but
ONLY the subset of definitions that PROVABLY close a gap.

"Provably" is the whole point, and it is enforced by a RE-AUDIT GATE, not by
trusting the LLM: after building a candidate addendum we re-run
``build_terminology_audit`` on ``body + addendum`` and keep a proposed row iff

  (a) it removes a real gap (its term was missing, or it was the dangling
      referent of a glossary definition), AND
  (b) it does NOT itself introduce a NEW undefined term (a definition that
      leans on a fresh acronym would trade one gap for another — rejected).

The north star is the report being SELF-CONTAINED, not merely annotated, so a
backfill that ran but did not shrink the gap set is NOT a success — it returns
``''`` and the warning card is retained.

Design (mirrors ``insight_engine`` deliberately — reuse, don't hand-roll):
  * PURE BODY CONTEXT: the terms are used *in the report*, so their definitions
    should be derivable from the report. No agentic search, no ``run_agent_loop``,
    no arXiv grounding, and no pymupdf exposure. Definition calls are a finite
    batch behind the shared production fan-out.
  * temp=0.45 + one repair-reask at temp=0 on strict-JSON parse failure (the
    same reliability recipe the insight pass uses).
  * SEPARATE-KEY persistence (``termfill:<ui>``) + cache-reopen merge, so the
    primary persisted report body is byte-identical whether or not this runs.
  * Flag-gated OFF by default (``TOFU_PAPER_TERMFILL``), skipped in Review Mode,
    fully wrapped so a failure never taints the emitted report.
"""

from __future__ import annotations

import os
import time
import uuid

from lib.llm.llm_json import extract_json
from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json
from lib.paper.report_artifact_keys import termfill_lang_key

from .terminology_audit import audit as _audit_mod
from .terminology_audit.audit import build_terminology_audit

logger = get_logger(__name__)

__all__ = [
    'termfill_globally_disabled',
    'termfill_lang_key',
    'build_backfill_addendum',
    'run_report_termfill',
]

# The addendum header intentionally contains "glossary" so the audit's
# _GLOSSARY_HDR_RE treats it as a glossary section: its rows then count as
# DEFINED (enabling the re-audit to see closed gaps) AND its own cells are NOT
# scanned as body usage (a fresh undefined term in a kept row is caught only via
# the explicit _definition_adds_new_gap check, by design).
_ADDENDUM_HEADER_EN = '## 📖 Added definitions (glossary backfill)'
_ADDENDUM_HEADER_ZH = '## 📖 补充术语定义（术语表补全）'

# Max terms per definition-generation call. Real reports carry 10-50 genuine
# gaps AFTER precision suppression; asking for all of them in ONE strict-JSON
# reply blows the token budget and the reply truncates to unparseable (measured:
# 70-term request → 0 parseable defs, 15-term request → 15 defs). Chunking keeps
# every reply small enough to close cleanly; the re-audit gate then runs ONCE
# over the merged result.
_MAX_TERMS_PER_CALL = 15
_MAX_TERMS = 60


def termfill_globally_disabled() -> bool:
    """Fleet-wide KILL SWITCH for the backfill pass (default: NOT disabled).

    The per-request decision lives in
    ``lib.agent_core.personal_scope.resolve_paper_termfill_enabled`` (interactive
    ON, headless opt-in). This env var is a separate master override so an
    operator can force-DISABLE the feature fleet-wide regardless of that
    resolution — set ``TOFU_PAPER_TERMFILL=0`` (or ``off``/``false``/``no``).
    Absent or any truthy value → NOT disabled (the measured default-on stands).
    """
    return os.environ.get('TOFU_PAPER_TERMFILL', '').strip().lower() in (
        '0', 'off', 'false', 'no')


def _gap_terms(audit: dict) -> set[str]:
    """The set of term keys (upper-cased) the audit wants defined."""
    return set(_rust_call('gap_terms', {'audit': sanitize_json(audit)}))


def _backfill_prompt(report_text: str, gap_terms: list[str], ui_lang: str) -> list[dict]:
    """Build the pure-body-context strict-JSON backfill request."""
    return _rust_call(
        'backfill_prompt',
        {
            'report_text': report_text or '',
            'terms': list(gap_terms),
            'ui_lang': ui_lang,
        },
    )


def _parse_json_obj(text: str) -> dict:
    """Best-effort strict-JSON object extraction (tolerates code fences / prose)."""
    obj = extract_json(text)
    return obj if isinstance(obj, dict) else {}


def _collect_usage(usage_sink, usage):
    """Append a normalized usage dict to the optional sink (design §3.3)."""
    if usage_sink is None or not isinstance(usage, dict):
        return
    try:
        from lib.cost import normalize_usage as _nu
        _n = _nu(usage)
        usage_sink.append({'prompt_tokens': _n['input'],
                           'completion_tokens': _n['output'],
                           'cache_read_tokens': _n['cache_read'],
                           'cache_write_tokens': _n['cache_write'],
                           'reasoning_tokens': _n['thinking']})
    except Exception as e:
        logger.debug('[Paper:TermFill] usage collect failed (non-fatal): %s', e)


def _generate_definitions(report_text, gap_terms, ui_lang, model, dispatch,
                          usage_sink=None, max_429_attempts=None) -> dict:
    """Call the LLM once (temp 0.45) + one repair-reask (temp 0) → {term: def}."""
    messages = _backfill_prompt(report_text, gap_terms, ui_lang)
    try:
        content, _usage = dispatch(messages, max_tokens=1500, temperature=0.45,
                                   prefer_model=model, strict_model=bool(model),
                                   max_retries=2,
                                   max_429_attempts=max_429_attempts,
                                   log_prefix='[Paper:TermFill]')
        _collect_usage(usage_sink, _usage)
    except Exception as e:
        logger.warning('[Paper:TermFill] dispatch failed: %s', e)
        return {}
    obj = _parse_json_obj(content)
    if not obj:
        # One repair re-ask at temp 0 (mirrors the insight pass).
        try:
            content2, _usage2 = dispatch(
                messages + [{'role': 'assistant', 'content': content or ''},
                            {'role': 'user', 'content':
                             'Your reply was not valid JSON. Reply with ONLY the '
                             'JSON object {"TERM": "definition", ...}.'}],
                max_tokens=1500, temperature=0, prefer_model=model,
                strict_model=bool(model), max_retries=2,
                max_429_attempts=max_429_attempts,
                log_prefix='[Paper:TermFill:repair]')
            _collect_usage(usage_sink, _usage2)
            obj = _parse_json_obj(content2)
        except Exception as e:
            logger.warning('[Paper:TermFill] repair re-ask failed: %s', e)
            return {}
    # Normalise: keep str→str, non-empty.
    return {str(k).strip(): str(v).strip()
            for k, v in obj.items() if str(k).strip() and str(v).strip()}


def _generate_definition_chunks(report_text, chunks, ui_lang, model, dispatch,
                                usage_sink=None) -> dict:
    """Generate independent definition chunks on demand with caller context."""
    chunks = [list(chunk) for chunk in chunks if chunk]
    if not chunks:
        return {}
    from runtime_guards import resolve_resource_budget
    max_429_attempts = resolve_resource_budget(
        'TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS', maximum=64)

    def _one(chunk):
        local_usage = []
        definitions = _generate_definitions(
            report_text, chunk, ui_lang, model, dispatch,
            usage_sink=local_usage,
            max_429_attempts=max_429_attempts)
        return definitions, local_usage

    from lib.production.concurrency import owned_results
    results = [None] * len(chunks)
    with owned_results(enumerate(chunks), lambda item: _one(item[1]),
                       name='paper-termfill', inherit_context=True) as outcomes:
        for (index, _chunk), future in outcomes:
            results[index] = future.result()

    offered = {}
    for definitions, local_usage in results:
        offered.update(definitions)
        if usage_sink is not None:
            usage_sink.extend(local_usage)
    return offered


def _definition_adds_new_gap(definition: str, known_terms_ci: set[str]) -> bool:
    """True if ``definition`` leans on an acronym not in ``known_terms_ci``."""
    return bool(_rust_call(
        'definition_adds_new_gap',
        {'definition': definition, 'known_terms_ci': sorted(known_terms_ci)},
    ))


def _keep_gap_closing_rows(report_text: str, offered: dict, audit: dict) -> dict:
    """RE-AUDIT GATE: keep only offered rows that PROVABLY close a gap."""
    if not offered:
        return {}
    payload: dict = {
        'report_text': report_text or '',
        'offered': sanitize_json(offered),
        'audit': sanitize_json(audit),
    }
    if '_WELL_KNOWN_ACRONYMS' in _audit_mod.__dict__:
        payload['well_known_acronyms'] = sorted(_audit_mod.__dict__['_WELL_KNOWN_ACRONYMS'])
    return _rust_call('keep_gap_closing_rows', payload)


def _render_addendum(rows: dict, ui_lang: str) -> str:
    """Render accepted ``{term: definition}`` rows as a glossary-table addendum."""
    if not rows:
        return ''
    return _rust_call('render_addendum', {'rows': sanitize_json(rows), 'ui_lang': ui_lang})


def build_backfill_addendum(report_text, audit, ui_lang='en', *,
                            model=None, dispatch=None, usage_sink=None) -> str:
    """Generate a gap-closing glossary addendum, or ``''`` if none provably closes.

    Args:
        report_text: the finalized report body.
        audit: the ``terminologyAudit`` payload (missing/dangling gaps).
        ui_lang: 'en' or 'zh' — controls the addendum header/columns + prompt.
        model: preferred generation model (optional).
        dispatch: injectable non-streaming dispatcher ``(messages, **kw) ->
            (content, usage)``. Defaults to ``dispatch_chat``; overridden in
            tests. Kept as a parameter so this function is unit-testable offline.

    Returns:
        The addendum Markdown (a ``## 📖 … (glossary backfill)`` section) whose
        rows PROVABLY shrink the audit's gap set, or ``''`` when the LLM produced
        nothing that closes a gap (→ the warning card is retained).
    """
    if not audit:
        return ''
    gap_ci = _gap_terms(audit)
    if not gap_ci:
        return ''
    if dispatch is None:
        from lib.llm_dispatch.api import dispatch_chat as dispatch

    want = _rust_call(
        'select_backfill_terms',
        {'audit': sanitize_json(audit), 'max_terms': _MAX_TERMS},
    )
    if not want:
        return ''
    if len(gap_ci) > len(want):
        logger.warning(
            '[Paper:TermFill] capped %d unique gaps to %d; remaining gaps stay '
            'visible in the terminology warning', len(gap_ci), len(want))

    # Generate in bounded chunks so each strict-JSON reply stays parseable
    # (a single all-terms request truncates to 0 defs on gappy reports), then
    # merge before the single re-audit gate.
    chunks = [want[index:index + _MAX_TERMS_PER_CALL]
              for index in range(0, len(want), _MAX_TERMS_PER_CALL)]
    offered = _generate_definition_chunks(
        report_text, chunks, ui_lang, model, dispatch,
        usage_sink=usage_sink)
    if not offered:
        logger.info('[Paper:TermFill] LLM offered no parseable definitions '
                    '(%d terms across %d chunk(s))', len(want),
                    (len(want) + _MAX_TERMS_PER_CALL - 1) // _MAX_TERMS_PER_CALL)
        return ''

    accepted = _keep_gap_closing_rows(report_text, offered, audit)
    if not accepted:
        logger.info('[Paper:TermFill] no offered definition provably closed a gap — '
                    'dropping addendum (warning card retained)')
        return ''
    logger.info('[Paper:TermFill] accepted %d/%d definitions that close gaps: %s',
                len(accepted), len(offered), ', '.join(accepted))
    return _render_addendum(accepted, ui_lang)


def run_report_termfill(report_md, ui_lang='en', *, phash='', model=None,
                        audit=None, persist=True, dispatch=None,
                        user_id: int) -> dict:
    """Generate → gate → persist the backfill addendum. Best-effort.

    Mirrors ``run_report_insight``: computes the addendum, and on success
    persists it under the SEPARATE ``termfill:<ui>`` key via the production
    write-path ``upsert(db, PAPER_REPORTS, …)`` — never overwriting the report.

    Returns ``{'markdown': str|'' , 'closed': bool, 'usage': dict|None}``.
    """
    result = {'markdown': '', 'closed': False, 'usage': None}
    try:
        if audit is None:
            audit = build_terminology_audit(report_md)
        if not audit:
            return result
        usage_sink = []
        addendum = build_backfill_addendum(report_md, audit, ui_lang,
                                           model=model, dispatch=dispatch,
                                           usage_sink=usage_sink)
        if usage_sink:
            keys = ('prompt_tokens', 'completion_tokens', 'cache_read_tokens',
                    'cache_write_tokens', 'reasoning_tokens')
            result['usage'] = {k: sum(int(u.get(k, 0)) for u in usage_sink)
                               for k in keys}
        if not addendum:
            return result
        result['markdown'] = addendum
        result['closed'] = True
    except Exception as e:
        logger.warning('[Paper:TermFill] run failed (non-fatal) hash=%s: %s', phash, e,
                       exc_info=True)
        return result

    if persist and addendum:
        try:
            from lib.paper.artifact_repository import (
                PaperArtifactRepository,
                PaperReport,
            )
            PaperArtifactRepository(user_id).put_report(
                PaperReport(
                    paper_hash=phash,
                    lang=termfill_lang_key(ui_lang),
                    report=addendum,
                    model=model or '',
                    meta={'kind': 'termfill'},
                    created_at=int(time.time()),
                ),
                command_id=f'paper-termfill:{uuid.uuid4().hex}',
            )
            logger.info('[Paper:TermFill] Persisted addendum — hash=%s key=%s %d chars',
                        phash, termfill_lang_key(ui_lang), len(addendum))
        except Exception as e:
            logger.warning('[Paper:TermFill] persist failed hash=%s: %s', phash, e)
    return result

"""Fixed staged writing pipeline over the production workflow executor (Rust-backed)."""
from __future__ import annotations

import base64
import concurrent.futures
import dataclasses
import hashlib
import itertools
import json
import re
import shutil
import threading
import time
from pathlib import Path

from lib.log import get_logger
from lib.production.stages import Stage
from lib.production.workflows import AgentToolWorkflow, WorkflowNode, run_workflow
from lib.research import _rust_bridge as _rb

from .rules import _read_data_json, rules_for
from .types import document_type

logger = get_logger(__name__)
_MODEL_LOG_LOCK = threading.Lock()
_REPLY_SEQ = itertools.count(1)

__all__ = ['run_document_pipeline', 'STAGE_NAMES', 'BRIEF_FILE', 'DOSSIER_FILE']

BRIEF_FILE = 'document_brief.json'
DOSSIER_FILE = 'dossier.json'
STAGE_NAMES = ('intake', 'dossier', 'evidence', 'novelty', 'outline', 'draft',
               'critique', 'revise', 'render', 'blind', 'deliver')
_DISCOVERY_MAX_RESULTS = 40
_ROLE_STAGE = {'revise': 'submission', 'final': 'submission',
               'rebuttal': 'rebuttal', 'camera_ready': 'camera_ready'}
_COPY_EDIT_ROLES = ('final', 'camera_ready')
_MODEL_STAGE_RETRY = 1


# ── seams ───────────────────────────────────────────────────────────────────

def _llm_chat(messages, **kwargs):
    from lib.llm_dispatch.api import dispatch_chat
    return dispatch_chat(messages, **kwargs)


def _academic_search(query: str) -> tuple[list, list]:
    from lib.paper.arxiv import search_arxiv
    from lib.research.literature import AcademicDiscovery
    discovery = AcademicDiscovery(search_arxiv)
    rows = discovery.search(query, max_results=_DISCOVERY_MAX_RESULTS)
    return rows, discovery.status_snapshot()


def _fetch_kit(edition_id: str, destination: Path) -> dict:
    from .venues import fetch_official_kit
    return fetch_official_kit(edition_id, destination)


def _check_freshness(edition_id: str) -> dict:
    from . import venue_registry
    return venue_registry.check_freshness(venue_registry.edition(edition_id))


def _citation_check(texts: dict, bib_text: str) -> dict:
    from . import references
    return references.check(texts, bib_text)


def _conformance(ctx: dict, build: Path, main: str) -> dict:
    from . import venue_registry
    from .conformance import check_paper
    kit = _art(ctx, 'intake')['kit']
    authors = str(ctx['brief'].get('authors') or '')
    return check_paper(build, main, venue_registry.edition(kit['edition']),
                       stage=kit['stage'], track=kit.get('track') or '',
                       paper_type=kit.get('paper_type'),
                       identities=[name.strip() for name in re.split(r',| and ', authors)],
                       page_limit=_page_limit(ctx),
                       submission_ready=bool(kit.get('submission_ready')),
                       draft_label=kit.get('draft_label') or '',
                       keep=Path(ctx['workdir']) / 'conformance',
                       portfolio_policy=ctx.get('portfolio_policy'),
                       commitment_venue=ctx['brief'].get('commitment_venue'))


# ── helpers ─────────────────────────────────────────────────────────────────

def _digest(value) -> str:
    return str(_rb.call('longform_digest_canonical', {'value': value}, sanitize=True))


def _persist(ctx: dict, name: str, artifact: dict, *, markdown: str = '') -> dict:
    folder = Path(ctx['workdir']) / 'artifacts'
    folder.mkdir(parents=True, exist_ok=True)
    stem = f'{STAGE_NAMES.index(name) + 1:02d}-{name}'
    (folder / f'{stem}.json').write_text(
        json.dumps(artifact, ensure_ascii=False, indent=2), encoding='utf-8')
    if markdown:
        (folder / f'{stem}.md').write_text(markdown, encoding='utf-8')
    return artifact


def _record_model(ctx: dict, role: str, label: str, requested: str, reported: str) -> None:
    path = Path(ctx['workdir']) / 'artifacts' / 'models.json'
    with _MODEL_LOG_LOCK:
        path.parent.mkdir(parents=True, exist_ok=True)
        rows = json.loads(path.read_text(encoding='utf-8')) if path.is_file() else []
        rows.append({'stage_call': label, 'role': role, 'requested': requested or 'routing default',
                     'reported': reported or 'unreported', 'at': time.time()})
        path.write_text(json.dumps(rows, indent=2), encoding='utf-8')


def _chat(ctx: dict, role: str, messages: list, label: str) -> str:
    from lib.http_transport import body_policy
    size = len(json.dumps(messages, ensure_ascii=False).encode('utf-8'))
    if size > body_policy.DEFAULT_BODY_CAP:
        raise RuntimeError(
            f'{label}: the request is {size} bytes, over the model endpoint\'s '
            f'{body_policy.DEFAULT_BODY_CAP}-byte body cap; it was not sent. Cite narrower '
            'spans (dossier source.lines, or facts that state the numbers they use)')
    model = ctx['brief'].get(f'{role}_model') or ''
    content, usage = _llm_chat(
        messages, max_tokens=None, temperature=0, prefer_model=model or None,
        strict_model=bool(model), abort_check=ctx.get('abort_check'),
        log_prefix=f'[Documents:{label}]')
    reported = str((usage or {}).get('model') or '') if isinstance(usage, dict) else ''
    _record_model(ctx, role, label, model, reported)
    if model and reported and reported != model:
        raise RuntimeError(f'{label}: requested {role} model {model!r} but the route '
                           f'answered with {reported!r}; refusing a silent switch')
    if role == 'writer' and reported and reported == ctx['brief'].get('judge_model'):
        raise RuntimeError(f'{label}: the routing default writer is the judge model '
                           f'{reported!r}; name a different writer_model in the brief')
    replies = Path(ctx['workdir']) / 'artifacts' / 'model-replies'
    replies.mkdir(parents=True, exist_ok=True)
    (replies / f'{time.strftime("%Y%m%dT%H%M%S")}-{next(_REPLY_SEQ):04d}-{label.replace(":", "-")}-{role}.txt').write_text(
        content or '', encoding='utf-8')
    if not (content or '').strip():
        reason = (usage or {}).get('finish_reason') if isinstance(usage, dict) else None
        hint = (' — the provider filtered this content; set a writer_model from another '
                'model family in document_brief.json' if reason == 'content_filter' else '')
        raise RuntimeError(f'{model or reported or "routing default"} returned no content '
                           f'for {label} (finish_reason={reason or "unknown"}){hint}')
    return content


def _json_reply(content: str):
    return _rb.call('longform_json_reply', {'content': content or ''})


def _latex_blocks(content: str) -> list[tuple[str, str]]:
    return [(a, b) for a, b in _rb.call('longform_latex_blocks', {'content': content or ''})]


def _record_feedback(ctx: dict, stage: str, errors: list) -> list:
    ctx.setdefault('_feedback', {})[stage] = list(errors)
    return errors


def _stage_feedback(ctx: dict, stage: str) -> list[str]:
    return list((ctx.get('_feedback') or {}).get(stage) or ())


def _art(ctx: dict, name: str) -> dict:
    return ctx['artifacts'][name]


def _usable_facts(ctx: dict) -> list[dict]:
    return [f for f in _art(ctx, 'dossier')['facts'] if f['status'] in ('confirmed', 'sourced')]


def _strengths(ctx: dict) -> dict:
    return {r['claim_id']: r['strength']
            for r in (ctx['artifacts'].get('evidence') or {}).get('rows') or []}


def _page_limit(ctx: dict) -> int:
    kit = (ctx['artifacts'].get('intake') or {}).get('kit') or {}
    return int(ctx['brief'].get('page_limit') or kit.get('page_limit') or 0)


def _draft_mode(ctx: dict) -> bool:
    return bool(ctx['brief'].get('draft'))


def _final(ctx: dict) -> bool:
    return ctx['brief'].get('role') in _COPY_EDIT_ROLES


def _bib_keys(ctx: dict) -> list[str]:
    base = set(_art(ctx, 'dossier')['bib_keys'])
    if _draft_mode(ctx):
        return sorted(base)
    return sorted(base | {r['bib_key'] for r in (ctx['artifacts'].get('novelty') or {}).get('rows') or []})


def _bibliography_text(ctx: dict) -> str:
    return (str((ctx['artifacts'].get('dossier') or {}).get('bib') or '')
            + '\n' + str((ctx['artifacts'].get('novelty') or {}).get('bib') or ''))


def _draft_text(ctx: dict) -> str:
    if '_draft_text' not in ctx:
        from . import existing_draft as ed
        ctx['_draft_text'] = ed.expand(Path(ctx['workdir']) / 'source', _art(ctx, 'intake')['draft']['main'])
    return ctx['_draft_text']


def _draft_macros(ctx: dict) -> dict | None:
    if not _draft_mode(ctx):
        return None
    if '_draft_macros' not in ctx:
        from . import existing_draft as ed
        ctx['_draft_macros'] = ed.macros(_draft_text(ctx))
    return ctx['_draft_macros']


def _reading(ctx: dict, text: str) -> str:
    if not _draft_mode(ctx):
        return text
    from . import existing_draft as ed
    return ed.expand_macros(text, _draft_macros(ctx))


def _draft_reading(ctx: dict) -> str:
    text = _draft_text(ctx)
    start = text.find('\\begin{document}')
    return _reading(ctx, text[start:] if start >= 0 else text)


def _owner_directives(owner_user_id) -> dict:
    if owner_user_id is None:
        return {'items': [], 'reason': 'no owner scope given'}
    try:
        from lib.memory.user_profile._paths import context_path
        from lib.memory.user_profile._render import profile_items
        path = Path(context_path(str(owner_user_id)))
        if not path.is_file():
            return {'items': [], 'reason': 'owner has no My Context document'}
        doc = json.loads(path.read_text(encoding='utf-8'))
        items = profile_items(list(doc.get('items') or []), identity=False)
    except Exception as exc:
        return {'items': [], 'reason': f'My Context unreadable: {type(exc).__name__}'}
    return {'items': [f'When {it["condition"]} → {it["action"]}' if it.get('type') == 'work_rule'
                      else it['text'] for it in items
                      if it.get('type') == 'work_rule' or it.get('text')], 'reason': ''}


# ── intake & dossier ────────────────────────────────────────────────────────

def _venue_terms(brief: dict) -> dict:
    from .venues import venue_terms
    return venue_terms(str(brief.get('venue') or ''), year=brief.get('venue_year'),
                       paper_type=brief.get('paper_type'), track=brief.get('track'),
                       stage=_ROLE_STAGE.get(brief.get('role') or 'revise', 'submission'),
                       draft_on=brief.get('template_draft_on'))


def _snapshot_draft(ctx: dict, kit: dict) -> dict:
    from . import existing_draft as ed
    brief = ctx['brief']
    exclude = tuple(filter(None, [str(brief.get('output_dir') or '').split('/')[0]]))
    files = ed.snapshot(Path(ctx['paper_dir']), Path(ctx['workdir']) / 'source', exclude=exclude)
    stale = sorted(rel for rel, dig in files.items()
                   if Path(rel).name in kit.get('files', {}) and kit['files'][Path(rel).name] != dig)
    return {'main': brief['draft'].get('main') or 'main.tex', 'files': files,
            'stale_template_files': stale,
            'pdf': brief['draft'].get('pdf') or brief.get('previous_pdf') or ''}


def _run_intake(ctx: dict) -> dict:
    paper_dir = Path(ctx['paper_dir'])
    brief = json.loads((paper_dir / BRIEF_FILE).read_text(encoding='utf-8'))
    brief.update(ctx.get('brief_overrides') or {})
    ctx['brief'] = brief
    doc_type = document_type(str(brief.get('type') or ''))
    kit_dir = Path(ctx['workdir']) / 'kit'
    if kit_dir.exists():
        shutil.rmtree(kit_dir)
    if doc_type.needs_venue:
        try:
            terms = _venue_terms(brief)
            kit = _fetch_kit(terms['edition'], kit_dir)
            kit.update(terms)
            kit['freshness'] = _check_freshness(terms['edition'])
        except ValueError as exc:
            kit = {'refused': str(exc), 'files': {}}
    else:
        kit = _rb.call('longform_pipeline_copy_non_venue_kit', {
            'paper_dir': str(paper_dir), 'kit_dir': str(kit_dir),
            'brief': brief, 'fetched_at': time.time()}, sanitize=True)
    from .portfolio_policy import assess
    portfolio = assess(ctx.get('portfolio_policy'), str(brief.get('venue') or ''),
                       commitment_venue=brief.get('commitment_venue'),
                       paper_type=brief.get('paper_type'))
    if doc_type.needs_venue and not portfolio['submission_ready']:
        kit['submission_ready'] = False
    res = _rb.call('longform_pipeline_intake_finalize', {
        'brief': brief, 'kit': kit, 'owner_directives': _owner_directives(ctx.get('owner_user_id')),
        'portfolio': portfolio, 'run_started': float(ctx['run_started']),
        'draft': _snapshot_draft(ctx, kit) if brief.get('draft') else None,
        'doc_type_name': doc_type.name, 'data_rules': _read_data_json()}, sanitize=True)
    return _persist(ctx, 'intake', res['artifact'], markdown=res['markdown'])


def _gate_intake(ctx: dict, art: dict) -> list:
    from . import venue_registry
    return _rb.call('longform_pipeline_gate_intake', {
        'paper_dir': str(ctx['paper_dir']), 'workdir': str(ctx['workdir']),
        'art': art, 'catalogue': venue_registry.load_catalogue()}, sanitize=True)


def _freshness_errors(kit: dict) -> list:
    return _rb.call('longform_freshness_errors', {'kit': kit}, sanitize=True)


def _run_dossier(ctx: dict) -> dict:
    res = _rb.call('longform_pipeline_run_dossier', {
        'paper_dir': str(ctx['paper_dir']), 'workdir': str(ctx['workdir']),
        'draft': (ctx['artifacts'].get('intake') or {}).get('draft'),
        'draft_mode': _draft_mode(ctx)}, sanitize=True)
    return _persist(ctx, 'dossier', res['artifact'], markdown=res['markdown'])


def _gate_dossier(ctx: dict, art: dict) -> list:
    return _rb.call('longform_gate_dossier_core', {
        'paper_dir': str(ctx['paper_dir']), 'brief_type': str(ctx['brief']['type']),
        'draft_mode': _draft_mode(ctx), 'art': art}, sanitize=True)


# ── evidence & novelty ──────────────────────────────────────────────────────

def _evidence_material(ctx: dict, refs: list) -> list[dict]:
    return _rb.call('longform_pipeline_evidence_material', {
        'paper_dir': str(ctx['paper_dir']), 'dossier': _art(ctx, 'dossier'),
        'refs': list(refs)}, sanitize=True)


def _run_evidence(ctx: dict) -> dict:
    doc_type = ctx['doc_type']
    if not doc_type.evidence_audit:
        return _persist(ctx, 'evidence', {'applies': False, 'rows': [], 'requests': [],
                                          'reason': f'{doc_type.name} has no evidence audit'})
    prep = _rb.call('longform_pipeline_prepare_evidence', {
        'paper_dir': str(ctx['paper_dir']), 'dossier': _art(ctx, 'dossier'),
        'feedback': _stage_feedback(ctx, 'evidence'), 'draft_mode': _draft_mode(ctx),
        'draft_reading': _draft_reading(ctx) if _draft_mode(ctx) else ''}, sanitize=True)
    judged = (_json_reply(_chat(ctx, 'judge', [{'role': 'user', 'content': prep['prompt']}], 'evidence'))
              if prep['to_judge'] else None)
    draft_reply = (_json_reply(_chat(ctx, 'judge', [{'role': 'user', 'content': prep['draft_prompt']}], 'evidence-draft'))
                   if _draft_mode(ctx) else None)
    res = _rb.call('longform_pipeline_finalize_evidence', {
        'to_judge': prep['to_judge'], 'judged_reply': judged, 'draft_reply': draft_reply,
        'lead': ctx['brief'].get('project_lead') or ''}, sanitize=True)
    folder = Path(ctx['workdir']) / 'artifacts'
    folder.mkdir(parents=True, exist_ok=True)
    (folder / 'experiment_requests.json').write_text(
        json.dumps(res['experiment_requests'], ensure_ascii=False, indent=2), encoding='utf-8')
    return _persist(ctx, 'evidence', res['artifact'], markdown=res['markdown'])


def _gate_evidence(ctx: dict, art: dict) -> list:
    if not art.get('applies'):
        return []
    errors = _rb.call('longform_gate_evidence_core', {
        'usable_claim_ids': [f['id'] for f in _usable_facts(ctx) if f.get('kind') in ('claim', 'contribution')],
        'draft_mode': _draft_mode(ctx),
        'draft_views': [_reading(ctx, _draft_text(ctx)), _draft_text(ctx)] if _draft_mode(ctx) else [],
        'art': art}, sanitize=True)
    return _record_feedback(ctx, 'evidence', errors)


def _canonical_bib_key(record: dict | None, used: set[str], fallback_cid: str) -> str:
    key = str(_rb.call('longform_canonical_bib_key', {
        'record': record, 'used': list(used), 'fallback_cid': fallback_cid}, sanitize=True))
    used.add(key)
    return key


def _run_novelty(ctx: dict) -> dict:
    doc_type = ctx['doc_type']
    if not doc_type.novelty_positioning:
        return _persist(ctx, 'novelty', {'applies': False, 'rows': [], 'candidates': [],
                                         'reason': f'{doc_type.name} needs no positioning'})
    brief = ctx['brief']
    search_results = []
    for query in [brief['topic']] + list(brief.get('novelty_queries') or []):
        rows, status = _academic_search(query)
        search_results.append({'query': query, 'rows': rows, 'sources': status})
    prep = _rb.call('longform_pipeline_prepare_novelty', {
        'brief': brief, 'search_results': search_results, 'usable_facts': _usable_facts(ctx),
        'evidence_rows': (ctx['artifacts'].get('evidence') or {}).get('rows') or [],
        'strengths': _strengths(ctx), 'feedback': _stage_feedback(ctx, 'novelty')}, sanitize=True)
    reply = (_json_reply(_chat(ctx, 'judge', [{'role': 'user', 'content': prep['prompt']}], 'novelty'))
             if prep['candidates'] else None)
    res = _rb.call('longform_pipeline_finalize_novelty', {
        'statuses': prep['statuses'], 'candidates': prep['candidates'], 'digest': prep['digest'],
        'reply': reply, 'used_bib_keys': list((ctx['artifacts'].get('dossier') or {}).get('bib_keys') or ())},
        sanitize=True)
    return _persist(ctx, 'novelty', res['artifact'], markdown=res['markdown'])


def _gate_novelty(ctx: dict, art: dict) -> list:
    if not art.get('applies'):
        return []
    return _record_feedback(ctx, 'novelty', _rb.call(
        'longform_gate_novelty_core', {'strengths': _strengths(ctx), 'art': art}, sanitize=True))


# ── outline & draft ─────────────────────────────────────────────────────────

def _writer_context(ctx: dict) -> str:
    return str(_rb.call('longform_writer_context', {
        'doc_type_name': ctx['doc_type'].name, 'brief': ctx['brief'], 'page_limit': _page_limit(ctx),
        'draft_mode': _draft_mode(ctx), 'usable_facts': _usable_facts(ctx),
        'strengths': _strengths(ctx), 'data_rules': _read_data_json(),
        'directives': list(((ctx['artifacts'].get('intake') or {}).get('owner_directives') or {}).get('items') or ()),
        'figures': _art(ctx, 'dossier')['figures'],
        'novelty_rows': list((ctx['artifacts'].get('novelty') or {}).get('rows') or ()),
        'bib_keys': _bib_keys(ctx)}, sanitize=True))


def _run_outline(ctx: dict) -> dict:
    draft_mode = _draft_mode(ctx)
    prep = _rb.call('longform_pipeline_outline_prompt', {
        'draft_mode': draft_mode, 'doc_type_name': ctx['doc_type'].name,
        'writer_context': '' if draft_mode else _writer_context(ctx),
        'draft_text': _draft_text(ctx) if draft_mode else '',
        'draft_reading': _draft_reading(ctx) if draft_mode else '',
        'feedback': _stage_feedback(ctx, 'outline')}, sanitize=True)
    reply = _json_reply(_chat(ctx, 'writer', [{'role': 'user', 'content': prep['prompt']}], 'outline'))
    res = _rb.call('longform_pipeline_finalize_outline', {
        'draft_mode': draft_mode, 'existing_rows': prep['existing_rows'], 'reply': reply}, sanitize=True)
    return _persist(ctx, 'outline', res['artifact'], markdown=res['markdown'])


def _gate_outline(ctx: dict, art: dict) -> list:
    return _record_feedback(ctx, 'outline', _rb.call('longform_gate_outline_core', {
        'doc_type_name': ctx['doc_type'].name, 'dossier': _art(ctx, 'dossier'),
        'strengths': _strengths(ctx), 'art': art}, sanitize=True))


def _provenance_sources(ctx: dict) -> dict:
    return _rb.call('longform_pipeline_provenance_sources', {
        'paper_dir': str(ctx['paper_dir']), 'draft_mode': _draft_mode(ctx),
        'draft_files': (ctx['artifacts'].get('draft') or {}).get('files') if _draft_mode(ctx) else None,
        'draft_text': _draft_text(ctx) if _draft_mode(ctx) else '',
        'dossier': _art(ctx, 'dossier')}, sanitize=True)


def _provenance_pool(ctx: dict):
    from .provenance import SourcePool
    key = (_draft_mode(ctx), bool(ctx['artifacts'].get('novelty')))
    if ctx.get('_provenance_pool_key') != key:
        ctx['_provenance_pool'] = SourcePool(_provenance_sources(ctx), _bib_keys(ctx))
        ctx['_provenance_pool_key'] = key
    return ctx['_provenance_pool']


def _section_check(ctx: dict, section_id: str, text: str, *, fragment: bool = False) -> list[str]:
    return _rb.call('longform_section_check', {
        'pool_handle': _provenance_pool(ctx)._handle, 'doc_type_name': ctx['doc_type'].name,
        'data_rules': _read_data_json(), 'section_id': section_id, 'text': text or '',
        'bib_keys': _bib_keys(ctx),
        'dossier_fact_ids': [str(f.get('id') or '') for f in _art(ctx, 'dossier')['facts']],
        'fragment': bool(fragment)}, sanitize=True)


def _reference_check(ctx: dict, sections: dict) -> list[str]:
    return _rb.call('longform_pipeline_reference_check', {
        'sections': sections, 'figures': _art(ctx, 'dossier')['figures'],
        'draft_mode': _draft_mode(ctx),
        'draft_text': _draft_text(ctx) if _draft_mode(ctx) else ''}, sanitize=True)


def _packages(ctx: dict) -> str:
    return str(_rb.call('longform_pipeline_packages', {
        'draft_mode': _draft_mode(ctx),
        'draft_text': _draft_text(ctx) if _draft_mode(ctx) else '',
        'needs_venue': bool(ctx['doc_type'].needs_venue),
        'venue_name': str(ctx['brief'].get('venue') or ''),
        'kit': _art(ctx, 'intake')['kit'] if ctx['doc_type'].needs_venue and not _draft_mode(ctx) else {}},
        sanitize=True))


def _strip_leading_section_heading(text: str) -> str:
    return str(_rb.call('longform_strip_leading_section_heading', {'text': text or ''}))


def _draft_one_section(ctx: dict, prefix: str, row: dict, own_feedback: list[str]) -> str:
    sid = row['id']
    prompt = str(_rb.call('longform_pipeline_draft_prompt', {
        'doc_type_name': ctx['doc_type'].name, 'prefix': prefix, 'outline': _art(ctx, 'outline'),
        'row': row, 'packages': _packages(ctx), 'page_limit': _page_limit(ctx),
        'own_feedback': own_feedback}, sanitize=True))
    blocks = _latex_blocks(_chat(ctx, 'writer', [{'role': 'user', 'content': prompt}], f'draft:{sid}'))
    body = _strip_leading_section_heading(blocks[0][1]) if blocks else ''
    problems = _section_check(ctx, sid, body) if body.strip() else [f'section {sid!r} is empty']
    if problems and body.strip():
        fix_prompt = str(_rb.call('longform_pipeline_draft_fix_prompt', {
            'prefix': prefix, 'sid': sid, 'title': str(row.get('title') or ''),
            'body': body, 'problems': problems}, sanitize=True))
        rep_blocks = _latex_blocks(_chat(ctx, 'writer', [{'role': 'user', 'content': fix_prompt}], f'draft-fix:{sid}'))
        repaired = _strip_leading_section_heading(rep_blocks[0][1]) if rep_blocks else ''
        if repaired.strip() and len(_section_check(ctx, sid, repaired)) < len(problems):
            body = repaired
    return body


def _run_draft_existing(ctx: dict) -> dict:
    res = _rb.call('longform_pipeline_run_draft_existing', {
        'workdir': str(ctx['workdir']), 'doc_type_name': ctx['doc_type'].name,
        'data_rules': _read_data_json(), 'draft_text': _draft_text(ctx)}, sanitize=True)
    return _persist(ctx, 'draft', res['artifact'], markdown=res['markdown'])


def _run_parallel_sections(ctx: dict, items: list, worker) -> dict:
    if not items:
        return {}
    first_key, *first_args = items[0]
    out = {first_key: worker(first_key, *first_args)}
    rest = items[1:]
    if len(rest) == 1:
        k, *a = rest[0]
        out[k] = worker(k, *a)
    elif rest:
        _provenance_pool(ctx)
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(rest)) as pool:
            futs = {k: pool.submit(worker, k, *a) for k, *a in rest}
            for k, *_ in rest:
                out[k] = futs[k].result()
    return out


def _run_draft(ctx: dict) -> dict:
    if _draft_mode(ctx):
        return _run_draft_existing(ctx)
    prefix = _writer_context(ctx)
    feedback = _stage_feedback(ctx, 'draft')
    previous = ctx.get('_draft_attempt') or {}
    outline_rows = list(_art(ctx, 'outline')['sections'])
    sections, to_write = {}, []
    for row in outline_rows:
        sid = row['id']
        own = [item for item in feedback if f"'{sid}'" in item]
        if previous.get(sid) is not None and feedback and not own:
            sections[sid] = previous[sid]
        else:
            to_write.append((sid, row, own))
    sections.update(_run_parallel_sections(
        ctx, to_write, lambda _sid, row, own: _draft_one_section(ctx, prefix, row, own)))
    ordered = {row['id']: sections[row['id']] for row in outline_rows if row['id'] in sections}
    ctx['_draft_attempt'] = ordered
    md = '\n\n'.join(f'%% ===== {sid} =====\n{text}' for sid, text in ordered.items())
    return _persist(ctx, 'draft', {'sections': ordered}, markdown=md)


def _sections_errors(ctx: dict, sections: dict) -> list[str]:
    return _rb.call('longform_pipeline_sections_errors', {
        'pool_handle': _provenance_pool(ctx)._handle, 'doc_type_name': ctx['doc_type'].name,
        'data_rules': _read_data_json(), 'sections': sections, 'bib_keys': _bib_keys(ctx),
        'dossier_fact_ids': [str(f.get('id') or '') for f in _art(ctx, 'dossier')['facts']],
        'figures': _art(ctx, 'dossier')['figures'], 'draft_mode': _draft_mode(ctx),
        'draft_text': _draft_text(ctx) if _draft_mode(ctx) else ''}, sanitize=True)


def _gate_draft(ctx: dict, art: dict) -> list:
    if art.get('existing'):
        return [] if art['sections'] and art['files'] else ['the existing draft imported empty']
    return _record_feedback(ctx, 'draft', _sections_errors(ctx, art['sections']))


# ── critique & revise ───────────────────────────────────────────────────────

def _checklist(ctx: dict) -> tuple:
    return tuple(r for r in rules_for(ctx['doc_type'].name) if r.kind == 'checklist')


def _submission_text(ctx: dict, sections: dict) -> str:
    from lib.paper import citations
    bib_text = _bibliography_text(ctx)
    bib_entries = citations.collect_entries(bib_text) if bib_text.strip() else []
    return str(_rb.call('longform_pipeline_submission_text', {
        'title': str(ctx['brief']['title']),
        'outline_sections': _art(ctx, 'outline')['sections'],
        'figures': _art(ctx, 'dossier')['figures'], 'sections': sections,
        'draft_mode': _draft_mode(ctx), 'draft_macros': _draft_macros(ctx),
        'bib_entries': bib_entries}, sanitize=True))


def _critique_sections(ctx: dict, sections: dict, *, label: str = 'critique'):
    from .review import parse_review, prompt_digest, review_messages, review_verdict
    doc_type, checklist = ctx['doc_type'], _checklist(ctx)
    messages = review_messages(doc_type, venue=ctx['brief'].get('venue') or doc_type.name,
                               text=_submission_text(ctx, sections),
                               checklist=checklist, section_ids=tuple(sections))
    review, errors = parse_review(_chat(ctx, 'judge', messages, label), doc_type,
                                  checklist=checklist, section_ids=tuple(sections))
    verdict = (review_verdict(review['overall'], judge_model=ctx['brief']['judge_model'],
                              digest=prompt_digest(doc_type, checklist)) if not errors else {})
    return review, errors, verdict


def _review_badness(review: dict) -> tuple[int, int, int, int]:
    a, b, c, d = _rb.call('longform_review_badness', {'review': review}, sanitize=True)
    return int(a), int(b), int(c), int(d)


def _run_critique(ctx: dict) -> dict:
    review, errors, verdict = _critique_sections(ctx, _art(ctx, 'draft')['sections'], label='critique')
    md = str(_rb.call('longform_pipeline_critique_markdown', {
        'judge_model': str(ctx['brief']['judge_model']), 'review': review, 'verdict': verdict},
        sanitize=True))
    return _persist(ctx, 'critique', {'review': review, 'structural_errors': errors,
                                      'verdict': verdict, 'judge_model': ctx['brief']['judge_model']},
                    markdown=md)


def _gate_critique(ctx: dict, art: dict) -> list:
    return list(art['structural_errors'])


def _image_part(path: Path) -> dict:
    mime = 'image/jpeg' if path.suffix.lower() in ('.jpg', '.jpeg') else 'image/png'
    return {'type': 'image_url', 'image_url': {
        'url': f'data:{mime};base64,{base64.b64encode(path.read_bytes()).decode("ascii")}'}}


def _judge_pair(ctx: dict, label: str):
    from lib.production.critic import critic_prompt, parse_critic_choice
    meta = _rb.call('longform_pipeline_judge_instruction', {
        'doc_type_name': ctx['doc_type'].name, 'brief': ctx['brief'],
        'page_limit': _page_limit(ctx)}, sanitize=True)
    instruction, keys = str(meta['instruction']), tuple(meta['keys'])

    def judge(pair):
        images = [list(c.get('images') or []) for c in pair]
        digests = [{**{k: v for k, v in c.items() if k != 'images'},
                    **({'images': f'{len(paths)} rendered image(s), shown below as Candidate {i}'}
                       if paths else {})}
                   for i, (c, paths) in enumerate(zip(pair, images), 1)]
        prompt = critic_prompt(instruction, keys, digests, digest_chars=None)
        message: object = prompt
        if any(images):
            message = [{'type': 'text', 'text': prompt}]
            for i, paths in enumerate(images, 1):
                message.append({'type': 'text', 'text': f'Candidate {i}:'})
                message += [_image_part(Path(path)) for path in paths]
        content = _chat(ctx, 'judge', [{'role': 'user', 'content': message}], label)
        winner, reason, scores = parse_critic_choice(
            content, 2, label=label, default_reason='judge preferred this version')
        totals = [sum(v for k, v in (row or {}).items() if k in keys and isinstance(v, int))
                  for row in (scores if len(scores) == 2 else [{}, {}])]
        if totals[0] != totals[1]:
            winner = 0 if totals[0] > totals[1] else 1
        return winner, reason, scores
    return judge


def _apply_checked_edits(ctx: dict, files: dict, proposals: list[tuple[str, dict]], *,
                         copy_edit: bool = False):
    res = _rb.call('longform_pipeline_apply_checked_edits', {
        'pool_handle': _provenance_pool(ctx)._handle, 'doc_type_name': ctx['doc_type'].name,
        'data_rules': _read_data_json(), 'bib_keys': _bib_keys(ctx),
        'dossier_fact_ids': [str(f.get('id') or '') for f in _art(ctx, 'dossier')['facts']],
        'figures': _art(ctx, 'dossier')['figures'],
        'evidence_rows': (ctx['artifacts'].get('evidence') or {}).get('rows') or [],
        'draft_mode': _draft_mode(ctx),
        'draft_text': _draft_text(ctx) if _draft_mode(ctx) else '',
        'draft_macros': _draft_macros(ctx), 'files': files,
        'proposals': [[sid, edit] for sid, edit in proposals],
        'copy_edit': bool(copy_edit)}, sanitize=True)
    return res['files'], res['applied'], res['rejected']


def _expanded_sections(ctx: dict, files: dict) -> dict:
    from . import existing_draft as ed
    root = Path(ctx['workdir']) / 'revised'
    if root.exists():
        shutil.rmtree(root)
    shutil.copytree(Path(ctx['workdir']) / 'source', root)
    for rel, text in files.items():
        (root / rel).write_text(text, encoding='utf-8')
    return {r['id']: r['text'] for r in ed.sections(ed.expand(root, _art(ctx, 'intake')['draft']['main']))}


def _run_revise_existing(ctx: dict) -> dict:
    from lib.production.critic import blind_pairwise
    draft = _art(ctx, 'draft')
    prep = _rb.call('longform_pipeline_revise_existing_problems', {
        'review': _art(ctx, 'critique')['review'], 'draft': draft, 'is_final': _final(ctx)},
        sanitize=True)
    writer_ctx = _writer_context(ctx)
    proposals = []
    for sid, items in prep['problems'].items():
        if sid not in draft['sections']:
            continue
        prompt = str(_rb.call('longform_pipeline_edit_prompt', {
            'writer_context': writer_ctx, 'sid': sid, 'text': draft['sections'][sid],
            'problems': items, 'is_final': _final(ctx)}, sanitize=True))
        reply = _json_reply(_chat(ctx, 'writer', [{'role': 'user', 'content': prompt}], f'revise:{sid}'))
        proposals += [(sid, edit) for edit in (reply if isinstance(reply, list) else [])
                      if isinstance(edit, dict)]
    files, applied, rejected = _apply_checked_edits(ctx, draft['files'], proposals, copy_edit=_final(ctx))
    sections = _expanded_sections(ctx, files) if applied else dict(draft['sections'])
    comparison, adopted, dropped = None, False, None
    reference_errors = _reference_check(ctx, sections) if applied else []
    if reference_errors:
        dropped = {'count': len(applied), 'reason': 'reference check', 'errors': reference_errors}
    elif applied:
        comparison = blind_pairwise(
            _judge_pair(ctx, 'revise-ab'), {'text': _submission_text(ctx, sections)},
            {'text': _submission_text(ctx, draft['sections'])}, seed=_digest(sections))
        adopted = comparison['preferred']
    res = _rb.call('longform_pipeline_finalize_revise_existing', {
        'doc_type_name': ctx['doc_type'].name, 'data_rules': _read_data_json(),
        'draft_files': draft['files'], 'final_files': files if adopted else draft['files'],
        'final_sections': sections if adopted else draft['sections'],
        'applied': applied, 'rejected': rejected, 'comparison': comparison,
        'adopted': adopted, 'dropped': dropped, 'deferred': prep['deferred'],
        'is_final': _final(ctx)}, sanitize=True)
    return _persist(ctx, 'revise', res['artifact'], markdown=res['markdown'])


def _revise_one_section(ctx: dict, prefix: str, sid: str, current_text: str,
                        rows: list[dict], failed_items: list[dict]) -> tuple[str, list[str]]:
    prompt = str(_rb.call('longform_pipeline_revise_section_prompt', {
        'prefix': prefix, 'sid': sid, 'current_text': current_text,
        'rows': rows, 'failed_items': failed_items}, sanitize=True))
    blocks = _latex_blocks(_chat(ctx, 'writer', [{'role': 'user', 'content': prompt}], f'revise:{sid}'))
    candidate = _strip_leading_section_heading(blocks[0][1]) if blocks else ''
    problems = _section_check(ctx, sid, candidate) if candidate.strip() else ['empty']
    if problems and candidate.strip():
        fix_prompt = str(_rb.call('longform_pipeline_revise_fix_prompt', {
            'prefix': prefix, 'sid': sid, 'candidate': candidate, 'problems': problems}, sanitize=True))
        fix_blocks = _latex_blocks(_chat(ctx, 'writer', [{'role': 'user', 'content': fix_prompt}], f'revise-fix:{sid}'))
        repaired = _strip_leading_section_heading(fix_blocks[0][1]) if fix_blocks else ''
        if repaired.strip():
            rep_probs = _section_check(ctx, sid, repaired)
            if len(rep_probs) < len(problems):
                candidate, problems = repaired, rep_probs
    return candidate, problems


def _run_revise(ctx: dict) -> dict:
    if _draft_mode(ctx):
        return _run_revise_existing(ctx)
    from lib.production.critic import blind_pairwise
    draft = dict(_art(ctx, 'draft')['sections'])
    critique = _art(ctx, 'critique')
    current, current_review, current_verdict = dict(draft), critique['review'], critique.get('verdict') or {}
    prefix = _writer_context(ctx)
    rounds, all_rejected = [], {}
    first_cmp = last_adopted_cmp = last_dropped = None
    any_adopted = False
    while True:
        tgt = _rb.call('longform_pipeline_revise_targets', {
            'current': current, 'review': current_review}, sanitize=True)
        target_sids = tgt['target_sids']
        if not target_sids:
            break
        results = _run_parallel_sections(
            ctx, [(sid, current[sid], tgt['findings'][sid], tgt['failed_items']) for sid in target_sids],
            lambda sid, text, rows, failed: _revise_one_section(ctx, prefix, sid, text, rows, failed))
        revised, round_rejected = dict(current), {}
        for sid in target_sids:
            cand, probs = results[sid]
            if probs:
                round_rejected[sid] = probs
            else:
                revised[sid] = cand
        all_rejected.update(round_rejected)
        changed = sorted(sid for sid in revised if revised[sid] != current[sid])
        comparison, adopted, dropped = None, False, None
        ref_errors = _reference_check(ctx, revised) if changed else []
        if ref_errors:
            dropped = {'count': len(changed), 'reason': 'reference check', 'errors': ref_errors}
            last_dropped = dropped
        elif changed:
            comparison = blind_pairwise(
                _judge_pair(ctx, 'revise-ab'), {'text': _submission_text(ctx, revised)},
                {'text': _submission_text(ctx, current)}, seed=_digest(revised))
            first_cmp = first_cmp or comparison
            adopted = comparison['preferred']
        rec = {'round': len(rounds) + 1, 'target_sections': target_sids, 'changed_sections': changed,
               'rejected_rewrites': round_rejected, 'comparison': comparison, 'adopted': adopted,
               'dropped': dropped, 'before_overall': current_review.get('overall'),
               'before_failed_checklist': sum(1 for r in (current_review.get('checklist') or []) if r.get('pass') is False)}
        if not adopted:
            rounds.append(rec)
            break
        prev_bad = _review_badness(current_review)
        post_rev, post_errs, post_verd = _critique_sections(ctx, revised, label='critique')
        rec['after_review_errors'] = post_errs
        if not post_errs:
            new_bad = _review_badness(post_rev)
            rec.update(after_overall=post_rev.get('overall'), after_scores=post_rev.get('scores'),
                       after_failed_checklist=new_bad[0])
        else:
            new_bad = prev_bad
        if len(rounds) >= 1 and (post_errs or new_bad >= prev_bad):
            rec.update(adopted=False, stopped_reason='review badness did not strictly improve')
            rounds.append(rec)
            break
        current, any_adopted, last_adopted_cmp = revised, True, comparison
        if not post_errs:
            current_review, current_verdict = post_rev, post_verd
        rounds.append(rec)
        if post_errs or new_bad >= prev_bad or (new_bad[0] == 0 and not (current_review.get('findings') or [])):
            break
    res = _rb.call('longform_pipeline_finalize_revise', {
        'draft': draft, 'current': current, 'all_rejected': all_rejected,
        'final_comparison': last_adopted_cmp or first_cmp, 'any_adopted': any_adopted,
        'last_dropped': last_dropped, 'rounds': rounds,
        'current_review': current_review, 'current_verdict': current_verdict}, sanitize=True)
    return _persist(ctx, 'revise', res['artifact'], markdown=res['markdown'])


def _gate_revise(ctx: dict, art: dict) -> list:
    if art.get('existing'):
        return ['edits were adopted without the blind comparison'] if art['adopted'] and art['comparison'] is None else []
    errors = _sections_errors(ctx, art['sections'])
    if art['changed_sections'] and art['comparison'] is None and art['adopted']:
        errors.append('a revision was adopted without the blind comparison')
    return errors


# ── render, blind & deliver ─────────────────────────────────────────────────

def _render_inputs(ctx: dict):
    return _art(ctx, 'intake')['kit'], Path(ctx['workdir']) / 'kit', _bibliography_text(ctx)


def _render_measure(report: dict) -> tuple:
    return tuple(int(x) for x in _rb.call('longform_render_measure', {'report': report}, sanitize=True))


def _located_failures(build: Path, report: dict, main_name: str = 'main.tex') -> list[str]:
    return _rb.call('longform_located_failures', {
        'main_tex': (build / main_name).read_text(encoding='utf-8'), 'report': report}, sanitize=True)


def _repair_sections(ctx: dict, sections: dict, failures: list[str], packages: str) -> list[str]:
    prompt = str(_rb.call('longform_pipeline_repair_sections_prompt', {
        'writer_context': _writer_context(ctx), 'sections': sections, 'failures': failures,
        'packages': packages, 'page_limit': _page_limit(ctx)}, sanitize=True))
    repaired = []
    for sid, body in _latex_blocks(_chat(ctx, 'writer', [{'role': 'user', 'content': prompt}], 'render-repair')):
        if sid in sections and body.strip() and not _section_check(ctx, sid, body):
            sections[sid] = body
            repaired.append(sid)
    return repaired


def _materialize_existing(ctx: dict, build: Path, files: dict) -> str:
    from . import existing_draft as ed
    from .render import BODY_END_LABEL
    intake = _art(ctx, 'intake')
    kit, kit_dir, draft = intake['kit'], Path(ctx['workdir']) / 'kit', intake['draft']
    if build.exists():
        shutil.rmtree(build)
    shutil.copytree(Path(ctx['workdir']) / 'source', build)
    for rel, text in files.items():
        (build / rel).write_text(text, encoding='utf-8')
    for rel in draft['stale_template_files']:
        shutil.copy2(kit_dir / Path(rel).name, build / rel)
    for leaf in kit.get('files') or {}:
        shutil.copy2(kit_dir / leaf, build / leaf)
    main = build / draft['main']
    main.write_text(ed.mark_body_end(main.read_text(encoding='utf-8'), BODY_END_LABEL,
                                     tuple(kit.get('unlimited_sections') or ())), encoding='utf-8')
    return draft['main']


def _repair_edits(ctx: dict, files: dict, failures: list[str], packages: str):
    prompt = str(_rb.call('longform_pipeline_repair_edits_prompt', {
        'writer_context': _writer_context(ctx), 'sections': _expanded_sections(ctx, files),
        'failures': failures, 'packages': packages, 'page_limit': _page_limit(ctx),
        'is_final': _final(ctx)}, sanitize=True))
    reply = _json_reply(_chat(ctx, 'writer', [{'role': 'user', 'content': prompt}], 'render-repair'))
    proposals = [(str(e.get('section') or 'render-repair'), e)
                 for e in (reply if isinstance(reply, list) else []) if isinstance(e, dict)]
    rewrites = []
    if _final(ctx):
        filt = _rb.call('longform_pipeline_filter_final_repair_edits', {
            'proposals': [[s, e] for s, e in proposals], 'draft_mode': _draft_mode(ctx),
            'draft_macros': _draft_macros(ctx)}, sanitize=True)
        proposals = [(a, b) for a, b in filt['layout']]
        rewrites = filt['rewrites']
    files, applied, refused = _apply_checked_edits(ctx, files, proposals)
    return files, applied, rewrites + refused


def _baseline_pdf(ctx: dict) -> str:
    draft = _art(ctx, 'intake').get('draft')
    if not draft:
        if str(ctx['brief'].get('previous_pdf') or '') == 'initial_draft':
            from .render import assemble
            from lib.paper.latex_layout import compile_project
            kit, kit_dir, bib = _render_inputs(ctx)
            build = Path(ctx['workdir']) / 'baseline-build'
            assemble(build, doc_type=ctx['doc_type'], brief=ctx['brief'], kit=kit,
                     kit_dir=kit_dir, paper_dir=Path(ctx['paper_dir']),
                     sections=_art(ctx, 'draft')['sections'], outline=_art(ctx, 'outline'),
                     figures=_art(ctx, 'dossier')['figures'], bib_text=bib)
            return compile_project(build, engine=kit.get('engine') or 'pdflatex', main='main.tex').get('pdf') or ''
        return str(Path(ctx['paper_dir']) / ctx['brief']['previous_pdf'])
    if draft['pdf']:
        return str(Path(ctx['paper_dir']) / draft['pdf'])
    from lib.paper.latex_layout import compile_project
    build = Path(ctx['workdir']) / 'baseline-build'
    if build.exists():
        shutil.rmtree(build)
    shutil.copytree(Path(ctx['workdir']) / 'source', build)
    return compile_project(build, engine=_art(ctx, 'intake')['kit'].get('engine') or 'pdflatex',
                           main=draft['main']).get('pdf') or ''


def _run_render(ctx: dict) -> dict:
    from .render import assemble, compile_and_check
    kit, kit_dir, bib = _render_inputs(ctx)
    if ctx['doc_type'].needs_venue:
        fresh_errors = _freshness_errors({**kit, 'freshness': _check_freshness(kit['edition'])})
        if fresh_errors:
            return _persist(ctx, 'render', {'failures': fresh_errors})
    packages, build, existing = _packages(ctx), Path(ctx['workdir']) / 'build', _draft_mode(ctx)
    original = _art(ctx, 'draft').get('files') or {}
    doc = {**original, **_art(ctx, 'revise')['files']} if existing else dict(_art(ctx, 'revise')['sections'])

    def materialize(state) -> str:
        if existing:
            return _materialize_existing(ctx, build, state)
        assemble(build, doc_type=ctx['doc_type'], brief=ctx['brief'], kit=kit, kit_dir=kit_dir,
                 paper_dir=Path(ctx['paper_dir']), sections=state, outline=_art(ctx, 'outline'),
                 figures=_art(ctx, 'dossier')['figures'], bib_text=bib)
        return 'main.tex'

    def check(main_name: str) -> dict:
        rep = compile_and_check(build, engine=kit.get('engine') or 'pdflatex',
                                page_limit=_page_limit(ctx), kit=kit, main=main_name,
                                forbidden_packages=tuple(kit.get('forbidden_packages') or ()))
        rep.pop('quality_rows', None)
        return rep

    best, repaired_total, repair_log = None, [], []
    while True:
        main_name = materialize(doc)
        report = check(main_name)
        if best is not None and _render_measure(report) >= _render_measure(best['report']):
            doc = best['doc']
            report = check(materialize(doc))
            break
        best = {'report': report, 'doc': dict(doc)}
        if not report.get('failures'):
            break
        located = _located_failures(build, report, main_name)
        if existing:
            doc, applied, refused = _repair_edits(ctx, dict(doc), located, packages)
            repair_log.append({'applied': applied, 'refused': refused})
            repaired = sorted({e['section'] for e in applied})
        else:
            doc = dict(doc)
            repaired = _repair_sections(ctx, doc, located, packages)
        if not repaired:
            break
        repaired_total += [sid for sid in repaired if sid not in repaired_total]

    conformance = None
    if ctx['doc_type'].needs_venue:
        conformance = _conformance(ctx, build, main_name)
        if conformance.get('passed') and conformance.get('pdf'):
            report.update({k: conformance[k] for k in ('pdf', 'pdf_sha256', 'pages', 'body_pages')})
        report = {**report, 'failures': list(report.get('failures') or [])
                  + [f'paper.template-conformance: {x}' for x in conformance['failures']]}
    appendix_report = None
    if ctx['doc_type'].name == 'paper':
        from . import appendix as appendix_contract
        from .existing_draft import expand
        try:
            appendix_report = appendix_contract.audit(
                expand(build, main_name), (_art(ctx, 'dossier') or {}).get('appendix'), Path(ctx['paper_dir']))
        except OSError as exc:
            appendix_report = {'present': False, 'sections': [], 'rows': [],
                               'failures': [f'the appendix audit could not read the build: {exc}']}
        report = {**report, 'failures': list(report.get('failures') or [])
                  + [f'paper.appendix-evidence: {x}' for x in appendix_report['failures']]}

    res = _rb.call('longform_pipeline_finalize_render', {
        'report': report, 'repaired': repaired_total, 'build': str(build), 'main_name': main_name,
        'baseline_pdf': _baseline_pdf(ctx), 'conformance': conformance, 'appendix_report': appendix_report,
        'existing': existing, 'doc': doc, 'original': original, 'repair_log': repair_log,
        'stale_template_files': (_art(ctx, 'intake').get('draft') or {}).get('stale_template_files') or [],
        'page_limit': _page_limit(ctx)}, sanitize=True)
    return _persist(ctx, 'render', res['artifact'], markdown=res['markdown'])


def _gate_render(ctx: dict, art: dict) -> list:
    return list(art.get('failures') or [])


def _run_blind(ctx: dict) -> dict:
    from lib.production.critic import blind_pairwise
    from .render import pdf_pages, pdf_text
    candidate_pdf = Path(_art(ctx, 'render')['pdf'])
    baseline_pdf = Path(_art(ctx, 'render')['baseline_pdf'] or '')
    if not baseline_pdf.is_file():
        raise RuntimeError(f'previous version PDF {str(baseline_pdf)!r} is unavailable')
    texts = [pdf_text(candidate_pdf), pdf_text(baseline_pdf)]
    bodies = [str(_rb.call('longform_body_text_before_references', {'text': t or ''})) for t in texts]
    cut = all(body != text for body, text in zip(bodies, texts))
    texts = bodies if cut else texts
    result = blind_pairwise(_judge_pair(ctx, 'blind-ab'),
                            {'pages': pdf_pages(candidate_pdf), 'text': texts[0]},
                            {'pages': pdf_pages(baseline_pdf), 'text': texts[1]},
                            seed=_art(ctx, 'render')['pdf_sha256'])
    artifact = {**result, 'judge_model': ctx['brief']['judge_model'],
                'extent': 'bodies before the references' if cut else 'whole documents',
                'candidate_pdf_sha256': _art(ctx, 'render')['pdf_sha256'],
                'baseline_pdf': str(baseline_pdf)}
    md = str(_rb.call('longform_pipeline_blind_markdown', {
        'judge_model': str(ctx['brief']['judge_model']), 'result': result}, sanitize=True))
    return _persist(ctx, 'blind', artifact, markdown=md)


def _gate_blind(ctx: dict, art: dict) -> list:
    return _rb.call('longform_pipeline_gate_blind', {'art': art}, sanitize=True)


def _delivered_text(ctx: dict) -> dict:
    render = _art(ctx, 'render')
    return dict(render.get('files') or {}) if _draft_mode(ctx) else dict(
        render.get('sections') or _art(ctx, 'revise')['sections'])


def _provenance_markdown(report: dict) -> str:
    return str(_rb.call('longform_provenance_markdown', {'report': report}, sanitize=True))


def _references_markdown(report: dict) -> str:
    return str(_rb.call('longform_references_markdown', {'report': report}, sanitize=True))


def audit_provenance(workdir: str, paper_dir: str) -> dict:
    return _rb.call('longform_pipeline_audit_provenance', {
        'workdir': str(workdir), 'paper_dir': str(paper_dir)})


def _run_deliver(ctx: dict) -> dict:
    from .provenance import check
    brief, texts = ctx['brief'], _delivered_text(ctx)
    provenance = check(texts, _provenance_pool(ctx))
    if provenance['unsourced']:
        return _persist(ctx, 'deliver', {'refused': True, 'provenance': provenance},
                        markdown=_provenance_markdown(provenance))
    references = _citation_check(texts, _bibliography_text(ctx))
    if references['failures']:
        return _persist(ctx, 'deliver', {'refused': True, 'failures': references['failures'],
                                         'provenance': provenance, 'references': references},
                        markdown=_provenance_markdown(provenance) + '\n' + _references_markdown(references))
    render = _art(ctx, 'render')
    candidate = Path(render['pdf'])
    payload = candidate.read_bytes() if candidate.is_file() else None
    pdf_sha = hashlib.sha256(payload).hexdigest() if payload is not None else None
    failures = _rb.call('longform_pipeline_delivery_pdf_errors', {
        'pdf_path': str(candidate), 'pdf_sha256_override': pdf_sha,
        'render': render, 'needs_venue': bool(getattr(ctx.get('doc_type'), 'needs_venue', False))},
        sanitize=True)
    if failures:
        return _persist(ctx, 'deliver', {'refused': True, 'failures': failures,
                                         'provenance': provenance, 'references': references},
                        markdown='# Delivery refused\n\n' + '\n'.join(failures))
    out = Path(ctx['paper_dir']) / brief['output_dir']
    out.mkdir(parents=True, exist_ok=True)
    slug = str(_rb.call('longform_pipeline_slug', {'text': brief['title']}))
    pdf_target = out / f'{slug}.pdf'
    pdf_target.write_bytes(payload)
    source = out / 'source'
    if source.exists():
        shutil.rmtree(source)
    shutil.copytree(render['build'], source, ignore=shutil.ignore_patterns(
        '*.aux', '*.log', '*.fls', '*.fdb_latexmk', '*.synctex.gz', '*.blg', '*.out'))
    if _art(ctx, 'intake').get('draft'):
        from . import existing_draft as ed
        original = _art(ctx, 'draft')['files']
        final = {**original, **(render.get('files') or {})}
        for rel, text in final.items():
            (source / rel).write_text(text, encoding='utf-8')
        (out / 'revision.patch').write_text(ed.unified_patch(original, final), encoding='utf-8')
    artifacts_dir = Path(ctx['workdir']) / 'artifacts'
    for name in ('03-evidence.md', 'experiment_requests.json', '04-novelty.md',
                 '07-critique.md', '08-revise.md', '10-blind.md', '09-render.md', 'models.json'):
        if (artifacts_dir / name).is_file():
            shutil.copy2(artifacts_dir / name, out / name)
    models_path = artifacts_dir / 'models.json'
    models_by_call = json.loads(models_path.read_text(encoding='utf-8')) if models_path.is_file() else []
    manifest = _rb.call('longform_pipeline_build_manifest', {
        'brief': brief, 'pdf_name': pdf_target.name,
        'pdf_sha256': hashlib.sha256(pdf_target.read_bytes()).hexdigest(),
        'intake': _art(ctx, 'intake'), 'dossier': _art(ctx, 'dossier'),
        'evidence': ctx['artifacts'].get('evidence'), 'critique': _art(ctx, 'critique'),
        'revise': _art(ctx, 'revise'), 'render': render, 'blind': _art(ctx, 'blind'),
        'provenance': provenance, 'references': references, 'models_by_call': models_by_call,
        'delivered_at': time.time()}, sanitize=True)
    (out / 'manifest.json').write_text(json.dumps(manifest, ensure_ascii=False, indent=2), encoding='utf-8')
    return _persist(ctx, 'deliver', {'output_dir': str(out), 'pdf': str(pdf_target),
                                     'manifest': manifest, 'provenance': provenance,
                                     'references': references},
                    markdown=_provenance_markdown(provenance) + '\n' + _references_markdown(references))


def _gate_deliver(ctx: dict, art: dict) -> list:
    return _rb.call('longform_pipeline_gate_deliver', {
        'art': art, 'render': (ctx.get('artifacts') or {}).get('render') or {},
        'needs_venue': bool(getattr(ctx.get('doc_type'), 'needs_venue', False))}, sanitize=True)


# ── graph ───────────────────────────────────────────────────────────────────

_STAGES = {
    'intake': (_run_intake, _gate_intake, 'deterministic'),
    'dossier': (_run_dossier, _gate_dossier, 'deterministic'),
    'evidence': (_run_evidence, _gate_evidence, 'model'),
    'novelty': (_run_novelty, _gate_novelty, 'model'),
    'outline': (_run_outline, _gate_outline, 'model'),
    'draft': (_run_draft, _gate_draft, 'model'),
    'critique': (_run_critique, _gate_critique, 'model'),
    'revise': (_run_revise, _gate_revise, 'model'),
    'render': (_run_render, _gate_render, 'model'),
    'blind': (_run_blind, _gate_blind, 'model'),
    'deliver': (_run_deliver, _gate_deliver, 'deterministic'),
}


def _workflow(name: str, stage_names: tuple, versions: dict) -> AgentToolWorkflow:
    return AgentToolWorkflow('documents.' + name, '1', tuple(
        WorkflowNode(
            Stage(sn, run, gate=gate,
                  retry=(_MODEL_STAGE_RETRY if ex == 'model' and sn not in ('render', 'blind') else 0),
                  resumable=sn not in ('intake', 'render', 'deliver'),
                  checkpoint_version=versions.get(sn, '')),
            ex, {'type': 'object'})
        for sn in stage_names for run, gate, ex in [_STAGES[sn]]))


def _input_version(ctx: dict) -> str:
    return str(_rb.call('longform_pipeline_input_version', {
        'package_dir': str(Path(__file__).parent), 'paper_dir': str(ctx['paper_dir']),
        'intake': _art(ctx, 'intake'), 'portfolio_policy': ctx.get('portfolio_policy'),
        'rules': [dataclasses.asdict(r) for r in rules_for(ctx['doc_type'].name)]}, sanitize=True))


def run_document_pipeline(paper_dir: str, workdir: str, *, owner_user_id=None,
                          emit=None, abort_event=None,
                          brief_overrides: dict | None = None,
                          portfolio_policy: str | None = None) -> dict:
    """Run every stage for the document in ``paper_dir``; return all artifacts."""
    work = Path(workdir)
    (work / 'state').mkdir(parents=True, exist_ok=True)
    abort_check = (lambda: bool(abort_event is not None and abort_event.is_set()))
    ctx = {'paper_dir': str(Path(paper_dir).resolve()), 'workdir': str(work.resolve()),
           'owner_user_id': owner_user_id, 'run_started': time.time(),
           'portfolio_policy': portfolio_policy,
           'abort_check': abort_check, 'brief_overrides': dict(brief_overrides or {})}
    run_workflow(_workflow('intake', ('intake',), {}), ctx,
                 state_path=str(work / 'state' / 'intake.json'), emit=emit, abort_check=abort_check)
    ctx['brief'] = _art(ctx, 'intake')['brief']
    ctx['doc_type'] = document_type(ctx['brief']['type'])
    base = _input_version(ctx)
    run_workflow(_workflow('dossier', ('dossier',), {'dossier': base}), ctx,
                 state_path=str(work / 'state' / 'dossier.json'), emit=emit, abort_check=abort_check)
    version = _digest({'base': base, 'dossier': _art(ctx, 'dossier')['digest']})
    rest = STAGE_NAMES[2:]
    return run_workflow(_workflow(ctx['doc_type'].name, rest, {n: version for n in rest}), ctx,
                        state_path=str(work / 'state' / 'pipeline.json'), emit=emit, abort_check=abort_check)

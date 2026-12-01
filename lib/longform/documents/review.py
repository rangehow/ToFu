"""Venue-style review prompt and its calibration against real decisions.

Responsibility: the one reviewer prompt the pipeline's critique stage and the
calibration evaluation (``evaluations/paper_review_calibration/``) both use,
and the reading of that evaluation's committed result. The review gate's
accept/reject threshold applies only to an admitted time-separated,
license-verified calibration for the current prompt and judge model. Older
same-year hash-split summaries remain diagnostic and cannot trigger a verdict.

Entry points: ``review_messages``, ``parse_review``, ``prompt_digest``,
``review_verdict``.
"""
from __future__ import annotations

import base64
import concurrent.futures
import hashlib
import json
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

__all__ = ['review_messages', 'parse_review', 'prompt_digest',
           'review_verdict', 'CALIBRATION_PATH',
           'PC_REVIEWER_ROLES', 'pc_reviewer_messages', 'parse_pc_review',
           'ac_meta_messages', 'parse_ac_meta', 'render_pdf_pages_png',
           'committee_review', 'format_committee_review_md']

CALIBRATION_PATH = Path(__file__).with_name('calibration') / 'paper_review.json'
_JSON_RE = re.compile(r'\{.*\}', re.DOTALL)


def review_messages(doc_type, *, venue: str, text: str,
                    checklist: tuple = (), section_ids: tuple = ()) -> list[dict]:
    rubric = '\n'.join(f'- {name}: {meaning}' for name, meaning in doc_type.rubric)
    items = '\n'.join(f'- {rule.id}: {rule.text} (origin: {rule.origin})' for rule in checklist)
    sections = ', '.join(section_ids) or 'any'
    instruction = (
        f'{doc_type.reviewer} Venue: {venue}.\n'
        f'Score each criterion from 1 (very weak) to 10 (outstanding):\n{rubric}\n'
        'Then give "overall" from 1 to 10: how likely this submission is to be '
        'accepted at the venue as written (1 = certain reject, 10 = certain '
        'accept).\n'
        + (f'Mark each checklist item pass or fail, quoting the text that '
           f'decides it:\n{items}\n' if items else '')
        + 'List concrete findings a revision can fix, each tied to one section '
          f'id ({sections}).\n'
        'Reply with ONLY JSON: {"scores":{"<criterion>":0},"overall":0,'
        '"checklist":[{"rule":"<id>","pass":true,"quote":"..."}],'
        '"findings":[{"section":"<id>","issue":"...","fix":"...",'
        '"rule":"<id or empty>"}],"summary":"..."}')
    return [{'role': 'system', 'content': instruction},
            {'role': 'user', 'content': 'Submission:\n\n' + text}]


def prompt_digest(doc_type, checklist: tuple = ()) -> str:
    messages = review_messages(doc_type, venue='{venue}', text='{text}',
                               checklist=checklist, section_ids=('{sections}',))
    return hashlib.sha256(json.dumps(messages, sort_keys=True).encode()).hexdigest()


def parse_review(content: str, doc_type, *, checklist: tuple = (),
                 section_ids: tuple = ()) -> tuple[dict, list[str]]:
    """Parse a review reply; return (review, structural errors)."""
    match = _JSON_RE.search(content or '')
    if not match:
        return {}, ['review reply has no JSON object']
    review = json.loads(match.group(0))
    errors = []
    scores = review.get('scores') if isinstance(review.get('scores'), dict) else {}
    for name, _meaning in doc_type.rubric:
        value = scores.get(name)
        if not isinstance(value, int) or not 1 <= value <= 10:
            errors.append(f'review score {name!r} is not an integer 1..10')
    overall = review.get('overall')
    if not isinstance(overall, int) or not 1 <= overall <= 10:
        errors.append('review overall is not an integer 1..10')
    marked = {row.get('rule') for row in review.get('checklist') or []
              if isinstance(row, dict) and isinstance(row.get('pass'), bool)}
    missing = [rule.id for rule in checklist if rule.id not in marked]
    if missing:
        errors.append(f'review left checklist items unmarked: {missing}')
    findings = [row for row in review.get('findings') or [] if isinstance(row, dict)]
    if section_ids:
        stray = [row.get('section') for row in findings
                 if row.get('section') not in section_ids]
        if stray:
            errors.append(f'review findings name unknown sections: {stray}')
    review['findings'] = findings
    return review, errors


def load_calibration() -> dict | None:
    if not CALIBRATION_PATH.is_file():
        return None
    return json.loads(CALIBRATION_PATH.read_text(encoding='utf-8'))


def review_verdict(overall: int, *, judge_model: str, digest: str) -> dict:
    """Accept/reject prediction only when the historical calibration is admissible."""
    calibration = load_calibration()
    if calibration is None:
        return {'calibrated': False, 'reason': 'no calibration has been run'}
    if calibration.get('judge_model') != judge_model:
        return {'calibrated': False,
                'reason': f'calibrated for judge {calibration.get("judge_model")!r}, '
                          f'not {judge_model!r}'}
    if calibration.get('prompt_digest') != digest:
        return {'calibrated': False,
                'reason': 'the review prompt changed since calibration'}
    if calibration.get('heldout_partition') != 'conference_year' or not calibration.get('license_verified'):
        return {'calibrated': False,
                'reason': 'time-separated holdout or source license is unverified; historical AUC is diagnostic only'}
    threshold = calibration['threshold']
    return {'calibrated': True, 'threshold': threshold,
            'predicted': 'accept' if overall >= threshold else 'reject',
            'heldout_auc': calibration.get('heldout_auc'),
            'heldout_balanced_accuracy': calibration.get('heldout_balanced_accuracy'),
            'dataset': calibration.get('dataset')}


# ── Simulated CCF-A Program Committee (3 reviewers + Area Chair) ────────────

PC_REVIEWER_ROLES: tuple[dict[str, str], ...] = (
    {
        'id': 'soundness_experiments',
        'title': 'Reviewer 1 — Technical Soundness & Experiments',
        'focus': (
            'Audit mathematical correctness, experimental design, baseline fairness, '
            'ablation completeness, statistical rigor, and exact attribution of each '
            'metric to the exact variant that produced it. Flag any unsupported claim, '
            'missing baseline, or accounting inconsistency.'
        ),
    },
    {
        'id': 'novelty_positioning',
        'title': 'Reviewer 2 — Novelty, Significance & Related Work',
        'focus': (
            'Audit originality, scientific significance for a CCF-A venue, honest '
            'positioning against 2025-2026 prior art, and whether the claimed delta '
            'over closest published methods is genuinely evidenced and non-trivial.'
        ),
    },
    {
        'id': 'clarity_presentation',
        'title': 'Reviewer 3 — Clarity, Story & Visual Presentation',
        'focus': (
            'Audit narrative arc from abstract through conclusion, first-paragraph '
            'problem/gap/contribution clarity, table/figure readability and caption '
            'takeaways, notation consistency, typography, and formatting hygiene.'
        ),
    },
)

_PC_DECISIONS = ('accept', 'borderline_accept', 'borderline_reject', 'reject')
_MAX_VISUAL_REVIEW_PAGES = 6


def render_pdf_pages_png(pdf_path: str | Path, out_dir: str | Path, *,
                         dpi: int = 150, max_pages: int = _MAX_VISUAL_REVIEW_PAGES) -> list[Path]:
    """Render up to ``max_pages`` PDF pages to PNGs via ``pdftoppm`` for visual review."""
    pdf = Path(pdf_path)
    if not pdf.is_file() or not shutil.which('pdftoppm'):
        return []
    target = Path(out_dir)
    target.mkdir(parents=True, exist_ok=True)
    prefix = target / 'page'
    cmd = ['pdftoppm', '-png', '-r', str(dpi), '-f', '1', '-l', str(max_pages),
           str(pdf), str(prefix)]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False, timeout=60)
    if proc.returncode != 0:
        return []
    return sorted(target.glob('page-*.png'))[:max_pages]


def _encode_png_part(path: Path) -> dict:
    data = base64.b64encode(path.read_bytes()).decode('ascii')
    return {'type': 'image_url', 'image_url': {'url': f'data:image/png;base64,{data}'}}


def pc_reviewer_messages(role: dict[str, str], *, venue: str, text: str,
                         rubric: tuple[tuple[str, str], ...],
                         page_images: list[Path] | None = None) -> list[dict]:
    """Prompt one specialist CCF-A Program Committee reviewer."""
    rubric_lines = '\n'.join(f'- {name}: {meaning}' for name, meaning in rubric)
    system = (
        f'You are a strict Program Committee reviewer for {venue} (CCF-A tier), '
        f'acting in the specialist role: {role["title"]}.\n'
        f'Focus: {role["focus"]}\n'
        f'Score each rubric criterion from 1 (very weak) to 10 (outstanding):\n{rubric_lines}\n'
        'Give an overall score 1..10 (1-3 clear reject, 4-5 weak/borderline reject, '
        '6 borderline accept, 7-8 solid accept, 9-10 award/oral) and confidence 1..5.\n'
        'Reply ONLY JSON: {"role":"' + role['id'] + '","scores":{"<criterion>":0},'
        '"overall":0,"confidence":0,"recommendation":"accept|borderline_accept|borderline_reject|reject",'
        '"strengths":["..."],"weaknesses":["..."],"questions":["..."],'
        '"actionable_fixes":[{"section":"...","issue":"...","fix":"..."}],"summary":"..."}'
    )
    user_text = 'Submission to review:\n\n' + text
    if page_images:
        content: list[dict] | str = [
            {'type': 'text', 'text': user_text + f'\n\nAttached: {len(page_images)} rendered PDF page image(s) for layout/figure/table inspection.'},
            *[_encode_png_part(p) for p in page_images],
        ]
    else:
        content = user_text
    return [{'role': 'system', 'content': system}, {'role': 'user', 'content': content}]


def _extract_json_obj(content: str) -> dict | None:
    text = content or ''
    fenced = re.search(r'```(?:json)?\s*(\{.*?\})\s*```', text, re.DOTALL | re.IGNORECASE)
    candidates = [fenced.group(1)] if fenced else []
    match = _JSON_RE.search(text)
    if match:
        candidates.append(match.group(0))
    for cand in candidates:
        try:
            obj = json.loads(cand)
            if isinstance(obj, dict):
                return obj
        except json.JSONDecodeError:
            continue
    return None


def parse_pc_review(content: str, *, role_id: str,
                    rubric: tuple[tuple[str, str], ...]) -> tuple[dict, list[str]]:
    obj = _extract_json_obj(content)
    if obj is None:
        return {}, [f'{role_id}: reply has no valid JSON object']
    errors: list[str] = []
    scores = obj.get('scores') if isinstance(obj.get('scores'), dict) else {}
    for name, _meaning in rubric:
        val = scores.get(name)
        if not isinstance(val, int) or not 1 <= val <= 10:
            errors.append(f'{role_id}: score {name!r} is not an integer 1..10')
    overall = obj.get('overall')
    if not isinstance(overall, int) or not 1 <= overall <= 10:
        errors.append(f'{role_id}: overall is not an integer 1..10')
    conf = obj.get('confidence')
    if not isinstance(conf, int) or not 1 <= conf <= 5:
        obj['confidence'] = 3
    rec = str(obj.get('recommendation') or '').strip().lower()
    if rec not in _PC_DECISIONS:
        obj['recommendation'] = (
            'accept' if isinstance(overall, int) and overall >= 7 else
            'borderline_accept' if isinstance(overall, int) and overall == 6 else
            'borderline_reject' if isinstance(overall, int) and overall in (4, 5) else
            'reject'
        )
    obj['role'] = role_id
    return obj, errors


def ac_meta_messages(*, venue: str, title: str, reviews: list[dict]) -> list[dict]:
    """Prompt the Area Chair to synthesize a consensus CCF-A decision."""
    system = (
        f'You are a Senior Area Chair for {venue} (CCF-A tier). Read the independent '
        'Program Committee reviews and write an impartial meta-review and consensus '
        'decision calibrated to real CCF-A acceptance standards. Distinguish genuine '
        'fatal flaws from fixable presentation issues.\n'
        'Reply ONLY JSON: {"decision":"accept|borderline_accept|borderline_reject|reject",'
        '"overall":0,"confidence":0,"consensus_strengths":["..."],'
        '"consensus_weaknesses":["..."],"fatal_flaws":["..."],'
        '"revision_plan":[{"priority":"high|medium|low","section":"...","action":"..."}],'
        '"meta_review":"..."}'
    )
    payload = {'venue': venue, 'title': title, 'reviews': reviews}
    return [{'role': 'system', 'content': system},
            {'role': 'user', 'content': json.dumps(payload, ensure_ascii=False, indent=2)}]


def parse_ac_meta(content: str) -> tuple[dict, list[str]]:
    obj = _extract_json_obj(content)
    if obj is None:
        return {}, ['area_chair: reply has no valid JSON object']
    errors: list[str] = []
    decision = str(obj.get('decision') or '').strip().lower()
    if decision not in _PC_DECISIONS:
        errors.append(f'area_chair: invalid decision {decision!r}')
    overall = obj.get('overall')
    if not isinstance(overall, int) or not 1 <= overall <= 10:
        errors.append('area_chair: overall is not an integer 1..10')
    return obj, errors


def committee_review(
    *,
    title: str,
    venue: str,
    text: str,
    rubric: tuple[tuple[str, str], ...],
    models: list[str] | tuple[str, ...],
    chat_fn=None,
    pdf_path: str | Path | None = None,
    abort_check=None,
) -> dict:
    """Run a 3-reviewer CCF-A Program Committee + Area Chair simulation.

    ``chat_fn(messages, model, label) -> (content, reported_model)`` may be injected
    for deterministic unit tests; by default calls ``lib.longform.documents.pipeline._llm_chat``.
    """
    chosen_models = [str(m).strip() for m in models if str(m).strip()]
    if not chosen_models:
        raise ValueError('committee_review requires at least one judge model')

    if chat_fn is None:
        from . import pipeline as _pl

        def _default_chat(messages: list[dict], model: str, label: str) -> tuple[str, str]:
            content, usage = _pl._llm_chat(
                messages, max_tokens=None, temperature=0, prefer_model=model,
                strict_model=True, abort_check=abort_check,
                log_prefix=f'[PCReview:{label}]')
            reported = str((usage or {}).get('model') or model) if isinstance(usage, dict) else model
            return content or '', reported

        chat_fn = _default_chat

    with tempfile.TemporaryDirectory(prefix='pc-review-pages-') as tmp_dir:
        page_images = render_pdf_pages_png(pdf_path, tmp_dir) if pdf_path else []

        def _run_role(index: int, role: dict[str, str]) -> dict:
            model = chosen_models[index % len(chosen_models)]
            imgs = page_images if role['id'] == 'clarity_presentation' else []
            msgs = pc_reviewer_messages(
                role, venue=venue, text=text, rubric=rubric, page_images=imgs)
            raw, reported = chat_fn(msgs, model, f'pc:{role["id"]}')
            parsed, errs = parse_pc_review(raw, role_id=role['id'], rubric=rubric)
            return {
                'role': role['id'],
                'title': role['title'],
                'requested_model': model,
                'reported_model': reported,
                'inspected_page_images': len(imgs),
                'review': parsed,
                'errors': errs,
            }

        with concurrent.futures.ThreadPoolExecutor(max_workers=len(PC_REVIEWER_ROLES)) as pool:
            futs = [pool.submit(_run_role, idx, role)
                    for idx, role in enumerate(PC_REVIEWER_ROLES)]
            reviewer_rows = [f.result() for f in futs]

    ac_model = chosen_models[-1]
    ac_msgs = ac_meta_messages(
        venue=venue, title=title,
        reviews=[{
            'role': row['role'], 'model': row['reported_model'], **row['review'],
        } for row in reviewer_rows])
    ac_raw, ac_reported = chat_fn(ac_msgs, ac_model, 'pc:area_chair')
    meta, ac_errors = parse_ac_meta(ac_raw)

    overalls = [row['review']['overall'] for row in reviewer_rows
                if isinstance(row['review'].get('overall'), int)]
    mean_overall = round(sum(overalls) / len(overalls), 2) if overalls else 0.0
    criterion_means: dict[str, float] = {}
    for name, _meaning in rubric:
        vals = [row['review']['scores'][name] for row in reviewer_rows
                if isinstance((row['review'].get('scores') or {}).get(name), int)]
        if vals:
            criterion_means[name] = round(sum(vals) / len(vals), 2)

    return {
        'title': title,
        'venue': venue,
        'models': chosen_models,
        'visual_pages_inspected': len(page_images),
        'reviewers': reviewer_rows,
        'mean_overall': mean_overall,
        'mean_scores': criterion_means,
        'area_chair': {
            'requested_model': ac_model,
            'reported_model': ac_reported,
            'meta': meta,
            'errors': ac_errors,
        },
        'decision': meta.get('decision') or 'unknown',
        'overall': meta.get('overall') if isinstance(meta.get('overall'), int) else mean_overall,
    }


def format_committee_review_md(report: dict) -> str:
    """Human-readable Markdown summary of a simulated CCF-A PC review."""
    ac = (report.get('area_chair') or {}).get('meta') or {}
    lines = [
        f'# Simulated Program Committee Review — {report.get("venue")}',
        '',
        f'- **Paper:** {report.get("title")}',
        f'- **Models:** {", ".join(report.get("models") or [])}',
        f'- **Visual PDF pages inspected:** {report.get("visual_pages_inspected", 0)}',
        f'- **Consensus decision:** **{report.get("decision")}** '
        f'(Area Chair overall: **{report.get("overall")}/10**, '
        f'reviewer mean: **{report.get("mean_overall")}/10**)',
        '',
        '## Mean rubric scores',
        '',
        '| criterion | mean score |',
        '|---|---|',
    ]
    for name, val in (report.get('mean_scores') or {}).items():
        lines.append(f'| {name} | {val} |')
    lines += ['', '## Area Chair meta-review', '', str(ac.get('meta_review') or '(none)'), '']
    if ac.get('fatal_flaws'):
        lines += ['### Fatal flaws', ''] + [f'- {x}' for x in ac['fatal_flaws']] + ['']
    if ac.get('consensus_strengths'):
        lines += ['### Consensus strengths', ''] + [f'- {x}' for x in ac['consensus_strengths']] + ['']
    if ac.get('consensus_weaknesses'):
        lines += ['### Consensus weaknesses', ''] + [f'- {x}' for x in ac['consensus_weaknesses']] + ['']
    if ac.get('revision_plan'):
        lines += ['### Actionable revision plan', '']
        for item in ac['revision_plan']:
            lines.append(
                f'- [{item.get("priority", "medium")}] ({item.get("section", "general")}) '
                f'{item.get("action", "")}')
        lines.append('')
    lines += ['## Individual PC reviewers', '']
    for row in report.get('reviewers') or []:
        rev = row.get('review') or {}
        lines += [
            f'### {row.get("title")} (`{row.get("reported_model")}`)',
            f'- Overall: **{rev.get("overall")}/10** (confidence {rev.get("confidence")}/5) '
            f'— recommendation: `{rev.get("recommendation")}`',
            f'- Scores: `{json.dumps(rev.get("scores") or {}, ensure_ascii=False)}`',
            f'- Summary: {rev.get("summary") or ""}',
            '',
        ]
    return '\n'.join(lines) + '\n'

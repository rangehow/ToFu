"""Venue-style review prompt and its calibration against real decisions (Rust-backed)."""
from __future__ import annotations

import base64
import concurrent.futures
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

from lib.research import _rust_bridge as _rb

__all__ = ['review_messages', 'parse_review', 'prompt_digest',
           'review_verdict', 'CALIBRATION_PATH',
           'PC_REVIEWER_ROLES', 'pc_reviewer_messages', 'parse_pc_review',
           'ac_meta_messages', 'parse_ac_meta', 'render_pdf_pages_png',
           'committee_review', 'format_committee_review_md']

CALIBRATION_PATH = Path(__file__).with_name('calibration') / 'paper_review.json'
PC_REVIEWER_ROLES: tuple[dict[str, str], ...] = tuple(_rb.call('longform_pc_reviewer_roles'))
_MAX_VISUAL_REVIEW_PAGES = 6


def _doc_type_dict(doc_type) -> dict:
    return {
        'name': doc_type.name,
        'reviewer': doc_type.reviewer,
        'rubric': [[a, b] for a, b in doc_type.rubric],
    }


def _checklist_list(checklist) -> list[dict]:
    return [{'id': r.id, 'text': r.text, 'origin': r.origin} for r in checklist]


def review_messages(doc_type, *, venue: str, text: str,
                    checklist: tuple = (), section_ids: tuple = ()) -> list[dict]:
    return _rb.call(
        'longform_review_messages',
        {
            'doc_type': _doc_type_dict(doc_type),
            'venue': venue,
            'text': text,
            'checklist': _checklist_list(checklist),
            'section_ids': list(section_ids),
        },
        sanitize=True,
    )


def prompt_digest(doc_type, checklist: tuple = ()) -> str:
    return str(_rb.call(
        'longform_prompt_digest',
        {
            'doc_type': _doc_type_dict(doc_type),
            'checklist': _checklist_list(checklist),
        },
        sanitize=True,
    ))


def parse_review(content: str, doc_type, *, checklist: tuple = (),
                 section_ids: tuple = ()) -> tuple[dict, list[str]]:
    """Parse a review reply; return (review, structural errors)."""
    review, errors = _rb.call(
        'longform_parse_review',
        {
            'content': content or '',
            'doc_type': _doc_type_dict(doc_type),
            'checklist': _checklist_list(checklist),
            'section_ids': list(section_ids),
        },
        sanitize=True,
    )
    return review, errors


def load_calibration() -> dict | None:
    if not CALIBRATION_PATH.is_file():
        return None
    return json.loads(CALIBRATION_PATH.read_text(encoding='utf-8'))


def review_verdict(overall: int, *, judge_model: str, digest: str) -> dict:
    """Accept/reject prediction only when the historical calibration is admissible."""
    return _rb.call(
        'longform_review_verdict',
        {
            'overall': int(overall),
            'judge_model': judge_model,
            'digest': digest,
            'calibration': load_calibration(),
        },
        sanitize=True,
    )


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


def pc_reviewer_messages(role: dict[str, str], *, venue: str, text: str,
                         rubric: tuple[tuple[str, str], ...],
                         page_images: list[Path] | None = None) -> list[dict]:
    """Prompt one specialist CCF-A Program Committee reviewer."""
    b64s = [base64.b64encode(p.read_bytes()).decode('ascii') for p in (page_images or ())]
    return _rb.call(
        'longform_pc_reviewer_messages',
        {
            'role': role,
            'venue': venue,
            'text': text,
            'rubric': [[a, b] for a, b in rubric],
            'page_image_b64s': b64s,
        },
        sanitize=True,
    )


def parse_pc_review(content: str, *, role_id: str,
                    rubric: tuple[tuple[str, str], ...]) -> tuple[dict, list[str]]:
    obj, errors = _rb.call(
        'longform_parse_pc_review',
        {
            'content': content or '',
            'role_id': role_id,
            'rubric': [[a, b] for a, b in rubric],
        },
        sanitize=True,
    )
    return obj, errors


def ac_meta_messages(*, venue: str, title: str, reviews: list[dict]) -> list[dict]:
    """Prompt the Area Chair to synthesize a consensus CCF-A decision."""
    return _rb.call(
        'longform_ac_meta_messages',
        {'venue': venue, 'title': title, 'reviews': reviews},
        sanitize=True,
    )


def parse_ac_meta(content: str) -> tuple[dict, list[str]]:
    obj, errors = _rb.call('longform_parse_ac_meta', {'content': content or ''})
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
    """Run a 3-reviewer CCF-A Program Committee + Area Chair simulation."""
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
    return str(_rb.call('longform_format_committee_review_md', {'report': report}, sanitize=True))

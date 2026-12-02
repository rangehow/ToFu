"""Template conformance gate (Rust-backed pure analysis + TeX compile/PDF I/O edge)."""
from __future__ import annotations

import hashlib
from pathlib import Path
import re
import shutil
import tempfile

from lib.research import _rust_bridge as _rb

__all__ = ['check_paper', 'measure_layout', 'PROBE_PRETEX', 'BODY_END_MACRO',
           'mark_body_end_in_tree', 'layout_overrides', 'loaded_files']

BODY_END_MACRO = 'TofuConformanceBodyEnd'
PROBE_FILE_SUFFIX = '.tofulayout'
_LAYOUT_KEYS = ('paperwidth', 'paperheight', 'textwidth', 'textheight', 'columnwidth',
                'columnsep', 'oddsidemargin', 'evensidemargin', 'topmargin', 'headheight',
                'headsep', 'footskip', 'hoffset', 'voffset', 'fontsize', 'baselineskip',
                'fontfamily', 'twocolumn')
_PAGE_BREAK = re.compile(r'\\(?:clearpage|cleardoublepage|newpage|pagebreak)(?![A-Za-z@])')


def _break_end(text: str, match: re.Match[str] | None) -> int | None:
    if match is None:
        return None
    return _rb.call('longform_break_end', {'text': text, 'start': match.start(), 'end': match.end()})

PROBE_PRETEX: str = str(_rb.call('longform_probe_pretex'))


def mark_body_end_in_tree(root: Path, main: str, exempt: tuple[str, ...]) -> str:
    """Insert the body-end macro after the last counted text of the tree."""
    return str(_rb.call(
        'longform_mark_body_end_in_tree',
        {'root': str(root), 'main': str(main), 'exempt': list(exempt)},
    ))


def expanded_source(root: Path, main: str) -> str:
    from lib.longform.documents.existing_draft import expand
    return expand(root, main)


def layout_overrides(text: str, allowed: tuple[str, ...] = (),
                     body_end: int | None = None) -> list[str]:
    """Each source command that overrides the kit's geometry, fonts or spacing."""
    return _rb.call(
        'longform_layout_overrides',
        {'text': text or '', 'allowed': list(allowed), 'body_end_char': body_end},
    )


def headings(text: str) -> list[str]:
    return _rb.call('longform_headings', {'text': text or ''})


def _loaded_paths(fls: Path) -> list[Path]:
    return [Path(p) for p in _rb.call('longform_loaded_paths', {'fls': str(fls)})]


def loaded_files(fls: Path) -> dict[str, Path]:
    raw = _rb.call('longform_loaded_files', {'fls': str(fls)})
    return {k: Path(v) for k, v in raw.items()}


def _sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _parse_probe(text: str) -> dict:
    return _rb.call('longform_parse_probe', {'text': text or ''})


def probe_compile(workdir: Path, main: str, engine: str,
                  texinputs: tuple[str, ...] = ()) -> tuple[dict, dict]:
    """Compile ``workdir/main`` with the layout probe; (compile result, probe)."""
    from lib.paper.latex_layout import compile_project
    result = compile_project(workdir, engine=engine, main=main, pretex=PROBE_PRETEX,
                             texinputs=texinputs)
    probe_path = workdir / (Path(main).stem + PROBE_FILE_SUFFIX)
    probe = _parse_probe(probe_path.read_text(encoding='utf-8', errors='replace')
                         if probe_path.is_file() else '')
    return result, probe


def measure_layout(sample_dir: Path, sample: str, engine: str = 'pdflatex') -> dict:
    """The official sample's layout (for pinning an edition)."""
    result, probe = probe_compile(sample_dir, sample, engine)
    if not probe.get('begin'):
        raise RuntimeError(f'official sample {sample} did not compile with the probe: '
                           f'{result.get("status")} {result.get("errors")}')
    return {phase: {key: value for key, value in (probe.get(phase) or {}).items()
                    if key in _LAYOUT_KEYS} for phase in ('begin', 'end')}


def _row(check: str, ok: bool, detail: str = '', **extra) -> dict:
    return {'check': check, 'ok': bool(ok), 'detail': detail, **extra}


def _anonymity_rows(ed: dict, text: str, pdf: Path, source: str, identities) -> list[dict]:
    from pypdf import PdfReader
    try:
        info = PdfReader(str(pdf)).metadata or {}
        author = str(info.get('/Author') or '').strip()
    except Exception as exc:  # noqa: BLE001
        author = f'(unreadable: {exc})'
    return _rb.call(
        'longform_anonymity_rows',
        {
            'ed': ed,
            'pdf_text': text or '',
            'pdf_author': author,
            'source': source or '',
            'identities': [str(x) for x in (identities or ())],
        },
        sanitize=True,
    )


def _required_rows(ed: dict, source: str, stage: str, track: str) -> list[dict]:
    return _rb.call(
        'longform_required_rows',
        {'ed': ed, 'source': source or '', 'stage': stage, 'track': track},
        sanitize=True,
    )


def _template_rows(ed: dict, fls: Path, build: Path, catalogue: dict) -> list[dict]:
    return _rb.call(
        'longform_template_rows',
        {'ed': ed, 'fls': str(fls), 'build': str(build), 'catalogue': catalogue},
        sanitize=True,
    )


def _layout_row(ed: dict, probe: dict) -> dict:
    return _rb.call('longform_layout_row', {'ed': ed, 'probe': probe}, sanitize=True)


def _style_options(ed: dict, source: str) -> set[str]:
    return set(_rb.call('longform_style_options', {'ed': ed, 'source': source or ''}, sanitize=True))


def _track_row(ed: dict, source: str, track: str) -> dict:
    return _rb.call('longform_track_row', {'ed': ed, 'source': source or '', 'track': track}, sanitize=True)


def _compiled_track_row(ed: dict, probe: dict, track: str) -> dict:
    return _rb.call('longform_compiled_track_row', {'probe': probe, 'track': track}, sanitize=True)


def _mode_row(ed: dict, source: str, stage: str) -> dict:
    return _rb.call('longform_mode_row', {'ed': ed, 'source': source or '', 'stage': stage}, sanitize=True)


def check_paper(paper_dir: str | Path, main: str, ed: dict, *, stage: str = 'submission',
                track: str = '', paper_type: str | None = None, identities=(),
                engine: str | None = None, page_limit: int | None = None,
                submission_ready: bool = True, draft_label: str = '',
                catalogue: dict | None = None, keep: str | Path | None = None,
                texinputs: tuple[str, ...] = (), portfolio_policy: str | None = None,
                commitment_venue: str | None = None, freshness_check=None) -> dict:
    """Run every conformance check on a scratch copy of ``paper_dir``."""
    from lib.longform.documents import venue_registry as reg
    from lib.longform.documents.existing_draft import snapshot
    from lib.longform.documents.render import pdf_pages, pdf_text
    catalogue = catalogue or reg.load_catalogue()
    terms = reg._terms(ed, paper_type=paper_type, track=track or None, stage=stage)
    limit = min(page_limit or terms['page_limit'], terms['page_limit'])
    scratch_root = Path(keep) if keep else Path(tempfile.mkdtemp(prefix='conformance-'))
    build = scratch_root / 'build'
    snapshot(Path(paper_dir), build, exclude=('*.pdf.part',))
    exempt = tuple((ed.get('exempt_sections') or {}).get('headings') or ())
    marked_at = mark_body_end_in_tree(build, main, exempt)
    source = expanded_source(build, main).replace('\\' + BODY_END_MACRO + '{}', '')
    engine = str(_rb.call(
        'longform_detect_engine',
        {'ed': ed, 'source': source, 'explicit': engine},
        sanitize=True,
    ))
    search = tuple(entry if Path(entry.rstrip('/')).is_absolute()
                   else f'{build}/{entry}' for entry in texinputs)
    freshness = (freshness_check or reg.check_freshness)(ed)
    result, probe = probe_compile(build, main, engine, search)
    rows = [_row('template.edition-status', ed.get('status') == 'pinned',
                 f'edition status {ed.get("status")!r}; only a pinned edition can be ready'),
            _row('template.freshness', freshness.get('verdict') == 'current',
                 f'official archive/rules freshness: {freshness.get("verdict")}'),
            _row('compile', result.get('status') == 'success' and bool(result.get('pdf'))
                 and not result.get('errors'),
                 f'{result.get("status")}' + (f': {result.get("errors")[:2]}'
                                              if result.get('errors') else ''))]
    stem = Path(main).stem
    from lib.paper.checks import run_tex_checks
    tex_rows = run_tex_checks(build, main, log=build / f'{stem}.log')
    tex_failures = [r for r in tex_rows if r['severity'] in ('error', 'warning')]
    rows.append(_row('tex-layout', not tex_failures,
                     '; '.join(f'{r["code"]}: {r["message"]}' for r in tex_failures)
                     or 'no TeX length/overfull diagnostics'))
    rows += _template_rows(ed, build / f'{stem}.fls', build.resolve(), catalogue)
    allowed = tuple(ed.get('allowed_layout_commands') or ())
    body_end_char = _rb.call(
        'longform_body_end_char_in_source',
        {'source': source, 'exempt': list(exempt)},
    )
    overrides = layout_overrides(source, allowed, body_end_char)
    blocking = [item for item in overrides if 'after the page-limited body' not in item]
    rows.append(_row('template.no-overrides', not blocking, '; '.join(overrides) or
                     'no geometry, font or spacing override in the sources'))
    forb_row = _rb.call('longform_forbidden_packages_row', {'ed': ed, 'source': source}, sanitize=True)
    if forb_row is not None:
        rows.append(forb_row)
    rows.append(_layout_row(ed, probe))
    rows.append(_mode_row(ed, source, stage))
    if ed['venue'] == 'neurips':
        rows.append(_compiled_track_row(ed, probe, terms['track']))
    else:
        rows.append(_track_row(ed, source, terms['track']))
    pdf = Path(result['pdf']) if result.get('pdf') else None
    body_end = probe.get('bodyend')
    pages = pdf_pages(pdf) if pdf else 0
    float_pages = probe.get('bodyfloat_pages', [])
    if (not marked_at or probe.get('bodyend_count') != 1 or body_end is None
            or not 1 <= body_end <= pages
            or probe.get('bodyfloat_count', 0) != len(float_pages)
            or any(not 1 <= page <= pages for page in float_pages)):
        rows.append(_row('page-limit', False,
                         'body marker placement or float shipout evidence could not be verified',
                         status='unverifiable'))
    else:
        counted_end = max([body_end, *float_pages])
        detail = (f'body ends on page {body_end} of {pages}; body float pages {float_pages}; '
                  f'{stage} limit {limit} ({terms["paper_type"]}); '
                  f'exempt headings {list(exempt)}')
        rows.append(_row('page-limit', counted_end <= limit, detail,
                         status='pass' if counted_end <= limit else 'measured_violation'))
    total = (ed.get('max_total_pages') or {}).get(stage)
    if total and pages:
        rows.append(_row('page-limit.total', pages <= total,
                         f'{pages} pages in total; at most {total} allowed'))
    from .content_rules import content_rule_rows
    rows.extend(content_rule_rows(ed, source, stage=stage, track=terms['track'],
                                  pages=pages, page_limit=limit))
    text = pdf_text(pdf) if pdf else ''
    anonymous = (ed['anonymity'].get('double_blind') and stage == 'submission'
                 and track not in (ed['anonymity'].get('single_blind_tracks') or ()))
    if anonymous and pdf:
        rows += _anonymity_rows(ed, text, pdf, source, identities)
    rows += _required_rows(ed, source, stage, terms['track'])
    from .portfolio_policy import assess
    portfolio = assess(portfolio_policy, ed['venue'], commitment_venue=commitment_venue,
                       paper_type=terms['paper_type'])
    rows.append(_row('portfolio-policy', portfolio['submission_ready'],
                     '; '.join(portfolio['failures']) or portfolio.get('detail')
                     or 'official CCF A evidence verified'))
    passed = all(row['ok'] for row in rows)
    report = {
        'edition': ed['id'], 'conference': ed['conference'], 'stage': stage,
        'track': terms['track'], 'paper_type': terms['paper_type'], 'page_limit': limit,
        'engine': engine, 'body_end_marked_at': marked_at, 'pages': pages,
        'body_pages': body_end, 'body_float_pages': float_pages, 'pdf': str(pdf) if pdf else '',
        'pdf_sha256': _sha(pdf) if pdf else '', 'rows': rows, 'passed': passed,
        'failures': [f'{row["check"]}: {row["detail"]}' for row in rows if not row['ok']],
        'submission_ready': passed and submission_ready, 'draft_label': draft_label,
        'portfolio': portfolio, 'freshness': freshness,
        'limitations': ['Static identity and URL checks are not a guarantee of anonymity.',
                        'Layout is probed at document boundaries, not every local group.',
                        'A passing gate is not a guarantee of venue acceptance.'],
        'policy_conflicts': ed.get('policy_conflicts') or [],
        'manual_review': [row for row in rows if row.get('status') == 'manual_review'],
        'input_main_sha256': _sha(Path(paper_dir) / main),
    }
    if not keep:
        shutil.rmtree(scratch_root, ignore_errors=True)
    return report

"""Render QA for staged documents: assemble, compile, and gate the PDF.

Responsibility: build a self-contained LaTeX directory from the template kit,
figures, bibliography and drafted sections; compile it with the paper
toolchain owner (``lib.paper.latex_layout.compile_project``); and report every
render defect the gates refuse: TeX errors, overfull boxes, undefined
references/citations, body pages over the limit (a ``\\label`` at the end of
the page-limited body, read back from the ``.aux``), template drift from the
fetched kit, and the paper quality owner's source/figure/font/DPI rows
(``lib.paper.checks``).

Entry points: ``assemble``, ``compile_and_check``, ``pdf_text``.
"""
from __future__ import annotations

import csv
import hashlib
import json
import re
import shutil
import subprocess
from pathlib import Path

__all__ = ['assemble', 'compile_and_check', 'pdf_text', 'BODY_END_LABEL',
           'body_end_location', 'page_overrun_message',
           'generate_vector_figures', 'build_paper_slide_material',
           'export_paper_slides']

BODY_END_LABEL = 'tofu-pipeline-body-end'
_OVERFULL_RE = re.compile(r'^Overfull \\[hv]box \(([\d.]+)pt too \w+\)(.*)$',
                          re.MULTILINE)
_UNDEFINED_RE = re.compile(
    r"LaTeX Warning: (?:Reference|Citation) `([^']+)' on page \d+ undefined")
_NATBIB_UNDEFINED_RE = re.compile(
    r"Package natbib Warning: Citation `([^']+)' on page \d+ undefined")
_BODY_END_RE = re.compile(
    r'\\newlabel\{' + re.escape(BODY_END_LABEL) + r'\}\{\{[^}]*\}\{(\d+)\}'
    r'(?:\{((?:[^{}]|\{[^{}]*\})*)\}\{([^}]*)\})?')


def body_end_location(aux: str) -> tuple[int, str, bool] | None:
    """(page, enclosing section title, unnumbered) of the body-end label."""
    match = _BODY_END_RE.search(aux)
    if not match:
        return None
    return (int(match.group(1)), match.group(2) or '',
            bool(re.match(r'(?:sub){0,2}section\*', match.group(3) or '')))


def page_overrun_message(aux: str, page_limit: int, exempt: tuple[str, ...]) -> str:
    """The page-limit failure, naming an unnumbered section the venue does not
    exempt when the body ends inside one (often a renamed required statement)."""
    page, title, unnumbered = body_end_location(aux)
    message = f'body ends on page {page}, over the {page_limit}-page limit'
    if unnumbered and title:
        message += (f'; the page-limited body ends inside the unnumbered section {title!r}, '
                    f'which this venue does not exempt (exempt headings: {list(exempt)}); '
                    'if it is one of those statements, use the venue\'s heading')
    return message


def figure_block(figure: dict) -> str:
    width = '\\linewidth'
    return ('\\begin{figure}[t]\n\\centering\n'
            f'\\includegraphics[width={width}]{{{figure["file"]}}}\n'
            f'\\caption{{{figure["caption"]}}}\n'
            f'\\label{{{figure["label"]}}}\n\\end{{figure}}\n')


def assemble(build: Path, *, doc_type, brief: dict, kit: dict, kit_dir: Path,
             paper_dir: Path, sections: dict, outline: dict, figures: list,
             bib_text: str) -> Path:
    """Write ``build/main.tex`` and its inputs; return the build directory."""
    from lib.longform.documents.venues import frame_main_tex
    if build.exists():
        shutil.rmtree(build)
    build.mkdir(parents=True)
    for leaf in kit.get('files') or {}:
        shutil.copy2(kit_dir / leaf, build / leaf)
    for figure in figures:
        target = build / figure['file']
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(paper_dir / figure['file'], target)
    (build / 'references.bib').write_text(bib_text, encoding='utf-8')
    by_label = {figure['label']: figure for figure in figures}
    titles = {row['id']: row['title'] for row in outline['sections']}
    parts = []
    for section_id, _default in doc_type.sections:
        if section_id == 'abstract':
            continue
        text = sections[section_id]
        floats = ''.join(figure_block(by_label[label]) for label in
                         next(row for row in outline['sections']
                              if row['id'] == section_id).get('figures') or [])
        parts.append(f'\\section{{{titles[section_id]}}}\n'
                     f'\\label{{sec:{section_id}}}\n{floats}{text}\n')
        if section_id == doc_type.body_end_after:
            parts.append(f'\\label{{{BODY_END_LABEL}}}\n')
    body = '\n'.join(parts)
    if doc_type.needs_venue:
        tex = frame_main_tex(kit.get('family') or brief['venue'], kit, title=brief['title'],
                             authors=brief.get('authors') or 'Anonymous',
                             abstract=sections['abstract'], body=body, bibfile='references')
    else:
        template = (paper_dir / brief['main_template']).read_text(encoding='utf-8')
        tex = template.replace('%%BODY%%', body)
    (build / 'main.tex').write_text(tex, encoding='utf-8')
    return build


def _sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pdf_text(pdf: Path) -> str:
    tool = shutil.which('pdftotext')
    if tool:
        proc = subprocess.run([tool, '-enc', 'UTF-8', '-layout', str(pdf), '-'],
                              capture_output=True, text=True, check=False)
        if proc.returncode == 0:
            return proc.stdout
    from pypdf import PdfReader
    return '\n'.join(page.extract_text() or '' for page in PdfReader(str(pdf)).pages)


def pdf_pages(pdf: Path) -> int:
    from pypdf import PdfReader
    return len(PdfReader(str(pdf)).pages)


_USEPACKAGE_RE = re.compile(r'\\usepackage(?:\[[^\]]*\])?\{([^}]*)\}')


def forbidden_package_uses(build: Path, main: str, forbidden: tuple[str, ...]) -> list[str]:
    """Venue-forbidden packages the document's own sources load."""
    from lib.longform.documents.existing_draft import expand
    text = expand(build, main)
    used = {name.strip() for group in _USEPACKAGE_RE.findall(text) for name in group.split(',')}
    return sorted(used & set(forbidden))


_REQUIRE_RE = re.compile(r'\\RequirePackage(?:\[[^\]]*\])?\{([^}]*)\}')


def missing_kit_packages(build: Path, kit: dict) -> list[str]:
    """Packages the kit's style files require that neither the kit nor the TeX
    installation provides (ICML's ``forloop``). Without a toolchain the
    compile reports the failure itself."""
    from lib.paper import latex_layout
    shipped = {Path(leaf).stem for leaf in kit.get('files') or {}}
    required = set()
    for leaf in kit.get('files') or {}:
        if leaf.endswith(('.sty', '.cls')) and (build / leaf).is_file():
            for group in _REQUIRE_RE.findall((build / leaf).read_text(
                    encoding='utf-8', errors='replace')):
                required.update(name.strip() for name in group.split(',') if name.strip())
    wanted = sorted(required - shipped)
    if not wanted:
        return []
    found = latex_layout.kpsewhich([f'{name}.sty' for name in wanted])
    if found is None:
        return []
    return [name for name in wanted if f'{name}.sty' not in found]


def compile_and_check(build: Path, *, engine: str, page_limit: int,
                      kit: dict, main: str = 'main.tex',
                      forbidden_packages: tuple[str, ...] = ()) -> dict:
    """Compile and return the QA report; ``failures`` empty means clean."""
    from lib.paper.checks import run_pdf_file_checks, run_source_checks
    from lib.paper.latex_layout import compile_project
    stem = Path(main).with_suffix('')
    missing = missing_kit_packages(build, kit)
    if missing:
        return {'compile_status': 'missing-packages', 'engine': engine, 'errors': [],
                'failures': [f'the official kit requires {missing}, which this TeX '
                             f'installation lacks; install with: tlmgr install '
                             f'{" ".join(missing)}']}
    result = compile_project(build, engine=engine, main=main)
    failures: list[str] = []
    report = {'compile_status': result.get('status'), 'engine': engine,
              'errors': result.get('errors') or []}
    # latexmk also exits nonzero for warnings it cannot resolve (undefined
    # citations); a PDF without TeX errors is checked below instead.
    if not result.get('pdf') or result.get('errors'):
        failures.append(f'compile {result.get("status")}: '
                        + '; '.join(result.get('errors') or [])[:2000])
        report['failures'] = failures
        return report
    log = Path(result['log']).read_text(encoding='utf-8', errors='replace')
    overfull = [f'{amount}pt{where}'.strip() for amount, where in
                _OVERFULL_RE.findall(log)]
    undefined = sorted(set(_UNDEFINED_RE.findall(log))
                       | set(_NATBIB_UNDEFINED_RE.findall(log)))
    blg = build / stem.with_suffix('.blg')
    if blg.is_file():
        bib_errors = re.findall(r'^(.*)---line \d+ of file', blg.read_text(
            encoding='utf-8', errors='replace'), re.MULTILINE)
        if bib_errors:
            failures.append(f'BibTeX errors: {bib_errors}')
    if overfull:
        failures.append(f'{len(overfull)} overfull box(es): {overfull}')
    if undefined:
        failures.append(f'undefined references/citations: {undefined}')
    aux_path = build / stem.with_suffix('.aux')
    aux = aux_path.read_text(encoding='utf-8', errors='replace') if aux_path.is_file() else ''
    match = _BODY_END_RE.search(aux)
    pdf = Path(result['pdf'])
    pages = pdf_pages(pdf)
    body_pages = int(match.group(1)) if match else pages
    if body_pages > page_limit:
        failures.append(page_overrun_message(aux, page_limit,
                                             tuple(kit.get('unlimited_sections') or ()))
                        if match else f'body ends on page {body_pages}, over the '
                        f'{page_limit}-page limit')
    drift = sorted(leaf for leaf, digest in (kit.get('files') or {}).items()
                   if not (build / leaf).is_file() or _sha(build / leaf) != digest)
    if drift:
        failures.append(f'template files differ from the fetched official kit: {drift}')
    banned = forbidden_package_uses(build, main, forbidden_packages)
    if banned:
        failures.append(f'the venue forbids packages {banned}')
    from lib.longform.documents.existing_draft import reachable_tex
    compiled = reachable_tex(build, main)
    # The tree may carry files the document never inputs (a vendored template
    # sample, old drafts); only the compiled sources are this paper's defects.
    source_rows = [row for row in run_source_checks(build, main)
                   if not row.get('file') or not row['file'].endswith(('.tex', '.ltx'))
                   or row['file'] in compiled]
    pdf_rows = run_pdf_file_checks(pdf)
    for row in source_rows + pdf_rows:
        if row['severity'] in ('error', 'warning'):
            failures.append(f'{row["code"]}: {row["message"]}'
                            + (f' ({row["file"]}:{row["line"]})' if row.get('file') else ''))
    report.update({
        'pdf': str(pdf), 'pdf_sha256': _sha(pdf), 'pages': pages,
        'body_pages': body_pages, 'page_limit': page_limit,
        'overfull': overfull, 'undefined': undefined,
        'quality_rows': source_rows + pdf_rows, 'failures': failures,
    })
    return report


# ── Pure-vector TikZ/pgfplots figure generator ──────────────────────────────

_OKABE_ITO = (
    ('oiBlue', '0072B2'),
    ('oiOrange', 'D55E00'),
    ('oiGreen', '009E73'),
    ('oiPurple', 'CC79A7'),
    ('oiAmber', 'E69F00'),
    ('oiSky', '56B4E9'),
)


def _tex_escape(text: str) -> str:
    out = str(text or '')
    for ch, rep in (('\\', r'\textbackslash{}'), ('_', r'\_'), ('%', r'\%'),
                    ('&', r'\&'), ('#', r'\#'), ('$', r'\$')):
        out = out.replace(ch, rep)
    return out


def _compile_standalone_figure(tex_path: Path, *, render_png: bool = True) -> dict:
    """Compile one standalone pgfplots figure to vector PDF (+ optional PNG preview)."""
    from lib.paper.checks import run_pdf_file_checks
    pdflatex = shutil.which('pdflatex')
    if not pdflatex:
        raise RuntimeError('pdflatex is required to compile pure-vector figures')
    proc = subprocess.run(
        [pdflatex, '-interaction=nonstopmode', '-halt-on-error', tex_path.name],
        cwd=str(tex_path.parent), capture_output=True, text=True, check=False, timeout=90,
    )
    pdf = tex_path.with_suffix('.pdf')
    if proc.returncode != 0 or not pdf.is_file():
        tail = '\n'.join((proc.stdout or '').splitlines()[-25:])
        raise RuntimeError(f'figure {tex_path.name} failed to compile:\n{tail}')
    for ext in ('.aux', '.log'):
        aux = tex_path.with_suffix(ext)
        if aux.is_file():
            aux.unlink()
    checks = run_pdf_file_checks(pdf)
    png_path = ''
    if render_png and shutil.which('pdftoppm'):
        stem = tex_path.with_suffix('')
        subprocess.run(
            ['pdftoppm', '-png', '-r', '200', '-singlefile', str(pdf), str(stem)],
            capture_output=True, text=True, check=False, timeout=60,
        )
        cand = tex_path.with_suffix('.png')
        if cand.is_file():
            png_path = str(cand)
    return {
        'tex': str(tex_path),
        'pdf': str(pdf),
        'png': png_path,
        'pdf_checks': checks,
        'warnings': [r for r in checks if r.get('severity') in ('error', 'warning')],
    }


def _arm_bar_figure_tex(summary: dict) -> tuple[str, str]:
    """Generate standalone pgfplots bar+error-bar chart from ``results/summary.json``."""
    metric = str(summary.get('primary_metric') or 'score')
    arms = summary.get('arms') or {}
    if isinstance(arms, dict):
        items = [(name, row) for name, row in arms.items() if isinstance(row, dict)]
    elif isinstance(arms, list):
        items = [(str(row.get('name') or f'arm_{i}'), row)
                 for i, row in enumerate(arms) if isinstance(row, dict)]
    else:
        items = []
    if not items:
        return '', ''
    labels, coords = [], []
    for name, row in items:
        val = row.get('mean')
        if val is None:
            val = row.get(metric)
        if not isinstance(val, (int, float)):
            continue
        err = row.get('std') if isinstance(row.get('std'), (int, float)) else (
            row.get('ci95') if isinstance(row.get('ci95'), (int, float)) else 0.0)
        safe_label = _tex_escape(name.replace('_', ' '))
        labels.append(safe_label)
        coords.append(f'({safe_label},{val:.4g}) +- (0,{err:.4g})')
    if not coords:
        return '', ''
    colors = '\n'.join(f'\\definecolor{{{n}}}{{HTML}}{{{h}}}' for n, h in _OKABE_ITO)
    tex = (
        '\\documentclass[border=4pt]{standalone}\n'
        '\\usepackage{pgfplots}\n'
        '\\pgfplotsset{compat=1.18}\n'
        f'{colors}\n'
        '\\begin{document}\n'
        '\\begin{tikzpicture}\n'
        '\\begin{axis}[\n'
        '  ybar, bar width=18pt, width=10.5cm, height=6.0cm,\n'
        '  enlarge x limits=0.22, ymajorgrids=true, grid style={dashed,gray!35},\n'
        f'  ylabel={{{_tex_escape(metric.replace("_", " "))}}},\n'
        f'  symbolic x coords={{{",".join(labels)}}},\n'
        '  xtick=data, x tick label style={font=\\small, rotate=12, anchor=east},\n'
        '  nodes near coords, every node near coord/.append style={font=\\scriptsize, yshift=3pt},\n'
        '  axis lines*=left, tick align=outside,\n'
        ']\n'
        '\\addplot+[fill=oiBlue!80, draw=oiBlue, error bars/.cd, y dir=both, y explicit] coordinates {\n'
        '  ' + '\n  '.join(coords) + '\n'
        '};\n'
        '\\end{axis}\n'
        '\\end{tikzpicture}\n'
        '\\end{document}\n'
    )
    best_name, best_row = max(
        [(n, r) for n, r in items if isinstance(r.get('mean', r.get(metric)), (int, float))],
        key=lambda kv: kv[1].get('mean', kv[1].get(metric)),
    )
    best_val = best_row.get('mean', best_row.get(metric))
    caption = (f'Comparison across experimental arms on {metric.replace("_", " ")} '
               f'(highest observed value: {best_name} at {best_val:.4g}).')
    return tex, caption


def _csv_curve_figure_tex(csv_path: Path) -> tuple[str, str]:
    """Generate standalone pgfplots multi-series line chart from a numeric CSV."""
    with csv_path.open('r', encoding='utf-8', newline='') as handle:
        reader = csv.DictReader(handle)
        rows = list(reader)
        headers = list(reader.fieldnames or [])
    if len(headers) < 2 or len(rows) < 2:
        return '', ''
    x_col = headers[0]
    y_cols = []
    for col in headers[1:]:
        try:
            float(rows[0][col])
            y_cols.append(col)
        except (TypeError, ValueError):
            continue
    if not y_cols:
        return '', ''
    colors = '\n'.join(f'\\definecolor{{{n}}}{{HTML}}{{{h}}}' for n, h in _OKABE_ITO)
    plots = []
    marks = ('*', 'square*', 'triangle*', 'diamond*', 'o', 'pentagon*')
    for idx, col in enumerate(y_cols[:len(_OKABE_ITO)]):
        cname = _OKABE_ITO[idx][0]
        pts = []
        for row in rows:
            try:
                xv = float(row[x_col])
                yv = float(row[col])
                pts.append(f'({xv:g},{yv:g})')
            except (TypeError, ValueError):
                continue
        if not pts:
            continue
        plots.append(
            f'\\addplot[color={cname}, thick, mark={marks[idx]}, mark size=1.6pt] '
            f'coordinates {{{" ".join(pts)}}};\n'
            f'\\addlegendentry{{{_tex_escape(col.replace("_", " "))}}}'
        )
    if not plots:
        return '', ''
    tex = (
        '\\documentclass[border=4pt]{standalone}\n'
        '\\usepackage{pgfplots}\n'
        '\\pgfplotsset{compat=1.18}\n'
        f'{colors}\n'
        '\\begin{document}\n'
        '\\begin{tikzpicture}\n'
        '\\begin{axis}[\n'
        '  width=10.5cm, height=6.2cm, grid=major, grid style={dashed,gray!35},\n'
        f'  xlabel={{{_tex_escape(x_col.replace("_", " "))}}},\n'
        '  ylabel={Value},\n'
        '  legend pos=north east, legend style={font=\\scriptsize, draw=gray!40},\n'
        '  axis lines*=left, tick align=outside,\n'
        ']\n'
        + '\n'.join(plots) + '\n'
        '\\end{axis}\n'
        '\\end{tikzpicture}\n'
        '\\end{document}\n'
    )
    caption = (f'Progression of {", ".join(c.replace("_", " ") for c in y_cols[:len(_OKABE_ITO)])} '
               f'versus {x_col.replace("_", " ")} from {csv_path.name}.')
    return tex, caption


def generate_vector_figures(
    paper_dir: str | Path,
    *,
    summary_path: str | Path | None = None,
    csv_paths: list[str | Path] | None = None,
    out_dir: str | Path | None = None,
    render_png: bool = True,
) -> dict:
    """Build publication-grade pure-vector TikZ/pgfplots PDF figures (+ PNGs)
    from experiment outputs without requiring matplotlib."""
    root = Path(paper_dir).resolve()
    fig_dir = Path(out_dir).resolve() if out_dir else root / 'figures'
    fig_dir.mkdir(parents=True, exist_ok=True)
    generated: list[dict] = []

    sum_file = Path(summary_path).resolve() if summary_path else root / 'results' / 'summary.json'
    if sum_file.is_file():
        summary = json.loads(sum_file.read_text(encoding='utf-8'))
        tex, caption = _arm_bar_figure_tex(summary)
        if tex:
            tex_path = fig_dir / 'arms_comparison.tex'
            tex_path.write_text(tex, encoding='utf-8')
            compiled = _compile_standalone_figure(tex_path, render_png=render_png)
            rel_pdf = str(Path(compiled['pdf']).relative_to(root)) if Path(compiled['pdf']).is_relative_to(root) else compiled['pdf']
            generated.append({
                'label': 'fig:arms_comparison',
                'file': rel_pdf,
                'caption': caption,
                **compiled,
            })

    csv_list = [Path(p).resolve() for p in (csv_paths or [])]
    if not csv_list and (root / 'results').is_dir():
        csv_list = sorted((root / 'results').glob('*.csv'))
    for csv_file in csv_list:
        if not csv_file.is_file():
            continue
        tex, caption = _csv_curve_figure_tex(csv_file)
        if not tex:
            continue
        stem = re.sub(r'[^A-Za-z0-9_]+', '_', csv_file.stem).strip('_') or 'curve'
        tex_path = fig_dir / f'{stem}.tex'
        tex_path.write_text(tex, encoding='utf-8')
        compiled = _compile_standalone_figure(tex_path, render_png=render_png)
        rel_pdf = str(Path(compiled['pdf']).relative_to(root)) if Path(compiled['pdf']).is_relative_to(root) else compiled['pdf']
        generated.append({
            'label': f'fig:{stem}',
            'file': rel_pdf,
            'caption': caption,
            **compiled,
        })

    return {'paper_dir': str(root), 'figures_dir': str(fig_dir), 'figures': generated}


# ── Paper → Conference Slides Bridge ────────────────────────────────────────

def build_paper_slide_material(
    paper_dir: str | Path,
    *,
    png_dir: str | Path | None = None,
) -> dict:
    """Extract lossless authoritative Markdown material + rendered figure PNGs
    from a delivered paper directory for ``lib.slides.recipe.build_deck_from_topic``."""
    root = Path(paper_dir).resolve()
    delivered = root / 'delivered' if (root / 'delivered').is_dir() else root
    manifest_path = delivered / 'manifest.json'
    manifest = json.loads(manifest_path.read_text(encoding='utf-8')) if manifest_path.is_file() else {}
    brief_path = root / 'document_brief.json'
    brief = json.loads(brief_path.read_text(encoding='utf-8')) if brief_path.is_file() else {}
    dossier_path = root / 'dossier.json'
    dossier = json.loads(dossier_path.read_text(encoding='utf-8')) if dossier_path.is_file() else {}

    title = str(manifest.get('title') or brief.get('title') or root.name).strip()
    venue = str(
        (manifest.get('template') or {}).get('conference')
        or (manifest.get('template') or {}).get('edition')
        or brief.get('venue')
        or 'Academic Conference'
    ).strip()

    sections_md: list[str] = [f'# {title}', '', f'- Venue: {venue}']
    if brief.get('goal'):
        sections_md.append(f'- Core Goal: {brief["goal"]}')
    sections_md.append('')

    # Prefer structured sections from the latest revision artifact or render artifact,
    # falling back to PDF text extraction so slides work on any delivered paper.
    revise_art = root / '.pipeline' / 'artifacts' / '08-revise.json'
    render_art = root / '.pipeline' / 'artifacts' / '09-render.json'
    sec_map: dict[str, str] = {}
    for candidate in (render_art, revise_art):
        if candidate.is_file():
            data = json.loads(candidate.read_text(encoding='utf-8'))
            if isinstance(data.get('sections'), dict) and data['sections']:
                sec_map = data['sections']
                break
    if sec_map:
        for sid, body in sec_map.items():
            heading = sid.replace('_', ' ').title()
            clean = re.sub(r'\\(?:citep|citet|cite)\*?\{([^}]*)\}', r'[\1]', str(body))
            clean = clean.replace(r'\%', '%').replace(r'\_', '_').replace('~', ' ')
            sections_md += [f'## {heading}', '', clean.strip(), '']
    else:
        pdfs = sorted(delivered.glob('*.pdf'))
        if pdfs:
            sections_md += ['## Paper Full Text', '', pdf_text(pdfs[0]).strip(), '']

    # Attach exact verified facts & figure captions from dossier.json.
    facts = [f for f in (dossier.get('facts') or []) if f.get('status') in ('confirmed', 'sourced')]
    if facts:
        sections_md += ['## Verified Quantitative Facts', '']
        for f in facts:
            sections_md.append(f'- {f.get("text", "")}')
        sections_md.append('')

    # Render figure PDFs to crisp PNGs so the slide deck can embed real paper figures.
    fig_out = Path(png_dir).resolve() if png_dir else delivered / 'slide_figures'
    fig_out.mkdir(parents=True, exist_ok=True)
    figure_pngs: list[str] = []
    figures = list(dossier.get('figures') or [])
    if figures:
        sections_md += ['## Paper Figures', '']
    for idx, fig in enumerate(figures, 1):
        rel = str(fig.get('file') or '')
        cap = str(fig.get('caption') or '')
        sections_md.append(f'Figure {idx}: {cap}')
        src = None
        for base in (delivered / 'source', root):
            cand = base / rel
            if cand.is_file():
                src = cand
                break
        if src is None:
            continue
        if src.suffix.lower() in ('.png', '.jpg', '.jpeg'):
            dst = fig_out / src.name
            shutil.copy2(src, dst)
            figure_pngs.append(str(dst))
        elif src.suffix.lower() == '.pdf' and shutil.which('pdftoppm'):
            stem = fig_out / src.stem
            subprocess.run(
                ['pdftoppm', '-png', '-r', '200', '-singlefile', str(src), str(stem)],
                capture_output=True, text=True, check=False, timeout=60,
            )
            png = fig_out / f'{src.stem}.png'
            if png.is_file():
                figure_pngs.append(str(png))

    return {
        'title': title,
        'venue': venue,
        'material': '\n'.join(sections_md).strip() + '\n',
        'figure_pngs': figure_pngs,
        'delivered_dir': str(delivered),
    }


def export_paper_slides(
    paper_dir: str | Path,
    *,
    workdir: str | Path | None = None,
    lang: str = 'en',
    max_pages: int = 10,
    style: str = 'academic',
    model: str | None = None,
    owner_user_id: int | None = None,
    emit=None,
) -> dict:
    """Build a conference talk PPTX from a delivered paper via ``lib/slides/recipe.py``."""
    from lib.slides.recipe import build_deck_from_topic

    root = Path(paper_dir).resolve()
    delivered = root / 'delivered' if (root / 'delivered').is_dir() else root
    slides_work = Path(workdir).resolve() if workdir else root / '.pipeline' / 'slides'
    slides_work.mkdir(parents=True, exist_ok=True)
    bundle = build_paper_slide_material(root, png_dir=slides_work / 'figures')
    (slides_work / 'slide_material.md').write_text(bundle['material'], encoding='utf-8')

    result = build_deck_from_topic(
        bundle['title'],
        str(slides_work),
        lang=lang,
        style=style,
        max_pages=max_pages,
        model=model,
        owner_user_id=owner_user_id,
        image_urls=bundle['figure_pngs'] or None,
        material=bundle['material'],
        emit=emit,
    )
    pptx_src = Path(str(result.get('pptx_path') or result.get('pptx') or ''))
    if not pptx_src.is_file():
        found = sorted(slides_work.rglob('*.pptx'))
        pptx_src = found[0] if found else pptx_src
    delivered.mkdir(parents=True, exist_ok=True)
    pptx_dst = delivered / 'conference_talk.pptx'
    if pptx_src.is_file():
        shutil.copy2(pptx_src, pptx_dst)
    summary = {
        'title': bundle['title'],
        'venue': bundle['venue'],
        'pptx': str(pptx_dst) if pptx_dst.is_file() else str(pptx_src),
        'workdir': str(slides_work),
        'figures_embedded': bundle['figure_pngs'],
        'result_keys': sorted(result.keys()) if isinstance(result, dict) else [],
    }
    (delivered / 'slides_manifest.json').write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding='utf-8')
    return summary

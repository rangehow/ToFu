"""Render QA for staged documents: assemble, compile, and gate the PDF (Rust-backed pure logic)."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess

from lib.research import _rust_bridge as _rb

__all__ = ['assemble', 'compile_and_check', 'pdf_text', 'BODY_END_LABEL',
           'body_end_location', 'page_overrun_message',
           'generate_vector_figures', 'build_paper_slide_material',
           'export_paper_slides']

BODY_END_LABEL = 'tofu-pipeline-body-end'


def body_end_location(aux: str) -> tuple[int, str, bool] | None:
    """(page, enclosing section title, unnumbered) of the body-end label."""
    res = _rb.call('longform_body_end_location', {'aux': aux or ''})
    if res is None:
        return None
    return int(res[0]), str(res[1]), bool(res[2])


def page_overrun_message(aux: str, page_limit: int, exempt: tuple[str, ...]) -> str:
    """The page-limit failure, naming an unnumbered section if applicable."""
    return str(_rb.call(
        'longform_page_overrun_message',
        {'aux': aux or '', 'page_limit': int(page_limit), 'exempt': list(exempt)},
    ))


def figure_block(figure: dict) -> str:
    return str(_rb.call('longform_figure_block', {'figure': figure}, sanitize=True))


def assemble(build: Path, *, doc_type, brief: dict, kit: dict, kit_dir: Path,
             paper_dir: Path, sections: dict, outline: dict, figures: list,
             bib_text: str) -> Path:
    """Write ``build/main.tex`` and its inputs; return the build directory."""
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
    template_text = None
    if not doc_type.needs_venue:
        template_text = (paper_dir / brief['main_template']).read_text(encoding='utf-8')
    tex = str(_rb.call(
        'longform_assemble_main_tex',
        {
            'doc_type': {
                'name': doc_type.name,
                'sections': [[a, b] for a, b in doc_type.sections],
                'needs_venue': bool(doc_type.needs_venue),
                'body_end_after': doc_type.body_end_after,
            },
            'brief': brief,
            'kit': kit,
            'sections': sections,
            'outline': outline,
            'figures': figures,
            'main_template_text': template_text,
        },
        sanitize=True,
    ))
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


def forbidden_package_uses(build: Path, main: str, forbidden: tuple[str, ...]) -> list[str]:
    """Venue-forbidden packages the document's own sources load."""
    from lib.longform.documents.existing_draft import expand
    text = expand(build, main)
    return _rb.call(
        'longform_forbidden_package_uses',
        {'expanded_text': text, 'forbidden': list(forbidden)},
    )


def missing_kit_packages(build: Path, kit: dict) -> list[str]:
    """Packages the kit's style files require that neither the kit nor TeX provides."""
    from lib.paper import latex_layout
    shipped = [Path(leaf).stem for leaf in (kit.get('files') or {})]
    style_texts = [
        (build / leaf).read_text(encoding='utf-8', errors='replace')
        for leaf in (kit.get('files') or {})
        if leaf.endswith(('.sty', '.cls')) and (build / leaf).is_file()
    ]
    wanted = _rb.call(
        'longform_extract_required_packages',
        {'style_texts': style_texts, 'shipped_stems': shipped},
    )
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
    if not result.get('pdf') or result.get('errors'):
        failures.append(f'compile {result.get("status")}: '
                        + '; '.join(result.get('errors') or [])[:2000])
        report['failures'] = failures
        return report
    log = Path(result['log']).read_text(encoding='utf-8', errors='replace')
    blg_path = build / stem.with_suffix('.blg')
    blg = blg_path.read_text(encoding='utf-8', errors='replace') if blg_path.is_file() else ''
    aux_path = build / stem.with_suffix('.aux')
    aux = aux_path.read_text(encoding='utf-8', errors='replace') if aux_path.is_file() else ''
    pdf = Path(result['pdf'])
    pages = pdf_pages(pdf)
    parsed = _rb.call(
        'longform_parse_compile_logs',
        {
            'log': log,
            'blg': blg,
            'aux': aux,
            'pages': pages,
            'page_limit': int(page_limit),
            'exempt': list(kit.get('unlimited_sections') or ()),
        },
    )
    failures.extend(parsed['failures'])
    overfull = parsed['overfull']
    undefined = parsed['undefined']
    body_pages = int(parsed['body_pages'])

    drift = sorted(leaf for leaf, digest in (kit.get('files') or {}).items()
                   if not (build / leaf).is_file() or _sha(build / leaf) != digest)
    if drift:
        failures.append(f'template files differ from the fetched official kit: {drift}')
    banned = forbidden_package_uses(build, main, forbidden_packages)
    if banned:
        failures.append(f'the venue forbids packages {banned}')
    from lib.longform.documents.existing_draft import reachable_tex
    compiled = reachable_tex(build, main)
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
    tex, cap = _rb.call('longform_arm_bar_figure_tex', {'summary': summary}, sanitize=True)
    return str(tex), str(cap)


def _csv_curve_figure_tex(csv_path: Path) -> tuple[str, str]:
    text = csv_path.read_text(encoding='utf-8', errors='replace')
    tex, cap = _rb.call(
        'longform_csv_curve_figure_tex',
        {'csv_text': text, 'filename': csv_path.name},
    )
    return str(tex), str(cap)


def generate_vector_figures(
    paper_dir: str | Path,
    *,
    summary_path: str | Path | None = None,
    csv_paths: list[str | Path] | None = None,
    out_dir: str | Path | None = None,
    render_png: bool = True,
) -> dict:
    """Build publication-grade pure-vector TikZ/pgfplots PDF figures (+ PNGs)."""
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


def build_paper_slide_material(
    paper_dir: str | Path,
    *,
    png_dir: str | Path | None = None,
) -> dict:
    """Extract lossless authoritative Markdown material + rendered figure PNGs."""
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

    revise_art = root / '.pipeline' / 'artifacts' / '08-revise.json'
    render_art = root / '.pipeline' / 'artifacts' / '09-render.json'
    sec_map: dict[str, str] = {}
    for candidate in (render_art, revise_art):
        if candidate.is_file():
            data = json.loads(candidate.read_text(encoding='utf-8'))
            if isinstance(data.get('sections'), dict) and data['sections']:
                sec_map = data['sections']
                break
    fallback_pdf = ''
    if not sec_map:
        pdfs = sorted(delivered.glob('*.pdf'))
        if pdfs:
            fallback_pdf = pdf_text(pdfs[0]).strip()

    material = str(_rb.call(
        'longform_build_slide_material_md',
        {
            'title': title,
            'venue': venue,
            'goal': str(brief.get('goal') or ''),
            'sec_map': sec_map,
            'fallback_pdf_text': fallback_pdf,
            'dossier': dossier,
        },
        sanitize=True,
    ))

    fig_out = Path(png_dir).resolve() if png_dir else delivered / 'slide_figures'
    fig_out.mkdir(parents=True, exist_ok=True)
    figure_pngs: list[str] = []
    for fig in list(dossier.get('figures') or []):
        rel = str(fig.get('file') or '')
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
        'material': material,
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

"""Submission-readiness quality gate over a LIVE paper source tree — Rust-backed single path."""
from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

from lib.log import get_logger
from lib.paper._rust_bridge import call as _rust_call, sanitize_json
from lib.paper.builds.citation_audit import _STRIP_COMMENTS, audit_citations
from lib.paper.builds.contract import limit as limit
from lib.paper.builds.errors import BuildError
from lib.paper.builds.runtime import get_scheduler
from lib.paper.builds.sources import read_source

logger = get_logger(__name__)

_SOURCE_BUDGET_BYTES = 8 * 1024 * 1024
_MAX_SOURCE_FILES = 256
_MAX_SCAN_ENTRIES = 4096
_MAX_ROWS = 64
_MAX_ROWS_PER_RULE = 16
_PDF_MAX_BYTES = 256 * 1024 * 1024
_SUBPROCESS_TIMEOUT_SECONDS = 30
_SUBPROCESS_OUTPUT_BYTES = 1024 * 1024
_DPI_WARNING = 200
_DPI_ERROR = 120

_SKIP_DIRS = frozenset({'.git', '.hg', '.svn', '.tofu', '.texlive',
                        'node_modules', '__pycache__', '.venv', 'venv',
                        'build', 'dist', 'out', 'output'})

_GRAPHIC_EXTENSIONS = ('.pdf', '.png', '.jpg', '.jpeg', '.eps', '.ps',
                       '.gif', '.bmp', '.tiff', '.tif', '.svg')

_SEVERITY_RANK = {'error': 0, 'warning': 1, 'info': 2}


@dataclass
class TexSource:
    """One bounded .tex member of a scan: raw text plus comment-stripped."""
    path: str
    raw: str
    text: str


def _row(severity: str, code: str, message: str, file: str,
         line: int | None) -> dict:
    return {'severity': severity, 'code': code, 'message': message[:2000],
            'file': file[:512], 'line': line}


def read_tex_sources(root: Path, *, budget_bytes: int = _SOURCE_BUDGET_BYTES
                     ) -> tuple[list[TexSource], list[TexSource]]:
    """Read the bounded .tex/.bib set beneath root; returns (tex, bibs)."""
    root = root.resolve(strict=True)
    tex: list[TexSource] = []
    bibs: list[TexSource] = []
    budget = {'bytes': 0}
    entries = 0

    def visit(path: Path, depth: int = 0) -> None:
        nonlocal entries
        if depth > 24 or budget['bytes'] > budget_bytes:
            return
        if len(tex) + len(bibs) >= _MAX_SOURCE_FILES:
            return
        if path.is_symlink():
            return
        if path.is_dir():
            try:
                with os.scandir(path) as children:
                    for child in children:
                        entries += 1
                        if entries > _MAX_SCAN_ENTRIES:
                            return
                        if child.name.startswith('.') or child.name in _SKIP_DIRS:
                            continue
                        visit(Path(child.path), depth + 1)
            except OSError:
                return
            return
        suffix = path.suffix.lower()
        if suffix not in ('.tex', '.ltx', '.bib'):
            return
        if not path.resolve().is_relative_to(root):
            return
        if budget['bytes'] > budget_bytes:
            return
        relative = path.relative_to(root).as_posix()
        try:
            data = read_source(root, path, limit=budget_bytes - budget['bytes'] + 1)
        except (BuildError, OSError):
            return
        budget['bytes'] += len(data)
        raw = data.decode('utf-8', errors='replace')
        if suffix == '.bib':
            bibs.append(TexSource(relative, raw, raw))
        else:
            tex.append(TexSource(relative, raw, _STRIP_COMMENTS.sub('', raw)))

    visit(root)
    tex.sort(key=lambda source: source.path)
    bibs.sort(key=lambda source: source.path)
    return tex, bibs


def _graphics_resolvable(directories: list[Path], target: str) -> bool:
    target_path = Path(target)
    names = [target] if target_path.suffix else [
        target + extension for extension in _GRAPHIC_EXTENSIONS]
    for directory in directories:
        for name in names:
            try:
                candidate = (directory / name).resolve()
                if candidate.is_file():
                    return True
            except OSError:
                continue
    return False


def run_source_checks(root: Path, main_file: str, *,
                      budget_bytes: int = _SOURCE_BUDGET_BYTES
                      ) -> list[dict]:
    """Run the source-level gate on a live tree; <=64 rows, never raises."""
    root = Path(root).resolve()
    sources, bibs = read_tex_sources(root, budget_bytes=budget_bytes)

    extra_rows: list[dict] = []
    try:
        files = tuple({'path': source.path} for source in (*sources, *bibs))
        audited = audit_citations(root, files)
        for row in audited:
            if row['code'] in ('undefined_citation', 'undefined_reference'):
                extra_rows.append(dict(row))
    except BuildError:
        pass

    res = _rust_call(
        'run_pure_source_checks',
        {
            'tex_files': [[source.path, source.raw] for source in sources],
            'extra_rows': extra_rows[:_MAX_ROWS_PER_RULE],
        },
    )
    dirs = [root, (root / main_file).parent]
    for directory in res.get('graphicspath_dirs') or []:
        candidate = (root / directory).resolve()
        if candidate.is_dir() and candidate.is_relative_to(root):
            dirs.append(candidate)
    dirs = list(dict.fromkeys(dirs))

    missing_graphics: list[dict] = []
    for site in res.get('includegraphics_sites') or []:
        target = site['target']
        if not _graphics_resolvable(dirs, target):
            missing_graphics.append(_row(
                'error', 'includegraphics_missing_file',
                "\\includegraphics target '%s' does not resolve under the "
                'project (checked .%s + \\graphicspath)'
                % (target, '/.'.join(e[1:] for e in _GRAPHIC_EXTENSIONS)),
                site['file'], site['line']))
            if len(missing_graphics) >= _MAX_ROWS_PER_RULE:
                break

    rows = list(res.get('rows') or []) + missing_graphics
    rows.sort(key=lambda row: (_SEVERITY_RANK.get(row['severity'], 3),
                               row['file'], row['line'] or 0))
    return rows[:_MAX_ROWS]


def run_tex_checks(root: Path, main_file: str, *, log: Path) -> list[dict]:
    """Layout gate for a built paper: length-spec rows plus TeX log Overfull rows."""
    from lib.paper.builds.compiler import _diagnostics, overfull_diagnostics
    root = Path(root).resolve()
    rows = [row for row in run_source_checks(root, main_file)
            if row['code'].startswith('length_')]
    try:
        text = Path(log).read_text(encoding='utf-8', errors='replace')
    except OSError as exc:
        return rows + [_row('error', 'tex_log_unavailable',
                            'Cannot read the TeX log %s (%s); overfull boxes are unverified'
                            % (log, exc.strerror or exc), '', None)]
    base = (root / main_file).parent
    errors = [row for row in _diagnostics(text, source_root=root, base_dir=base)
              if row['severity'] == 'error']
    return rows + errors + overfull_diagnostics(text, source_root=root, base_dir=base)


# ── PDF-level checks on the latest retained build ─────────────────────────

def _parse_pdffonts(output: str) -> list[dict]:
    """Non-embedded fonts from ``pdffonts`` output (emb column == 'no')."""
    return _rust_call('parse_pdffonts', {'output': output})


def _parse_pdfimages(output: str) -> list[dict]:
    """Raster images with effective DPI from ``pdfimages -list`` output."""
    return _rust_call('parse_pdfimages', {'output': output})


def _run_probe(argv: list[str]) -> str | None:
    """One bounded, shell-free probe; None on timeout/failure (info, not error)."""
    try:
        proc = subprocess.run(argv, capture_output=True, shell=False,
                              timeout=_SUBPROCESS_TIMEOUT_SECONDS, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return proc.stdout[:_SUBPROCESS_OUTPUT_BYTES].decode('utf-8',
                                                         errors='replace')


def _receipt_pdf_size(receipt: dict) -> int:
    for artifact in receipt.get('artifacts') or []:
        if artifact.get('name') == 'document.pdf':
            return int(artifact.get('size_bytes') or 0)
    return 0


def _synctex_page_count(owner_user_id: int, document_id: str,
                        build_id: str) -> int:
    """Page count from the build's own SyncTeX."""
    try:
        scheduler = get_scheduler()
        with scheduler.cache.open_artifact(owner_user_id, document_id,
                                           build_id,
                                           'document.synctex.gz') as artifact:
            stream, _size = artifact
            from lib.paper.latex_layout import parse_synctex
            from lib.paper.builds.synctex import _decoded_lines
            return int(parse_synctex(_decoded_lines(stream)).get('max_page') or 0)
    except Exception as _e:
        logger.debug('count synctex pages failed: %s', _e)
        return 0


def run_pdf_checks(document: dict, receipt: dict, *,
                   owner_user_id: int) -> list[dict]:
    """PDF-level gate rows for the latest retained successful build."""
    document_id = receipt.get('document_id') or document.get('document_id')
    build_id = receipt.get('build_id') or ''
    rows: list[dict] = []
    try:
        scheduler = get_scheduler()
        with scheduler.cache.open_artifact(owner_user_id, document_id,
                                           build_id, 'document.pdf') as artifact:
            stream, size = artifact
            data = stream.read(min(size, _PDF_MAX_BYTES) + 1)
    except (BuildError, OSError, ValueError, KeyError):
        return [_row('info', 'pdf_unavailable',
                     'Retained PDF artifact is unavailable; re-run '
                     'paper_build, then repeat the check', '', None)]
    if len(data) > _PDF_MAX_BYTES:
        return [_row('info', 'pdf_unavailable',
                     'PDF exceeds the %d MiB probe budget; PDF-level checks '
                     'skipped' % (_PDF_MAX_BYTES // (1024 * 1024)), '', None)]

    rows.append(_pdf_size_page_row(receipt, data, owner_user_id,
                                   document_id, build_id))

    pdffonts = shutil.which('pdffonts')
    pdfimages = shutil.which('pdfimages')
    if not pdffonts and not pdfimages:
        rows.append(_row('info', 'poppler_unavailable',
                         'poppler-utils not installed; font-embedding and '
                         'image-DPI checks unavailable (check skipped, not '
                         'failed)', '', None))
        return rows

    with tempfile.NamedTemporaryFile(suffix='.pdf', delete=True) as handle:
        handle.write(data)
        handle.flush()
        if pdffonts:
            rows.extend(_fonts_rows(_run_probe([pdffonts, handle.name])))
        else:
            rows.append(_row('info', 'poppler_unavailable',
                             'pdffonts not installed; font-embedding check '
                             'unavailable (a hard IEEE/ACM requirement — '
                             'verify manually)', '', None))
        if pdfimages:
            rows.extend(_image_dpi_rows(
                _run_probe([pdfimages, '-list', handle.name])))
        else:
            rows.append(_row('info', 'poppler_unavailable',
                             'pdfimages not installed; image-DPI check '
                             'unavailable', '', None))
    return rows[:_MAX_ROWS]


def run_pdf_file_checks(pdf_path: str | Path) -> list[dict]:
    """Font-embedding and image-DPI rows for a local PDF file."""
    rows: list[dict] = []
    pdffonts = shutil.which('pdffonts')
    pdfimages = shutil.which('pdfimages')
    if pdffonts:
        rows.extend(_fonts_rows(_run_probe([pdffonts, str(pdf_path)])))
    else:
        rows.append(_row('info', 'poppler_unavailable',
                         'pdffonts not installed; font-embedding check '
                         'unavailable', '', None))
    if pdfimages:
        rows.extend(_image_dpi_rows(
            _run_probe([pdfimages, '-list', str(pdf_path)])))
    else:
        rows.append(_row('info', 'poppler_unavailable',
                         'pdfimages not installed; image-DPI check '
                         'unavailable', '', None))
    return rows[:_MAX_ROWS]


def _pdf_size_page_row(receipt: dict, data: bytes, owner_user_id: int,
                       document_id: str, build_id: str) -> dict:
    size = _receipt_pdf_size(receipt) or len(data)
    pages = _synctex_page_count(owner_user_id, document_id, build_id)
    mib = size / (1024.0 * 1024.0)
    return _row('info', 'pdf_size_pages',
                'PDF %.2f MiB%s (build %s)'
                % (mib, ', %d pages' % pages if pages else ', page count '
                   'unknown (no SyncTeX)', build_id[:12]), '', None)


def _fonts_rows(output: str | None) -> list[dict]:
    return _rust_call('fonts_rows', {'output': output})


def _image_dpi_rows(output: str | None) -> list[dict]:
    return _rust_call('image_dpi_rows', {'output': output})


def format_report(source_rows: list[dict], pdf_rows: list[dict]) -> str:
    """Grouped Chinese verdict: ✓/✗ header counts, per-group rows, footer."""
    return _rust_call(
        'format_quality_report',
        {
            'source_rows': sanitize_json(list(source_rows)),
            'pdf_rows': sanitize_json(list(pdf_rows)),
        },
    )

"""Paint a solved PDF placement plan onto a born-digital source page (Rust-backed planner)."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import tempfile

from lib.billing import _rust_bridge
from lib.pdf_relayout import LayoutRefusal, PagePlan

try:
    import pymupdf
except ImportError:  # pragma: no cover
    try:
        import fitz as pymupdf  # type: ignore[no-redef]
    except ImportError as exc:  # pragma: no cover
        raise RuntimeError('lib.pdf_parser.render requires PyMuPDF') from exc


class RenderInputError(ValueError):
    """The source PDF, plan or page selection cannot be rendered."""


class RenderFontError(RuntimeError):
    """A plan run names a face that cannot be embedded as-is."""


class RenderInvariantError(RuntimeError):
    """A placement would draw outside its column or the page."""


@dataclass(frozen=True, slots=True)
class PreservedSourceText:
    bbox: tuple[float, float, float, float]
    text: str
    reason: str


@dataclass(frozen=True, slots=True)
class RenderReport:
    page_index: int
    pdf_bytes: bytes
    drawn_blocks: tuple[str, ...]
    preserved_source_text: tuple[PreservedSourceText, ...]
    refusals: tuple[LayoutRefusal, ...]
    fonts: tuple[tuple[str, str], ...]

    @property
    def accepted(self) -> bool:
        return not self.refusals


def _bbox4(b) -> list[float]:
    return [float(b.x0), float(b.y0), float(b.x1), float(b.y1)]


def _serialize_plan(plan: PagePlan) -> dict:
    return {
        'page_id': plan.page_id, 'page_width': float(plan.page.width), 'page_height': float(plan.page.height),
        'refusal_block_ids': [r.block_id for r in plan.refusals],
        'columns': [{'column_id': c.column_id, 'bbox': _bbox4(c.bbox)} for c in plan.columns],
        'placements': [{
            'block_id': p.block_id, 'preserved_geometry': bool(p.preserved_geometry), 'column': p.column,
            'bbox': _bbox4(p.bbox), 'source_bbox': _bbox4(p.source_bbox) if p.source_bbox is not None else None,
            'lines': [{
                'bbox': _bbox4(ln.bbox), 'baseline_y': float(ln.baseline_y),
                'runs': [{'font_path': r.font_path, 'font_family': r.font_family, 'x0': float(r.x0), 'x1': float(r.x1), 'text': r.text, 'font_size_pt': float(r.font_size_pt)} for r in ln.runs],
            } for ln in p.lines],
        } for p in plan.placements],
    }


def _extract_source_blocks(page) -> list[dict]:
    blocks = []
    for raw in page.get_text('rawdict').get('blocks', []):
        if raw.get('type', 0) != 0:
            continue
        lines, parts = [], []
        for line in raw.get('lines', []):
            spans = [s for s in line.get('spans', []) if ''.join(c.get('c', '') for c in s.get('chars', [])).strip()]
            if spans:
                lines.append([float(v) for v in line['bbox']])
                parts.append(''.join(c.get('c', '') for s in spans for c in s.get('chars', [])))
        if lines:
            blocks.append({'bbox': [float(v) for v in raw['bbox']], 'lines': lines, 'text': ''.join(parts)})
    return blocks


def render_page_plan(source_pdf: bytes, plan: PagePlan, output_path: str | os.PathLike[str] | None = None, *, page_index: int | None = None) -> RenderReport:
    if not isinstance(source_pdf, (bytes, bytearray, memoryview)):
        raise RenderInputError('source_pdf must be PDF bytes')
    try:
        source = pymupdf.open(stream=bytes(source_pdf), filetype='pdf')
    except Exception as exc:
        raise RenderInputError(f'not a readable PDF: {exc}') from exc
    if source.needs_pass:
        source.close()
        raise RenderInputError('password-protected PDFs are not supported')
    plan_doc = _serialize_plan(plan)
    try:
        index = int(_rust_bridge.call('pdf_render_plan_page', {'phase': 'resolve_index', 'page_count': source.page_count, 'explicit_page_index': page_index, 'plan': plan_doc})['page_index'])
        rendered = pymupdf.open()
        try:
            rendered.insert_pdf(source, from_page=index, to_page=index)
            page = rendered[0]
            render_plan = _rust_bridge.call('pdf_render_plan_page', {'page_count': source.page_count, 'explicit_page_index': index, 'source_width': float(page.rect.width), 'source_height': float(page.rect.height), 'plan': plan_doc, 'source_blocks': _extract_source_blocks(page)})
            for rect in render_plan['redact_rects']:
                page.add_redact_annot(pymupdf.Rect(*rect), fill=None, cross_out=False)
            if render_plan['redact_rects']:
                page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE, graphics=pymupdf.PDF_REDACT_LINE_ART_NONE, text=pymupdf.PDF_REDACT_TEXT_REMOVE)
            fonts: dict[str, str] = {}
            if render_plan['draw_ops']:
                writer, font_cache = pymupdf.TextWriter(page.rect, color=(0, 0, 0)), {}
                for op in render_plan['draw_ops']:
                    key = (op['font_path'], op['font_family'])
                    font = font_cache.get(key) or font_cache.setdefault(key, _font_for(*key))
                    fonts.setdefault(*key)
                    writer.append((op['x0'], op['baseline_y']), op['text'], font=font, fontsize=op['font_size_pt'])
                writer.write_text(page, color=(0, 0, 0), overlay=True)
            data = rendered.tobytes(garbage=3, deflate=True)
        finally:
            rendered.close()
    finally:
        source.close()
    if output_path is not None:
        _write_atomic(Path(output_path), data)
    preserved = tuple(PreservedSourceText(tuple(float(v) for v in p['bbox']), p['text'], p['reason']) for p in render_plan['preserved_source_text'])
    return RenderReport(index, data, tuple(render_plan['drawn_blocks']), preserved, tuple(plan.refusals), tuple(sorted(fonts.items())))


def _family_key(name: str) -> str:
    return _rust_bridge.call('pdf_render_family_key', {'name': name or ''})


def _font_for(path: str, family: str):
    if not path or not os.path.isfile(path):
        raise RenderFontError(f'plan run names a missing font file {path!r} for family {family!r}; no family was substituted')
    try:
        font = pymupdf.Font(fontfile=path)
    except Exception as exc:
        raise RenderFontError(f'cannot embed font {path!r} for family {family!r}: {exc}') from exc
    if _family_key(font.name) != _family_key(family):
        raise RenderFontError(f'font file {path!r} reports family {font.name!r}, not the planned {family!r}; refusing to draw a different face')
    return font


def _write_atomic(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    handle, temporary = tempfile.mkstemp(prefix=f'.{path.name}.', suffix='.tmp', dir=str(path.parent))
    try:
        with os.fdopen(handle, 'wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except BaseException:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
        raise

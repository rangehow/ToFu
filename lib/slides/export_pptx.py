"""lib/slides/export_pptx.py — PPTD → PPTX native writer (pure-Rust OOXML).

The OOXML package is produced by `packages/tofu-media-studio` (`slides_export_pptx`):
every element becomes real editable OOXML (text boxes keep runs, shapes stay
shapes, tables stay tables, charts stay native chart parts), with the same
1 px = 1 pt = 12700 EMU mapping, motion vocabulary and package QA boundary as
before. Python keeps only transport that the Rust owner cannot own:

  * remote image/background materialisation through the shared bounded media
    loader, and icon rasterisation through the shared browser (PNG cache);
  * font discovery/subsetting through fontTools, because the embed decision
    follows the locally installed face registry;
  * the atomic temp-file publication boundary and the public signature.

Everything else — element XML, crop/fit math, chart parts, transitions,
notes and embedded-font package wiring — is Rust.
"""

from __future__ import annotations

import os
import re
import tempfile

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call
from lib.slides.pptd import Deck, chart_font_family, resolve_color

logger = get_logger(__name__)

__all__ = ['export_pptx', 'ExportError']

EMU_PER_PT = 12700


class ExportError(RuntimeError):
    pass


# ── Font embedding (fntdata) ──────────────────────────────

#: OS/2.fsType embedding permissions.
_FSTYPE_RESTRICTED = 0x0002
_FSTYPE_NO_SUBSETTING = 0x0100
_FSTYPE_BITMAP_ONLY = 0x0200

_FONT_SLOT_TARGETS = {
    'regular': 400,
    'bold': 700,
    'italic': 400,
    'boldItalic': 700,
}


def _font_family_name(value) -> str:
    if isinstance(value, dict):
        value = value.get('ea') or value.get('latin')
    from lib.design_sys.fonts import canonical_font_family
    return canonical_font_family(value, fallback='MiSans')


def _font_slot(*, bold: bool, italic: bool) -> str:
    if bold and italic:
        return 'boldItalic'
    if bold:
        return 'bold'
    if italic:
        return 'italic'
    return 'regular'


def _add_text_font_usage(usage: dict, content: dict, theme: dict) -> None:
    """Accumulate the exact characters each effective family/style uses.

    This deliberately mirrors :func:`_fill_text_frame`: theme style first,
    rich-text run override second, and list markers inserted into the first
    run.  Keeping the collector beside the exporter prevents a visually
    unused theme/default face from bloating the package.
    """
    st = text_style(content, theme)
    paragraphs = parse_rich_text(str(content.get('text') or ''), theme)
    for para in paragraphs:
        prefix = ''
        if para.list_kind:
            prefix = f'{para.list_index}. ' if para.list_kind == 'ol' else '• '
        for ri, run in enumerate(para.runs):
            family = _font_family_name(run.font_family
                                       or st.get('fontFamily'))
            slot = _font_slot(bold=bool(run.bold or st.get('bold')),
                              italic=bool(run.italic or st.get('italic')))
            text = (prefix if ri == 0 else '') + run.text
            usage.setdefault(family, {}).setdefault(slot, set()).update(text)


def _collect_font_usage(deck: Deck) -> dict:
    """``{family: {PowerPoint slot: set(characters)}}`` actually exported."""
    from lib.design_sys.fonts import canonical_font_family
    from lib.slides._rust_bridge import call as _rust_call
    from lib.slides.pptd import DEFAULT_TEXT_STYLE
    from lib.slides.render_html import _raw_families

    raw_fams = _raw_families(deck)
    font_map = {
        raw: canonical_font_family(raw, fallback=DEFAULT_TEXT_STYLE['fontFamily'])
        for raw in raw_fams
    }
    raw_usage = _rust_call('slides_export_collect_font_usage', {
        'deck': {
            'theme': deck.theme or {},
            'pages': [{'elements': p.elements} for p in deck.pages],
        },
        'font_map': font_map,
        'chart_font': chart_font_family(deck.theme),
    }, sanitize=True)
    return {
        fam: {slot: set(chars) for slot, chars in slots.items()}
        for fam, slots in raw_usage.items()
    }


def _glyphs_to_quadratic(glyphs, *, max_err: float = 1.0) -> dict:
    from fontTools.pens.cu2quPen import Cu2QuPen
    from fontTools.pens.ttGlyphPen import TTGlyphPen
    out = {}
    for name in glyphs.keys():
        glyph = glyphs[name]
        pen = TTGlyphPen(glyphs)
        cu2qu = Cu2QuPen(pen, max_err, reverse_direction=True)
        glyph.draw(cu2qu)
        out[name] = pen.glyph()
    return out


def _otf_to_ttf(font) -> None:
    """In-place CFF→TrueType conversion (fonttools otf2ttf recipe).

    cu2qu approximates the cubic CFF outlines with quadratic splines at
    1.0 max_err — visually lossless for screen type, and it turns the
    flagship CFF faces (MiSans et al.) into embeddable glyf fonts.
    """
    from fontTools.ttLib import newTable
    assert font.sfntVersion == 'OTTO' and 'CFF ' in font
    glyph_order = font.getGlyphOrder()
    font['loca'] = newTable('loca')
    font['glyf'] = glyf = newTable('glyf')
    glyf.glyphOrder = glyph_order
    glyf.glyphs = _glyphs_to_quadratic(font.getGlyphSet())
    del font['CFF ']
    if 'VORG' in font:
        del font['VORG']
    glyf.compile(font)
    hmtx = font['hmtx']
    for name, glyph in glyf.glyphs.items():
        if hasattr(glyph, 'xMin'):
            hmtx[name] = (hmtx[name][0], glyph.xMin)
    post = font['post']
    post.formatType = 2.0
    post.extraNames = []
    post.mapping = {}
    post.glyphOrder = glyph_order
    maxp = font['maxp']
    maxp.tableVersion = 0x00010000
    maxp.maxZones = 1
    maxp.maxTwilightPoints = 0
    maxp.maxStorage = 0
    maxp.maxFunctionDefs = 0
    maxp.maxInstructionDefs = 0
    maxp.maxStackElements = 0
    maxp.maxSizeOfInstructions = 0
    maxp.maxComponentElements = max(
        (len(g.components) if hasattr(g, 'components') else 0)
        for g in glyf.glyphs.values())
    maxp.compile(font)
    font['head'].glyphDataFormat = 0
    font.sfntVersion = '\x00\x01\x00\x00'


def _converted_glyf_ttf(font_id: str, weight: int, data: bytes) -> bytes:
    """CFF source bytes → glyf TTF bytes, cached in the design store.

    A 29k-glyph CJK face converts once (tens of seconds) and the result is
    content-addressed forever after.
    """
    from fontTools.ttLib import TTFont
    from lib.design_sys._store import store_root
    cache_dir = os.path.join(store_root(), 'fonts', font_id)
    cache = os.path.join(cache_dir, f'w{weight}-glyf.ttf')
    if os.path.isfile(cache):
        with open(cache, 'rb') as f:
            return f.read()
    import io as _io
    font = TTFont(_io.BytesIO(data))
    _otf_to_ttf(font)
    buf = _io.BytesIO()
    font.save(buf)
    out = buf.getvalue()
    os.makedirs(cache_dir, exist_ok=True)
    from lib.json_store import write_bytes_atomic
    write_bytes_atomic(cache, out)
    logger.info('[Slides→PPTX] converted %s w%d CFF→glyf TTF (%d bytes, '
                'cached)', font_id, weight, len(out))
    return out


def _font_file_for_embedding(font_id: str, weight: int) -> tuple:
    """``(bytes, ok, no_subsetting)`` for one face/weight.

    PowerPoint's embedded-font reader wants sfnt bytes with a glyf table:
    TTF passes through, woff2 is decompressed via fonttools (a declared
    dependency), CFF-only OTF is skipped
    (PowerPoint rejects CFF fntdata on several versions — a skip is honest,
    a corrupted file is not).
    """
    import lib.design_sys.fonts as _fonts
    path = _fonts.ensure_font(font_id, weight)
    if not path:
        return b'', False, False
    with open(path, 'rb') as f:
        data = f.read()
    try:
        from fontTools.ttLib import TTFont
    except ImportError as e:
        # Export is a request path, not an environment manager. Runtime pip
        # installation was non-deterministic, could block for five minutes,
        # and mutated whichever interpreter happened to serve this request.
        # fontTools is declared in requirements.txt; a broken installation
        # degrades this optional enhancement without altering the host.
        logger.warning('[Slides→PPTX] fontTools unavailable; font embedding '
                       'skipped for %s (reinstall project dependencies): %s',
                       font_id, e)
        return b'', False, False
    try:
        import io as _io
        font = TTFont(_io.BytesIO(data))
        fs_type = int(font['OS/2'].fsType) if 'OS/2' in font else 0
        if fs_type & (_FSTYPE_RESTRICTED | _FSTYPE_BITMAP_ONLY):
            logger.info('[Slides→PPTX] %s fsType forbids outline embedding '
                        '(0x%04x) — skipped', font_id, fs_type)
            return b'', False, False
        no_subset = bool(fs_type & _FSTYPE_NO_SUBSETTING)
        if 'glyf' not in font:
            # CFF-outline face (MiSans et al.): convert to TrueType outlines
            # via cu2qu (visually lossless at 1.0 max_err; cached after the
            # one-time conversion).
            return (_converted_glyf_ttf(font_id, weight, data), True,
                    no_subset)
        font.flavor = None
        buf = _io.BytesIO()
        font.save(buf)
        return buf.getvalue(), True, no_subset
    except Exception as e:
        logger.warning('[Slides→PPTX] font conversion failed for %s: %s',
                       font_id, e)
        return b'', False, False


def _subset_font_bytes(data: bytes, characters: set, *, cache_key: str,
                       no_subsetting: bool = False) -> tuple:
    """Return ``(sfnt_bytes, glyph_count, was_subset)`` for exact text.

    FontTools' subsetter follows GSUB/GPOS closure by default, so contextual
    forms, ligatures and marks required by the requested Unicode set remain.
    Name records are kept in all languages because Office uses them while
    resolving an embedded typeface. Fonts whose fsType says "no subsetting"
    are embedded whole, never modified.
    """
    import hashlib
    import io as _io
    from fontTools.ttLib import TTFont
    if no_subsetting:
        font = TTFont(_io.BytesIO(data), lazy=True)
        return data, len(font.getGlyphOrder()), False
    text = ''.join(sorted(characters))
    digest = hashlib.sha256(data + b'\0' + text.encode('utf-8')).hexdigest()
    from lib.design_sys._store import store_root
    cache_dir = os.path.join(store_root(), 'fonts', 'subsets')
    cache = os.path.join(cache_dir, f'{cache_key}-{digest[:24]}.ttf')
    if os.path.isfile(cache):
        with open(cache, 'rb') as f:
            out = f.read()
        font = TTFont(_io.BytesIO(out), lazy=True)
        return out, len(font.getGlyphOrder()), True

    from fontTools import subset
    font = TTFont(_io.BytesIO(data))
    options = subset.Options()
    options.name_IDs = ['*']
    options.name_languages = ['*']
    options.name_legacy = True
    subsetter = subset.Subsetter(options=options)
    subsetter.populate(text=text)
    subsetter.subset(font)
    font.flavor = None
    buf = _io.BytesIO()
    font.save(buf)
    out = buf.getvalue()
    glyphs = len(font.getGlyphOrder())
    os.makedirs(cache_dir, exist_ok=True)
    from lib.json_store import write_bytes_atomic
    write_bytes_atomic(cache, out)
    return out, glyphs, True


def _prepare_fonts(deck: Deck, scratch_dir: str) -> tuple[dict, list]:
    """Resolve/subset every used face/slot and stage fntdata files for Rust."""
    import lib.design_sys.fonts as _fonts

    usage = _collect_font_usage(deck)
    used_slots = sorted(
        f'{family}:{slot}'
        for family, slots in usage.items()
        for slot in slots)
    embeds: list = []
    embedded_slots: list[str] = []
    total_parts = total_bytes = total_glyphs = 0
    any_subset = False
    index = 0
    for fam in sorted(usage):
        face = _fonts.resolve_font(fam)
        if face is None:
            continue
        slots: list = []
        for slot, characters in usage[fam].items():
            target = _FONT_SLOT_TARGETS[slot]
            source = min(face.sources, key=lambda s: abs(s.weight - target))
            data, ok, no_subset = _font_file_for_embedding(face.id,
                                                            source.weight)
            if not ok:
                continue
            data, glyph_count, was_subset = _subset_font_bytes(
                data, characters,
                cache_key=f'{face.id}-w{source.weight}-{slot}',
                no_subsetting=no_subset)
            path = os.path.join(scratch_dir, f'embed-{index}-{slot}.fntdata')
            index += 1
            with open(path, 'wb') as fh:
                fh.write(data)
            slots.append({'tag': slot, 'path': path,
                          'glyphs': glyph_count, 'subset': was_subset})
            embedded_slots.append(f'{fam}:{slot}')
            total_parts += 1
            total_bytes += len(data)
            total_glyphs += glyph_count
            any_subset = any_subset or was_subset
        if slots:
            embeds.append({'family': fam, 'slots': slots})
    embedded_slots.sort()
    missing_slots = sorted(set(used_slots) - set(embedded_slots))
    missing_families = sorted({item.rsplit(':', 1)[0]
                               for item in missing_slots})
    summary = {
        'typefaces': len(embeds), 'parts': total_parts,
        'bytes': total_bytes, 'glyphs': total_glyphs,
        'subset': any_subset, 'used_families': sorted(usage),
        'embedded_families': [item['family'] for item in embeds],
        'missing_families': missing_families,
        'used_slots': used_slots, 'embedded_slots': embedded_slots,
        'missing_slots': missing_slots,
    }
    if embeds:
        logger.info('[Slides→PPTX] staged %d typeface(s), %d subset part(s), '
                    '%d glyphs / %d bytes: %s', len(embeds), total_parts,
                    total_glyphs, total_bytes,
                    ', '.join(item['family'] for item in embeds))
    return summary, embeds


def _empty_font_summary() -> dict:
    return {
        'typefaces': 0, 'parts': 0, 'bytes': 0, 'glyphs': 0,
        'subset': False, 'used_families': [], 'embedded_families': [],
        'missing_families': [], 'used_slots': [], 'embedded_slots': [],
        'missing_slots': [],
    }


def _download_media(deck: Deck, url: str) -> str:
    """Remote media → cached local file (export must be offline-reproducible)."""
    try:
        from lib.design_sys._store import store_bytes
        from lib.slides._media_io import download_bytes_bounded
        data, _content_type = download_bytes_bounded(url, timeout=60)
        ext = os.path.splitext(url.split('?')[0])[1].lower()
        if ext not in ('.png', '.jpg', '.jpeg', '.gif', '.svg', '.webp'):
            ext = '.png'
        return store_bytes(data, name=f'remote{ext}', subdir='media')
    except Exception as e:
        logger.warning('[Slides→PPTX] media fetch failed %s: %s', url, e)
        return ''


def _rasterize_icon(name: str, color: str, *, px: int = 256) -> str:
    """Built-in SVG glyph → transparent PNG path ('' on failure)."""
    from lib.slides.render_html import _ICON_PATHS
    path = _ICON_PATHS.get(name)
    if not path:
        return ''
    safe = re.sub(r'[^a-z0-9]+', '-', name.lower() + '-' + color.lstrip('#'))
    from lib.design_sys._store import store_root
    out_dir = os.path.join(store_root(), 'icons')
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, f'{safe}.png')
    if os.path.isfile(out):
        return out
    try:
        from playwright.sync_api import sync_playwright
        try:
            import chromium_env
            chromium_env.ensure_chromium_env(os.environ)
        except Exception as e:
            logger.debug('[Slides→PPTX] chromium shim: %s', e)
        html = (f'<!doctype html><body style="margin:0">'
                f'<svg width="{px}" height="{px}" viewBox="0 0 512 512">'
                f'<path d="{path}" fill="{color}"/></svg></body>')
        with sync_playwright() as p:
            browser = p.chromium.launch()
            try:
                page = browser.new_page(viewport={'width': px, 'height': px})
                page.set_content(html)
                page.wait_for_timeout(120)
                page.screenshot(path=out, omit_background=True)
            finally:
                browser.close()
        return out
    except Exception as e:
        logger.warning('[Slides→PPTX] icon rasterise failed for %s: %s',
                       name, e)
        return ''


def _materialise(deck: Deck, raw: str, resolved: dict) -> None:
    if not raw or raw in resolved:
        return
    if raw.startswith(('http://', 'https://')):
        local = _download_media(deck, raw)
        if local:
            resolved[raw] = local


def _prepare_assets(deck: Deck, scratch_dir: str) -> dict:
    """Pre-resolve remote media and rasterise icons into local file paths."""
    resolved: dict = {}
    for page in deck.pages:
        bg = page.background if isinstance(page.background, dict) else {}
        if str(bg.get('type') or '') == 'image':
            _materialise(deck, str(bg.get('src') or ''), resolved)
        for el in page.elements:
            if not isinstance(el, dict):
                continue
            etype = el.get('elementType')
            if etype == 'image':
                _materialise(deck, str(el.get('src') or ''), resolved)
            elif etype == 'icon':
                name = str(el.get('iconName') or '')
                if not name:
                    continue
                fill = el.get('fill') if isinstance(el.get('fill'), dict) else None
                color = (resolve_color(fill.get('color'), deck.theme)
                         if fill else '') or '#111111'
                png = _rasterize_icon(name, color)
                if png:
                    resolved[f'icon:{name}:{color}'] = png
    return resolved


def _deck_payload(deck: Deck) -> dict:
    return {
        'width': deck.width, 'height': deck.height,
        'root': deck.root, 'theme': deck.theme or {},
        'pages': [
            {'path': page.path, 'pageType': page.page_type,
             'background': page.background, 'elements': page.elements,
             'notes': page.notes, 'motion': page.motion}
            for page in deck.pages
        ],
    }


def _font_map(deck: Deck) -> dict:
    from lib.design_sys.fonts import canonical_font_family
    from lib.slides.render_html import _raw_families
    from lib.slides.pptd import DEFAULT_TEXT_STYLE
    return {
        raw: canonical_font_family(raw,
                                  fallback=DEFAULT_TEXT_STYLE['fontFamily'])
        for raw in _raw_families(deck)
    }


# ── Verification ──────────────────────────────────────

def _verify(pptx_path: str, *, expected_pages: int | None = None) -> dict:
    from lib.slides.pptx_qa import inspect_pptx_package
    result = inspect_pptx_package(pptx_path, expected_pages=expected_pages)
    if not result['ok']:
        raise ExportError('PPTX package failed validation: ' + '; '.join(result['findings'][:4]))
    return {'bytes': result['bytes'], 'packageValidation': result}

def _write_candidate(payload: dict) -> dict:
    """The single Rust OOXML write boundary (tests may substitute a failure)."""
    return dict(_rust_call('slides_export_pptx', payload, sanitize=True))


def export_pptx(deck: Deck, out_path: str, *, transition: str = 'fade',
                embed_fonts: bool = True,
                require_embedded_fonts: bool = False) -> dict:
    """Validate, write through the Rust OOXML owner, then publish atomically.

    All callers, including revisions, share this publication boundary. Failed
    elements, package checks or font embedding preserve prior output.
    """
    from lib.slides.pptd import validate_deck

    findings = validate_deck(deck)
    if findings:
        raise ExportError('invalid deck: ' + '; '.join(str(f) for f in findings[:4]))
    if require_embedded_fonts and not embed_fonts:
        raise ExportError(
            'require_embedded_fonts cannot be used with embed_fonts=False')
    destination = os.path.abspath(out_path)
    parent = os.path.dirname(destination)
    os.makedirs(parent, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.tofu-pptx-',
                                     dir=parent) as scratch:
        candidate = os.path.join(scratch, 'deck.pptx')
        assets = _prepare_assets(deck, scratch)
        if embed_fonts:
            font_summary, embedded_fonts = _prepare_fonts(deck, scratch)
        else:
            font_summary = _empty_font_summary()
            embedded_fonts = []
        if require_embedded_fonts and font_summary['missing_slots']:
            raise ExportError(
                'portable font embedding incomplete; unregistered or '
                'unavailable family/style slots: '
                + ', '.join(font_summary['missing_slots']))
        payload = {
            'out_path': candidate,
            'deck': _deck_payload(deck),
            'transition': str(transition or 'fade'),
            'chart_font': chart_font_family(deck.theme),
            'font_map': _font_map(deck),
            'resolved_assets': assets,
            'embedded_fonts': embedded_fonts,
        }
        try:
            res = _write_candidate(payload)
        except RuntimeError as exc:
            raise ExportError(str(exc)) from exc
        summary = _verify(candidate, expected_pages=len(deck.pages))
        os.replace(candidate, destination)
    motion = res.get('motion') or {}
    summary.update({
        'output': out_path,
        'slides': len(deck.pages),
        'fadeTransitions': motion.get('fadeTransitions', 0),
        'morphTransitions': motion.get('morphTransitions', 0),
        'buildSteps': motion.get('buildSteps', 0),
        'animatedSlides': motion.get('animatedSlides', 0),
        'embeddedFonts': font_summary['typefaces'],
        'embeddedFontParts': font_summary['parts'],
        'embeddedFontBytes': font_summary['bytes'],
        'embeddedGlyphs': font_summary['glyphs'],
        'fontSubsetting': font_summary['subset'],
        'fontFamiliesUsed': font_summary['used_families'],
        'embeddedFontFamilies': font_summary['embedded_families'],
        'unembeddedFontFamilies': font_summary['missing_families'],
        'fontStyleSlotsUsed': font_summary['used_slots'],
        'embeddedFontStyleSlots': font_summary['embedded_slots'],
        'unembeddedFontStyleSlots': font_summary['missing_slots'],
        'fontEmbeddingComplete': not font_summary['missing_slots'],
    })
    logger.info('[Slides→PPTX] %s: %d slides, motion %s, %d bytes',
                out_path, len(deck.pages), motion, summary['bytes'])
    return summary

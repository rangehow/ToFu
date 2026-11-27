"""Read-only probe: ToFu native PPTD export vs the three reported defects.

Run from the repo root:

    PYTHONPATH=$PWD .venv/bin/python3 \
        docs/evidence/slides-authoring-vs-export-20261127/probe.py

Writes only under a fresh temporary directory.  Exits non-zero if a measured
expectation changes, so the README's pasted output can be re-verified.
"""

from __future__ import annotations

import os
import shutil
import statistics
import tempfile
import zipfile
from pathlib import Path

from lxml import etree

P = '{http://schemas.openxmlformats.org/presentationml/2006/main}'
A = '{http://schemas.openxmlformats.org/drawingml/2006/main}'

MANIFEST = """\
version: v2
title: Bar And Shadow Probe
size: [1280, 720]
theme:
  colors:
    bg: '#FBFAF7'
    ink: '#1C232B'
    primary: '#17324D'
    accent: '#D2602A'
    muted: '#5E6B78'
    hairline: '#D9DEE3'
  textStyles:
    title: {fontSize: 32, color: $ink, bold: true, fontFamily: MiSans, lineHeight: 1.25}
    body: {fontSize: 18, color: $ink, fontFamily: Noto Sans SC, lineHeight: 1.45}
    caption: {fontSize: 13, color: $muted, fontFamily: Noto Sans SC}
pages:
- pages/01.page
"""

PAGE = """\
pageType: content
background: {type: solid, color: "$bg"}
elements:
- elementId: title
  elementType: text
  bounds: [80, 60, 900, 60]
  content: {style: "$title", align: [left, middle], text: "Coverage by suite"}
- elementId: good-track
  elementType: shape
  bounds: [80, 300, 800, 24]
  shapeName: roundRect
  fill: {type: solid, color: "$hairline"}
  border: {style: solid, width: 0, color: "$hairline"}
- elementId: good-fill
  elementType: shape
  bounds: [80, 300, 731, 24]
  shapeName: roundRect
  fill: {type: solid, color: "$accent"}
  border: {style: solid, width: 0, color: "$accent"}
- elementId: bad-track
  elementType: shape
  bounds: [80, 380, 800, 24]
  shapeName: roundRect
  fill: {type: solid, color: "$hairline"}
  border: {style: solid, width: 0, color: "$hairline"}
- elementId: bad-fill
  elementType: shape
  bounds: [80, 380, 731, 24]
  shapeName: roundRect
  fill: {type: solid, color: "$hairline"}
  border: {style: solid, width: 0, color: "$hairline"}
- elementId: shadowed-panel
  elementType: shape
  bounds: [80, 460, 320, 120]
  shapeName: roundRect
  fill: {type: solid, color: "$bg"}
  border: {style: solid, width: 1, color: "$hairline"}
  shadow: {blur: 8, color: "#00000033", offset: [0, 3]}
- elementId: plain-panel
  elementType: shape
  bounds: [440, 460, 320, 120]
  shapeName: roundRect
  fill: {type: solid, color: "$bg"}
  border: {style: solid, width: 1, color: "$hairline"}
"""


def write_deck(root: Path) -> Path:
    deck = root / 'deck'
    (deck / 'pages').mkdir(parents=True)
    (deck / 'deck.pptd').write_text(MANIFEST, encoding='utf-8')
    (deck / 'pages' / '01.page').write_text(PAGE, encoding='utf-8')
    return deck


def shapes(xml: bytes):
    doc = etree.fromstring(xml)
    for node in doc.iter():
        if not isinstance(node.tag, str):
            continue
        if node.tag not in (P + 'sp', P + 'cxnSp', P + 'pic'):
            continue
        name_el = node.find('.//' + P + 'cNvPr')
        name = name_el.get('name') if name_el is not None else '?'
        style = node.find(P + 'style')
        ref = style.find(A + 'effectRef') if style is not None else None
        yield node, name, (ref.get('idx') if ref is not None else '-')


def main() -> int:
    root = Path(tempfile.mkdtemp(prefix='pptd-probe.'))
    deck_dir = write_deck(root)
    print(f'scratch: {root}')

    from lib.slides.pptd import contrast_ratio, parse_deck, validate_deck
    from lib.slides.export_pptx import export_pptx
    from lib.slides.layout_qa import inspect_deck_layout

    deck = parse_deck(str(deck_dir / 'deck.pptd'))
    print('\n[1] schema/semantic validation of the identical-fill page')
    print('  pages:', len(deck.pages))
    print('  validate_deck findings:', validate_deck(deck))

    pptx = deck_dir / 'probe.pptx'
    summary = export_pptx(deck, str(pptx), require_embedded_fonts=False)
    print('\n[2] native export')
    print('  bytes:', summary['bytes'])
    print('  package ok:', summary['packageValidation']['ok'])

    print('\n[3] OOXML effect state per shape')
    with zipfile.ZipFile(pptx) as archive:
        xml = archive.read('ppt/slides/slide1.xml')
    for node, name, ref in shapes(xml):
        eff = node.find('.//' + A + 'effectLst')
        shd = node.find('.//' + A + 'outerShdw')
        fill = node.find('.//' + A + 'solidFill/' + A + 'srgbClr')
        state = 'absent' if eff is None else str(len(eff))
        print(f'  {name:16s} effectRef={ref} effectLst={state} '
              f'outerShdw={"yes" if shd is not None else "no"} '
              f'srgb={fill.get("val") if fill is not None else "-"}')
    expected = {'good-track': 'D9DEE3', 'good-fill': 'D2602A',
                'bad-track': 'D9DEE3', 'bad-fill': 'D9DEE3'}
    seen = {}
    for node, name, _ in shapes(xml):
        fill = node.find('.//' + A + 'solidFill/' + A + 'srgbClr')
        seen[name] = fill.get('val') if fill is not None else '-'
    assert all(seen[k] == v for k, v in expected.items()), seen

    print('\n[4] deterministic layout QA (Chromium, same renderer as preview)')
    layout = inspect_deck_layout(deck)
    print('  ran:', layout.get('ran'), ' ok:', layout.get('ok'),
          ' findings:', len(layout.get('findings') or []))
    for finding in layout.get('findings') or []:
        print('   ', finding.get('type'), finding.get('elements'))
    assert layout.get('ok') is True and not layout.get('findings')

    print('\n[5] counterfactual: one raw python-pptx autoshape')
    from pptx import Presentation
    from pptx.enum.shapes import MSO_SHAPE
    from pptx.util import Emu
    naive = root / 'naive.pptx'
    prs = Presentation()
    slide = prs.slides.add_slide(prs.slide_layouts[6])
    shape = slide.shapes.add_shape(
        MSO_SHAPE.ROUNDED_RECTANGLE, Emu(1000000), Emu(1000000),
        Emu(3000000), Emu(800000))
    shape.name = 'naive-bar'
    prs.save(naive)
    with zipfile.ZipFile(naive) as archive:
        naive_xml = archive.read('ppt/slides/slide1.xml')
    for _node, name, ref in shapes(naive_xml):
        eff = _node.find('.//' + A + 'effectLst')
        print(f'  {name:16s} effectRef={ref} '
              f'effectLst={"absent" if eff is None else len(eff)}')

    print('\n[6] curated themes: accent vs hairline (WCAG non-text = 3.0)')
    from lib.design_sys.themes import THEMES
    ratios = sorted(
        (contrast_ratio(t.colors['accent'], t.colors['hairline']), t.id)
        for t in THEMES)
    for ratio, theme_id in ratios[:3]:
        print(f'  {theme_id:24s} {ratio:.2f}:1')
    print(f'  themes={len(ratios)} median={statistics.median(r for r, _ in ratios):.2f} '
          f'min={ratios[0][0]:.2f} below3={sum(r < 3 for r, _ in ratios)}')

    print('\n[7] pinned golden export: authored shadow -> OOXML')
    golden = Path('tests/fixtures/golden_documents/expected/'
                  'synthetic-pptd-feature-tour/slides.export_pptx/deck.pptx')
    with zipfile.ZipFile(golden) as archive:
        for index in (1, 2, 3):
            doc = etree.fromstring(archive.read(f'ppt/slides/slide{index}.xml'))
            for shd in doc.iter(A + 'outerShdw'):
                parent = shd.getparent()
                while parent is not None and parent.tag != P + 'sp':
                    parent = parent.getparent()
                name = parent.find('.//' + P + 'cNvPr').get('name')
                print(f'  slide{index} {name}: outerShdw blurRad='
                      f'{shd.get("blurRad")} dist={shd.get("dist")} '
                      f'dir={shd.get("dir")}')

    print('\n[8] channel preview path (lib/channels/renditions.py)')
    from lib.channels.renditions import (
        DECK_CHANGED, NO_CONVERTER, converter_for, preview_plan, render)
    channel = root / 'channel'
    deck_copy = channel / 'deck'
    shutil.copytree(deck_dir, deck_copy)
    exported = deck_copy / 'MTR-Suite.pptx'
    shutil.copy2(pptx, exported)
    os.utime(exported, None)
    record = {'name': exported.name, 'source': {'path': str(exported)}}
    print('  converter_for:', converter_for(record))
    print('  preview_plan:', preview_plan([record]))
    previews = render(record, str(exported), str(channel / 'out'))
    print('  files:', [(Path(f['path']).name, f['kind'],
                        os.path.getsize(f['path'])) for f in previews.files])
    pdf = next(f for f in previews.files if f['name'].endswith('.pdf'))
    import pymupdf
    with pymupdf.open(pdf['path']) as document:
        print('  pdf pages:', document.page_count,
              ' header:', open(pdf['path'], 'rb').read(4))
    assert [f['kind'] for f in previews.files] == ['file', 'image']
    os.utime(deck_copy / 'pages' / '01.page', None)
    print('  after a page edit:', converter_for(record))
    assert converter_for(record)[1] == DECK_CHANGED
    bare = channel / 'bare'
    bare.mkdir()
    other = bare / 'other.pptx'
    other.write_bytes(b'not a deck')
    print('  no deck source:', converter_for(
        {'name': 'other.pptx', 'source': {'path': str(other)}}))
    assert converter_for(
        {'name': 'other.pptx', 'source': {'path': str(other)}})[1] == NO_CONVERTER
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

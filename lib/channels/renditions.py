"""Preview copies of attachments for the phone (docs/CHANNELS.md C10, Rust preview planning)."""
from __future__ import annotations

import os
import stat
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import DX_ATTACHMENTS
from lib.log import get_logger

logger = get_logger(__name__)

RENDITION_SOURCES = frozenset(DX_ATTACHMENTS['renditionSources'])
SLIDE_IMAGE_SOURCES = frozenset(DX_ATTACHMENTS['slideImageSources'])
DECK_MANIFEST = 'deck.pptd'
DECK_PAGES = 'pages'
NO_CONVERTER = 'Tofu 服务器上没有可用的文档转换器'
DECK_CHANGED = '它的 Tofu 幻灯片源文件在导出后改过，预览会与文件不符'


@dataclass
class Previews:
    files: list[dict[str, Any]] = field(default_factory=list)
    reason: str = ''


def _suffix(name: str) -> str:
    return Path(name).suffix.lower().lstrip('.')


def _deck(record: dict[str, Any]) -> tuple[str, bool]:
    path = str((record.get('source') or {}).get('path') or '')
    if not path or _suffix(record['name']) != 'pptx':
        return '', False
    deck_dir = os.path.dirname(path)
    manifest = os.path.join(deck_dir, DECK_MANIFEST)
    try:
        source = os.lstat(manifest)
        exported = os.lstat(path).st_mtime_ns
    except OSError:
        return '', False
    if not stat.S_ISREG(source.st_mode):
        return '', False
    changed = [source.st_mtime_ns]
    try:
        with os.scandir(os.path.join(deck_dir, DECK_PAGES)) as pages:
            changed += [page.stat(follow_symlinks=False).st_mtime_ns for page in pages
                        if page.is_file(follow_symlinks=False)]
    except OSError:
        pass
    return manifest, exported >= max(changed)


def converter_for(record: dict[str, Any]) -> tuple[str, str]:
    if _suffix(record['name']) not in RENDITION_SOURCES:
        return '', ''
    manifest, current = _deck(record)
    if not manifest:
        return '', NO_CONVERTER
    return ('slides', '') if current else ('', DECK_CHANGED)


def preview_plan(records: list[dict[str, Any]]) -> list[dict[str, str]]:
    converters = []
    for rec in records:
        conv, reason = converter_for(rec)
        converters.append({'converter': conv, 'reason': reason})
    return _rust('channels.renditions.preview_plan', {
        'records': records, 'converters': converters,
    })['plan']


def _pdf_from_images(images: list[str], pdf: str) -> str:
    import pymupdf
    with pymupdf.open() as document:
        for image in images:
            with pymupdf.open(image) as picture:
                with pymupdf.open('pdf', picture.convert_to_pdf()) as page:
                    document.insert_pdf(page)
        document.save(pdf)
    return pdf


def _deck_previews(manifest: str, stem: str, out_dir: str) -> tuple[str, list[str]]:
    from lib.slides.pptd import parse_deck
    from lib.slides.render_png import render_previews
    rendered = render_previews(parse_deck(manifest), os.path.abspath(os.path.join(out_dir, 'deck')))
    if not rendered['ok'] or not rendered['pages']:
        raise RuntimeError(f'the slide renderer failed {len(rendered["failed"])} page(s)')
    pages = [entry['png'] for entry in sorted(rendered['pages'], key=lambda entry: entry['index'])]
    width = len(str(len(pages)))
    images = []
    for number, page in enumerate(pages, 1):
        target = os.path.join(out_dir, f'{stem}-{number:0{width}d}.png')
        os.replace(page, target)
        images.append(target)
    return _pdf_from_images(images, os.path.join(out_dir, stem + '.pdf')), images


def render(record: dict[str, Any], original: str, out_dir: str) -> Previews:
    converter, reason = converter_for(record)
    if not converter:
        return Previews(reason=reason or NO_CONVERTER)
    stem = Path(record['name']).stem
    try:
        os.makedirs(out_dir, exist_ok=True)
        pdf, images = _deck_previews(_deck(record)[0], stem, out_dir)
    except Exception as error:
        logger.warning('[Channels] preview copy of %s failed: %s', record['name'], type(error).__name__)
        return Previews(reason='幻灯片预览渲染失败')
    files = [{'name': stem + '.pdf', 'path': pdf, 'kind': 'file', 'type': 'application/pdf'}]
    if _suffix(record['name']) in SLIDE_IMAGE_SOURCES:
        files += [{'name': os.path.basename(path), 'path': path, 'kind': 'image', 'type': 'image/png'}
                  for path in images]
    return Previews(files=files)


__all__ = ['DECK_CHANGED', 'NO_CONVERTER', 'Previews', 'RENDITION_SOURCES', 'SLIDE_IMAGE_SOURCES',
           'converter_for', 'preview_plan', 'render']

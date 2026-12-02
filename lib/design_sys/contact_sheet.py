"""Small labelled contact sheets for whole-deck / whole-film review."""

from __future__ import annotations

import os

from lib.error_envelope._rust_bridge import call as _call

__all__ = ['build_contact_sheet']


def build_contact_sheet(image_paths: list[str], out_path: str, *,
                        columns: int = 4, tile_width: int = 320,
                        label_prefix: str = 'Page') -> str:
    """Combine images in source order; missing paths are skipped."""
    from PIL import Image, ImageDraw

    loaded = []
    for number, path in enumerate(image_paths, 1):
        if os.path.isfile(path):
            with Image.open(path) as src:
                loaded.append((number, src.convert('RGB')))
    layout = _call('ds_contact_sheet_layout', {
        'items': [{'number': n, 'width': im.width, 'height': im.height} for n, im in loaded],
        'columns': int(columns), 'tile_width': int(tile_width), 'label_prefix': label_prefix,
    })
    sheet = Image.new('RGB', (layout['sheet_width'], layout['sheet_height']), layout['background'])
    draw = ImageDraw.Draw(sheet)
    for (_n, img), s in zip(loaded, layout['placements']):
        tile = img.resize((s['resize_width'], s['resize_height']), Image.Resampling.LANCZOS)
        draw.text((s['label_x'], s['label_y']), s['label'], fill='white')
        sheet.paste(tile, (s['x'], s['paste_y']))
    os.makedirs(os.path.dirname(out_path) or '.', exist_ok=True)
    sheet.save(out_path, format='PNG', optimize=True)
    return out_path

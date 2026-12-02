"""lib/motion_video/_quality.py — per-scene quality telemetry + asset floor (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['GRAPHIC_EXTENSIONS', 'count_scene_graphics', 'scene_telemetry',
           'asset_floor_findings', 'film_quality_summary',
           'is_text_only_exempt', 'scene_grade', 'is_regression',
           'required_asset_roles',
           'PRESERVED_SUBDIR', 'PRESERVED_FILENAME']

PRESERVED_SUBDIR = '.tofu-preserved'
PRESERVED_FILENAME = os.path.join(PRESERVED_SUBDIR, 'composition.html')

GRAPHIC_EXTENSIONS = frozenset({
    '.png', '.jpg', '.jpeg', '.webp', '.avif', '.gif', '.svg',
    '.mp4', '.webm',
})


def is_text_only_exempt(scene: dict | None) -> tuple[bool, str]:
    """``(exempt, reason)`` — may this scene ship with no graphic at all?"""
    res = _rust_call('motion_quality_is_text_only_exempt', {
        'scene': scene if isinstance(scene, dict) else {},
    })
    return bool(res[0]), str(res[1])


def count_scene_graphics(html: str, scene_dir: str) -> dict:
    """Count the real graphics a composition carries."""
    return dict(_rust_call('motion_quality_count_scene_graphics', {
        'html': html or '',
        'scene_dir': str(scene_dir or ''),
    }))


def required_asset_roles(scene: dict | None) -> list[str]:
    """Roles in this scene's brief that OBLIGE a real generated image file."""
    return list(_rust_call('motion_quality_required_asset_roles', {
        'scene': scene if isinstance(scene, dict) else {},
    }))


def asset_floor_findings(scene: dict, html: str, scene_dir: str, *,
                         mode: str = 'authored') -> list[str]:
    """Findings when an AUTHORED scene ships less imagery than its beat needs."""
    return list(_rust_call('motion_quality_asset_floor_findings', {
        'scene': scene if isinstance(scene, dict) else {},
        'html': html or '',
        'scene_dir': str(scene_dir or ''),
        'mode': str(mode or ''),
    }))


def scene_telemetry(scene: dict, html: str, scene_dir: str, *,
                    mode: str, fill: dict | None,
                    rounds: int = 0, tokens: int = 0,
                    gate_findings: list | None = None,
                    craft_reads: list | None = None) -> dict:
    """The per-scene quality record persisted into ``job.json``."""
    return dict(_rust_call('motion_quality_scene_telemetry', {
        'scene': scene if isinstance(scene, dict) else {},
        'html': html or '',
        'scene_dir': str(scene_dir or ''),
        'mode': str(mode or ''),
        'fill': fill,
        'rounds': int(rounds or 0),
        'tokens': int(tokens or 0),
        'gate_findings_len': len(gate_findings or []),
        'craft_reads': list(craft_reads or []),
    }))


def scene_grade(html: str, scene_dir: str, *, mode: str) -> str:
    """A COMPARABLE quality grade for one composition."""
    return str(_rust_call('motion_quality_scene_grade', {
        'html': html or '',
        'scene_dir': str(scene_dir or ''),
        'mode': str(mode or ''),
    }))


def is_regression(old_grade: str, new_grade: str) -> bool:
    """True when replacing ``old_grade`` with ``new_grade`` LOSES quality."""
    return bool(_rust_call('motion_quality_is_regression', {
        'old_grade': str(old_grade or ''),
        'new_grade': str(new_grade or ''),
    }))


def film_quality_summary(records: list) -> dict:
    """Film-level roll-up of the per-scene records."""
    return dict(_rust_call('motion_quality_film_summary', {
        'records': list(records or []),
    }))

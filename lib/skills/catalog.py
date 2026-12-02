"""Curated catalog of pinned, content-sealed skill packages (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.knowledge import _rust_bridge as _rb

SkillCatalogEntry = dict[str, Any]

_META = _rb.call('skills_catalog_meta', {})
CAT_DOCS: str = _META['CAT_DOCS']
CAT_CODE: str = _META['CAT_CODE']
CAT_CREATIVE: str = _META['CAT_CREATIVE']
CAT_INFRA: str = _META['CAT_INFRA']
CAT_PRODUCTIVITY: str = _META['CAT_PRODUCTIVITY']
CAT_RESEARCH: str = _META['CAT_RESEARCH']
CAT_OTHER: str = _META['CAT_OTHER']
CATEGORIES: list[str] = list(_META['CATEGORIES'])
_HYPERFRAMES_SKILLS_PREFIX: str = _META['_HYPERFRAMES_SKILLS_PREFIX']
_HYPERFRAMES_ZIP: str = _META['_HYPERFRAMES_ZIP']
CATALOG: list[SkillCatalogEntry] = list(_META['CATALOG'])


def get_catalog() -> list[SkillCatalogEntry]:
    return list(_rb.call('skills_catalog_list', {}))


def get_catalog_entry(skill_id: str) -> SkillCatalogEntry | None:
    return _rb.call('skills_catalog_get', {'skill_id': str(skill_id or '')})

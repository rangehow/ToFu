"""Required top-level sections of an explainer report and their repair splice — Rust-backed single path."""

from __future__ import annotations

from dataclasses import dataclass

from lib.paper._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class RequiredSection:
    """One required section; ``heading`` is the prompt heading minus its
    parenthetical instruction, in the report's language."""

    index: int
    heading: str
    emoji: str
    stems: tuple[str, ...]


def _to_required_section(item: dict) -> RequiredSection:
    return RequiredSection(
        index=int(item['index']),
        heading=str(item['heading']),
        emoji=str(item['emoji']),
        stems=tuple(item['stems']),
    )


def section_headings_from_prompt(template: str) -> list[str]:
    """Return the ``## `` heading texts of the report body specification."""
    return _rust_call('section_headings_from_prompt', {'template': template})


def required_sections(lang: str) -> tuple[RequiredSection, ...]:
    items = _rust_call('required_sections', {'lang': lang})
    return tuple(_to_required_section(item) for item in items)


def find_missing_sections(report: str, lang: str) -> list[RequiredSection]:
    """Return the required sections ``report`` lacks, in canonical order."""
    items = _rust_call('find_missing_sections', {'report': report or '', 'lang': lang})
    return [_to_required_section(item) for item in items]


def build_section_repair_request(missing, lang: str) -> str:
    headings = [s.heading for s in missing]
    return _rust_call(
        'build_section_repair_request',
        {'missing_headings': headings, 'lang': lang},
    )


def insert_repaired_sections(report: str, repair_text: str, missing, lang: str):
    """Splice repaired sections into ``report`` at their canonical positions."""
    res = _rust_call(
        'insert_repaired_sections',
        {
            'report': report,
            'repair_text': repair_text or '',
            'missing_indices': [int(s.index) for s in missing],
            'lang': lang,
        },
    )
    repaired = [_to_required_section(item) for item in res['inserted']]
    return res['report'], repaired


__all__ = [
    'RequiredSection',
    'build_section_repair_request',
    'find_missing_sections',
    'insert_repaired_sections',
    'required_sections',
    'section_headings_from_prompt',
]

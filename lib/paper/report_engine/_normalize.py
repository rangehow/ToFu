"""Repair report-Markdown formatting-rule violations — Rust-backed single path."""

from __future__ import annotations

from dataclasses import dataclass

from lib.paper._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class ReportMarkdownChange:
    kind: str
    count: int


def normalize_report_markdown(md: str) -> str:
    return normalize_report_markdown_with_changes(md)[0]


def normalize_report_markdown_with_changes(
        md: str) -> tuple[str, tuple[ReportMarkdownChange, ...]]:
    """Return the repaired report and one change record per repair kind."""
    res = _rust_call('normalize_report_markdown', {'md': md})
    changes = tuple(
        ReportMarkdownChange(kind=item['kind'], count=int(item['count']))
        for item in res['changes']
    )
    return res['text'], changes

"""Appendix evidence contract: every appendix section names a checkable artifact (Rust-backed)."""
from __future__ import annotations

import json
from pathlib import Path

from lib.research import _rust_bridge as _rb

__all__ = ['PLAN_FILE', 'SCHEMA', 'NOT_MEASURED', 'SECTION_KINDS',
           'EVIDENCE_KINDS', 'load_plan', 'plan_errors', 'plan_paths',
           'appendix_sections', 'audit']

PLAN_FILE = 'appendix.json'
SCHEMA = 'tofu.appendix-plan/v1'
NOT_MEASURED = 'NOT-MEASURED'
SECTION_KINDS = ('dataset', 'hyperparameters', 'prompts', 'per-cell-results',
                 'ablations', 'compute', 'proofs', 'reproducibility',
                 'qualitative', 'error-analysis', 'limitations', 'other')
EVIDENCE_KINDS = ('table', 'figure', 'data', 'prompt', 'proof', 'command',
                  'checklist')


def load_plan(paper_dir: Path) -> dict | None:
    """The parsed plan, or ``None`` when the paper has no ``appendix.json``."""
    path = Path(paper_dir) / PLAN_FILE
    if not path.is_file():
        return None
    return json.loads(path.read_text(encoding='utf-8'))


def plan_paths(plan) -> list[str]:
    """Every evidence path the plan names (for checkpoint input binding)."""
    return _rb.call('longform_appendix_plan_paths', {'plan': plan}, sanitize=True)


def plan_errors(plan, paper_dir: Path) -> list[str]:
    """Schema and path checks for ``appendix.json``; empty means valid."""
    return _rb.call(
        'longform_appendix_plan_errors',
        {'plan': plan, 'paper_dir': str(paper_dir)},
        sanitize=True,
    )


def appendix_sections(source: str) -> list[dict]:
    """Top-level appendix sections, in order, with their text and app: label."""
    return _rb.call('longform_appendix_sections', {'source': source or ''})


def audit(source: str, plan: dict | None, paper_dir: Path) -> dict:
    """Audit the expanded source's appendix against ``plan``."""
    return _rb.call(
        'longform_appendix_audit',
        {'source': source or '', 'plan': plan, 'paper_dir': str(paper_dir)},
        sanitize=True,
    )

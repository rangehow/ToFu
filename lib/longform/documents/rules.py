"""Durable writing rules: every owner correction is a rule, never a re-prompt (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path

from lib.research import _rust_bridge as _rb

__all__ = ['Rule', 'RULES', 'rules_for', 'lint_text', 'latex_syntax_errors',
           'reported_numbers', 'strip_latex_arguments', 'outline_guidance',
           'stated_numbers', 'numbers_in', 'DATA_RULES_PATH']


@dataclass(frozen=True)
class Rule:
    id: str
    kind: str
    text: str
    origin: str
    stage: str = ''
    phrases: tuple[str, ...] = ()
    exempt_sections: tuple[str, ...] = ()
    metric: tuple = ()


DATA_RULES_PATH = Path(__file__).with_name('style_rules.json')


def _rule_from_dict(row: dict) -> Rule:
    metric_raw = row.get('metric') or {}
    if isinstance(metric_raw, dict):
        metric_tuple = tuple(sorted(metric_raw.items()))
    else:
        metric_tuple = tuple((k, v) for k, v in metric_raw)
    return Rule(
        id=row['id'],
        kind=row['kind'],
        text=row['text'],
        origin=row['origin'],
        stage=str(row.get('stage') or ''),
        phrases=tuple(row.get('phrases') or ()),
        exempt_sections=tuple(row.get('exempt_sections') or ()),
        metric=metric_tuple,
    )


def _rule_to_dict(rule: Rule) -> dict:
    return {
        'id': rule.id,
        'kind': rule.kind,
        'text': rule.text,
        'origin': rule.origin,
        'stage': rule.stage,
        'phrases': list(rule.phrases),
        'exempt_sections': list(rule.exempt_sections),
        'metric': dict(rule.metric) if rule.metric else {},
    }


RULES: tuple[Rule, ...] = tuple(_rule_from_dict(r) for r in _rb.call('longform_builtin_rules'))


def _read_data_json():
    if not DATA_RULES_PATH.is_file():
        return None
    return json.loads(DATA_RULES_PATH.read_text(encoding='utf-8'))


def _data_rules() -> tuple[Rule, ...]:
    data = _read_data_json()
    if data is None:
        return ()
    return tuple(_rule_from_dict(r) for r in _rb.call('longform_parse_data_rules', {'data': data}, sanitize=True))


def outline_guidance(document_type: str) -> str:
    """Writer guidance from the data outlines (``style_rules.json`` "outlines")."""
    return str(_rb.call(
        'longform_outline_guidance_from_data',
        {'doc_type': document_type, 'data': _read_data_json()},
        sanitize=True,
    ))


def rules_for(document_type: str) -> tuple[Rule, ...]:
    rows = _rb.call(
        'longform_rules_for_type',
        {'doc_type': document_type, 'data': _read_data_json()},
        sanitize=True,
    )
    return tuple(_rule_from_dict(r) for r in rows)


def strip_latex_arguments(text: str) -> str:
    """Prose view of LaTeX: comments and identifier/dimension arguments removed."""
    return str(_rb.call('longform_strip_latex_arguments', {'text': text or ''}))


def latex_syntax_errors(section_id: str, text: str, *,
                        check_balance: bool = True) -> list[str]:
    """Deterministic LaTeX prose syntax checks."""
    return _rb.call(
        'longform_latex_syntax_errors',
        {'section_id': section_id, 'text': text or '', 'check_balance': bool(check_balance)},
    )


def lint_text(rules: tuple[Rule, ...], section_id: str, text: str) -> list[str]:
    """Lint findings for one section: ``"<rule>: <section>: '<phrase>'"``."""
    return _rb.call(
        'longform_lint_text',
        {
            'rules': [_rule_to_dict(r) for r in rules],
            'section_id': section_id,
            'text': text or '',
        },
        sanitize=True,
    )


def reported_numbers(text: str) -> set[str]:
    """Decimals and percentages stated in prose (identifiers excluded)."""
    return set(_rb.call('longform_reported_numbers', {'text': text or ''}))


def stated_numbers(text: str) -> set[str]:
    """Numbers a fact states as values (not parts of names like BF16, GPT-2)."""
    return set(_rb.call('longform_stated_numbers', {'text': text or ''}))


def numbers_in(text: str) -> set[str]:
    """Every number in a source text, canonicalised like ``reported_numbers``."""
    return set(_rb.call('longform_numbers_in', {'text': text or ''}))

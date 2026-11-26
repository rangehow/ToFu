"""Appendix evidence contract: every appendix section names a checkable artifact.

Responsibility: decide, from the expanded LaTeX source and an ``appendix.json``
plan, whether a paper's appendix is evidence or padding. The checks are
structural, never length-based:

  * every top-level appendix section is planned and carries ``\\label{app:...}``;
  * the body references each appendix section (an unreferenced appendix is
    padding by construction);
  * every planned section names at least one artifact a reader can check -- a
    table whose numbers trace to its declared data file, a figure, a dataset,
    a prompt, a proof, a captured command output or a checklist -- or an
    explicit ``NOT-MEASURED`` reason;
  * a results table's every numeric cell traces to the declared data file
    (rounding allowed, same rules as ``provenance``); the declared file may not
    be the ``.tex`` that renders the table, which would make the check circular.

Entry points: ``load_plan``, ``plan_errors``, ``appendix_sections``, ``audit``.
Dependencies: ``lib.paper.latex_layout`` (heading scanner) and
``provenance`` (number tracing); standard library otherwise.
"""
from __future__ import annotations

import json
import re
from pathlib import Path

from lib.paper.latex_layout import iter_section_headings

__all__ = ['PLAN_FILE', 'SCHEMA', 'NOT_MEASURED', 'SECTION_KINDS',
           'EVIDENCE_KINDS', 'load_plan', 'plan_errors', 'plan_paths',
           'appendix_sections', 'audit']

PLAN_FILE = 'appendix.json'
SCHEMA = 'tofu.appendix-plan/v1'
NOT_MEASURED = 'NOT-MEASURED'
#: The measured appendix inventory of ICML/NeurIPS/ICLR/ACL-EMNLP papers. A
#: section may name its type for the report; no type is required and no
#: count is a target.
SECTION_KINDS = ('dataset', 'hyperparameters', 'prompts', 'per-cell-results',
                 'ablations', 'compute', 'proofs', 'reproducibility',
                 'qualitative', 'error-analysis', 'limitations', 'other')
EVIDENCE_KINDS = ('table', 'figure', 'data', 'prompt', 'proof', 'command',
                  'checklist')

_SECTION_KEYS = {'id', 'title', 'kind', 'evidence', 'not_measured', 'note'}
_EVIDENCE_KEYS = {'kind', 'path', 'label', 'command', 'locator', 'note'}
_DATA_SUFFIXES = ('.csv', '.tsv', '.json', '.jsonl', '.yaml', '.yml', '.txt',
                  '.log', '.md')
_ID_RE = re.compile(r'^app:[A-Za-z0-9][A-Za-z0-9:._-]*$')
_LABEL_RE = re.compile(r'\\label\s*\{([^}]*)\}')
_APPENDIX_RE = re.compile(r'\\appendix\b')
_TABLE_BEGIN_RE = re.compile(r'\\begin\s*\{table\*?\}')
_TABLE_END_RE = re.compile(r'\\end\s*\{table\*?\}')
_TABULAR_BEGIN_RE = re.compile(r'\\begin\s*\{(tabular\*?|tabularx|longtable)\}')
_REF_RE = re.compile(
    r'\\(?:ref|eqref|autoref|cref|Cref|vref|pageref|nameref|cpageref|'
    r'Cpageref|labelcref)\*?\{([^}]*)\}')
#: A heading whose whole content is this is a cover page, not a section.
_COVER_TITLES = {'appendix', 'appendices', 'supplementary', 'supplementarymaterial',
                 'supplementarymaterials'}


def load_plan(paper_dir: Path) -> dict | None:
    """The parsed plan, or ``None`` when the paper has no ``appendix.json``."""
    path = Path(paper_dir) / PLAN_FILE
    if not path.is_file():
        return None
    return json.loads(path.read_text(encoding='utf-8'))


def _normal(text: str) -> str:
    return re.sub(r'[^a-z0-9]+', '', str(text).casefold())


def _skip_group(text: str, index: int) -> int:
    """Index just past the balanced ``{...}`` starting at ``text[index]``."""
    depth, pos = 0, index
    while pos < len(text):
        char = text[pos]
        if char == '\\':
            pos += 2
            continue
        if char == '{':
            depth += 1
        elif char == '}':
            depth -= 1
            if depth == 0:
                return pos + 1
        pos += 1
    return len(text)


def _inside(root: Path, rel: str) -> bool:
    if not rel or Path(rel).is_absolute():
        return False
    try:
        (root / rel).resolve().relative_to(root.resolve())
        return True
    except ValueError:
        return False


def plan_paths(plan) -> list[str]:
    """Every evidence path the plan names (for checkpoint input binding)."""
    if not isinstance(plan, dict):
        return []
    return [str(entry['path'])
            for section in plan.get('sections') or [] if isinstance(section, dict)
            for entry in section.get('evidence') or [] if isinstance(entry, dict)
            and entry.get('path')]


def _evidence_errors(entry, root: Path, where: str) -> list[str]:
    if not isinstance(entry, dict):
        return [f'{where}: evidence entries must be objects']
    errors = []
    unknown = sorted(set(entry) - _EVIDENCE_KEYS)
    if unknown:
        errors.append(f'{where}: evidence fields {unknown} are not part of the schema')
    kind = entry.get('kind')
    if kind not in EVIDENCE_KINDS:
        errors.append(f'{where}: evidence kind {kind!r} must be one of {list(EVIDENCE_KINDS)}')
    path = str(entry.get('path') or '')
    if not path:
        errors.append(f'{where}: evidence needs a path')
    elif not _inside(root, path):
        errors.append(f'{where}: evidence path {path!r} escapes the paper directory')
    elif not (root / path).is_file():
        errors.append(f'{where}: evidence path {path!r} does not exist')
    label = str(entry.get('label') or '')
    if kind in ('table', 'figure', 'proof') and not label:
        errors.append(f'{where}: {kind} evidence needs the label it proves')
    if kind == 'table':
        if label and not label.startswith('tab:'):
            errors.append(f'{where}: table label {label!r} must start with tab:')
        if path and Path(path).suffix.lower() not in _DATA_SUFFIXES:
            errors.append(f'{where}: a table must name its data file '
                          f'({"/".join(_DATA_SUFFIXES)}), not the .tex that renders '
                          'it; that would check the table against itself')
    if kind == 'figure' and label and not label.startswith('fig:'):
        errors.append(f'{where}: figure label {label!r} must start with fig:')
    if kind == 'command' and not str(entry.get('command') or '').strip():
        errors.append(f'{where}: command evidence records the command it ran')
    return errors


def plan_errors(plan, paper_dir: Path) -> list[str]:
    """Schema and path checks for ``appendix.json``; empty means valid."""
    if not isinstance(plan, dict):
        return [f'{PLAN_FILE} must be a JSON object']
    root = Path(paper_dir)
    errors = []
    unknown = sorted(set(plan) - {'schema', 'sections', 'absent_reason'})
    if unknown:
        errors.append(f'{PLAN_FILE} fields {unknown} are not part of the schema')
    if plan.get('schema') != SCHEMA:
        errors.append(f'{PLAN_FILE} schema must be {SCHEMA!r}')
    sections = plan.get('sections')
    if not isinstance(sections, list):
        return errors + [f'{PLAN_FILE} "sections" must be a list']
    if not sections:
        if not str(plan.get('absent_reason') or '').strip():
            errors.append(f'{PLAN_FILE} has no sections and no absent_reason; say why the '
                          'paper has no appendix')
        return errors
    if plan.get('absent_reason'):
        errors.append(f'{PLAN_FILE} has sections and an absent_reason; they contradict')
    ids = []
    for index, section in enumerate(sections):
        where = f'{PLAN_FILE} section {index}'
        if not isinstance(section, dict):
            errors.append(f'{where} must be an object')
            continue
        unknown = sorted(set(section) - _SECTION_KEYS)
        if unknown:
            errors.append(f'{where}: fields {unknown} are not part of the schema')
        section_id = str(section.get('id') or '')
        if not _ID_RE.match(section_id):
            errors.append(f'{where}: id {section_id!r} must match {_ID_RE.pattern}')
        ids.append(section_id)
        if not str(section.get('title') or '').strip():
            errors.append(f'{where}: every section needs its title')
        kind = section.get('kind')
        if kind and kind not in SECTION_KINDS:
            errors.append(f'{where}: kind {kind!r} must be one of {list(SECTION_KINDS)}')
        evidence = section.get('evidence') or []
        if not isinstance(evidence, list):
            errors.append(f'{where}: evidence must be a list')
            continue
        reason = str(section.get('not_measured') or '').strip()
        if not evidence and not reason:
            errors.append(f'{where}: every appendix section needs a checkable artifact '
                          f'or an explicit not_measured reason')
        for entry in evidence:
            errors += _evidence_errors(entry, root, where)
    duplicates = sorted({value for value in ids if ids.count(value) > 1})
    if duplicates:
        errors.append(f'{PLAN_FILE} repeats section ids {duplicates}')
    return errors


def _title(raw: str) -> str:
    return ' '.join(re.sub(r'\\[A-Za-z]+\*?', ' ', raw).split())


def appendix_sections(source: str) -> list[dict]:
    """Top-level appendix sections, in order, with their text and app: label.

    Source-derived: the boundary is ``\\appendix``, not a PDF page heuristic.
    A heading with no label, no float/theorem and no prose is a cover page and
    is skipped.
    """
    match = _APPENDIX_RE.search(source or '')
    if match is None:
        return []
    start = match.end()
    offsets = [0]
    for line in (source or '').splitlines(keepends=True):
        offsets.append(offsets[-1] + len(line))
    headings = [(line, command, title)
                for line, command, title in iter_section_headings(source)
                if command == 'section' and offsets[line - 1] >= start]
    sections = []
    for index, (line, _command, raw_title) in enumerate(headings):
        begin = offsets[line - 1]
        end = offsets[headings[index + 1][0] - 1] if index + 1 < len(headings) else len(source)
        body = source[begin:end]
        labels = _LABEL_RE.findall(body)
        app_labels = [label for label in labels if label.startswith('app:')]
        title = _title(raw_title)
        prose = re.sub(r'\\[A-Za-z]+\*?(?:\[[^\]]*\])?(?:\{[^{}]*\})?', ' ', body)
        prose = re.sub(r'[{}\\]', ' ', prose).strip()
        if (not app_labels and not prose
                and not re.search(r'\\begin\s*\{(?:table|figure|theorem|lemma|proof)',
                                  body)):
            continue
        sections.append({'title': title, 'label': app_labels[0] if app_labels else '',
                         'labels': labels, 'text': body})
    return sections


def _refs(text: str) -> set[str]:
    return {label.strip() for group in _REF_RE.findall(text or '')
            for label in group.split(',') if label.strip()}


def _table_block(text: str, label: str) -> str | None:
    for match in _TABLE_BEGIN_RE.finditer(text):
        end = _TABLE_END_RE.search(text, match.end())
        if end is None:
            continue
        block = text[match.start():end.end()]
        if re.search(r'\\label\s*\{\s*' + re.escape(label) + r'\s*\}', block):
            return block
    return None


def _tabular_body(block: str) -> str:
    match = _TABULAR_BEGIN_RE.search(block)
    if match is None:
        return ''
    env = match.group(1)
    end = re.search(r'\\end\s*\{' + re.escape(env) + r'\}', block[match.end():])
    if end is None:
        return ''
    stop = match.end() + end.start()
    pos = match.end()
    groups = 0
    wanted = 2 if env in ('tabular*', 'tabularx') else 1
    while groups < wanted and pos < stop:
        while pos < stop and block[pos].isspace():
            pos += 1
        if pos < stop and block[pos] == '[':
            close = block.find(']', pos)
            pos = stop if close < 0 else close + 1
        elif pos < stop and block[pos] == '{':
            pos = _skip_group(block, pos)
            groups += 1
        else:
            break
    return block[pos:stop]


def _table_errors(section: dict, entry: dict, root: Path) -> list[str]:
    from .provenance import SourcePool, check
    label = str(entry.get('label') or '')
    block = _table_block(section['text'], label)
    if block is None:
        return [f'appendix section {section["label"] or section["title"]!r}: table '
                f'{label!r} is not in that section']
    body = _tabular_body(block)
    if not body.strip():
        return [f'appendix section {section["label"]}: table {label!r} has no tabular '
                'source; declare the artifact as a figure or provide the table source']
    path = str(entry.get('path') or '')
    data = (root / path).read_text(encoding='utf-8', errors='replace')
    report = check({f'table {label}': body}, SourcePool({'data': data}, ()))
    unsourced = [row for row in report['unsourced'] if row['kind'] == 'number']
    if unsourced:
        values = ', '.join(f'{row["value"]!r} ({row["location"]})' for row in unsourced)
        return [f'appendix section {section["label"]}: table {label!r} states {values}, '
                f'which {path} does not contain']
    if report['checked']['numbers'] == 0:
        return [f'appendix section {section["label"]}: table {label!r} has no numeric '
                'cell to trace; declare a prompt/hyperparameter/data artifact instead']
    return []


def audit(source: str, plan, paper_dir: Path) -> dict:
    """Audit one expanded source against the plan; return rows and failures."""
    root = Path(paper_dir)
    sections = appendix_sections(source or '')
    rows: list[dict] = []
    failures: list[str] = []

    def row(check_name: str, ok: bool, detail: str, section: str = '') -> None:
        rows.append({'check': check_name, 'ok': bool(ok), 'detail': detail,
                     'section': section})
        if not ok:
            failures.append(detail)

    if plan is None:
        if sections:
            row('paper.appendix-evidence', False,
                f'the paper has {len(sections)} appendix section(s) but no {PLAN_FILE}; '
                'declare each section\'s checkable artifacts (or its NOT-MEASURED reason)')
        else:
            row('paper.appendix-evidence', True, 'no appendix and no plan')
        return {'present': bool(sections), 'sections': [], 'rows': rows,
                'failures': failures}

    if isinstance(plan, dict) and plan.get('_error'):
        row('paper.appendix-evidence', False, str(plan['_error']))
        return {'present': bool(sections), 'sections': [], 'rows': rows,
                'failures': failures}
    schema_errors = plan_errors(plan, root)
    if schema_errors:
        for error in schema_errors:
            row('paper.appendix-evidence', False, error)
        return {'present': bool(sections), 'sections': [], 'rows': rows,
                'failures': failures}

    planned = plan.get('sections') or []
    if not sections:
        if planned:
            row('paper.appendix-evidence', False,
                f'{PLAN_FILE} declares {len(planned)} appendix section(s) but the '
                'expanded source has no \\appendix')
        else:
            row('paper.appendix-evidence', True,
                f'no appendix; absent_reason: {plan.get("absent_reason")}')
        return {'present': False, 'sections': [], 'rows': rows, 'failures': failures}

    appendix_at = _APPENDIX_RE.search(source or '').start()
    body_refs = _refs((source or '')[:appendix_at])
    by_label = {section['label']: section for section in sections if section['label']}
    by_title = {_normal(section['title']): section for section in sections}
    matched: set[int] = set()
    recorded = []
    for entry in planned:
        section = by_label.get(entry['id']) or by_title.get(_normal(entry.get('title')))
        if section is None:
            row('paper.appendix-evidence', False,
                f'planned appendix section {entry["id"]!r} ({entry.get("title")!r}) is '
                'not in the expanded source')
            continue
        matched.add(id(section))
        where = section['label'] or section['title']
        if not section['label']:
            row('paper.appendix-evidence', False,
                f'appendix section {where!r} has no \\label{{app:...}}; the body cannot '
                f'reference it and the plan cannot name it', where)
        elif section['label'] != entry['id']:
            row('paper.appendix-evidence', False,
                f'appendix section {section["label"]!r} matches planned id '
                f'{entry["id"]!r} only by title; use the same \\label', where)
        if entry['id'] not in body_refs:
            row('paper.appendix-referenced', False,
                f'appendix section {entry["id"]!r} is never referenced from the body; '
                'an unreferenced appendix is padding', where)
        else:
            row('paper.appendix-referenced', True,
                f'{entry["id"]} is referenced from the body', where)
        evidence = entry.get('evidence') or []
        reason = str(entry.get('not_measured') or '').strip()
        if not evidence and reason:
            if NOT_MEASURED not in section['text']:
                row('paper.appendix-not-measured', False,
                    f'appendix section {where!r} declares "{reason}" but the section does '
                    f'not print {NOT_MEASURED}; a reader cannot see the gap', where)
            else:
                row('paper.appendix-not-measured', True,
                    f'{where}: {NOT_MEASURED} with a reason', where)
        for evidence_entry in evidence:
            if evidence_entry.get('kind') == 'table':
                errors = _table_errors(section, evidence_entry, root)
                for error in errors:
                    row('paper.appendix-table-source', False, error, where)
                if not errors:
                    row('paper.appendix-table-source', True,
                        f'{where}: table {evidence_entry["label"]} traces to '
                        f'{evidence_entry["path"]}', where)
            else:
                row('paper.appendix-evidence', True,
                    f'{where}: {evidence_entry.get("kind")} '
                    f'{evidence_entry.get("path")}', where)
        recorded.append({'id': entry['id'], 'title': entry.get('title'),
                         'kind': entry.get('kind'), 'evidence': len(evidence),
                         'not_measured': bool(reason)})
    for section in sections:
        if id(section) not in matched:
            row('paper.appendix-evidence', False,
                f'appendix section {section["label"] or section["title"]!r} is not planned '
                f'in {PLAN_FILE}; every appendix section declares its evidence',
                section['label'] or section['title'])
    return {'present': True, 'sections': recorded, 'rows': rows,
            'failures': failures}

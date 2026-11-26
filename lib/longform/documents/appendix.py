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
    (rounding allowed, same rules as ``provenance``); an ordered ``columns``
    mapping names the data column behind each table column, so a value that
    exists in the file but comes from another column is refused; the declared
    file may not be the ``.tex`` that renders the table, which would make the
    check circular.

A ``columns`` mapping proves the cell-to-column position, never the column's
meaning: a plan that names a loss column "accuracy" still passes. That
judgment stays with the evidence audit and is stated in the documentation.

Entry points: ``load_plan``, ``plan_errors``, ``appendix_sections``, ``audit``.
Dependencies: ``lib.paper.latex_layout`` (heading scanner) and
``provenance`` (number tracing); standard library otherwise.
"""
from __future__ import annotations

import csv
import io
import json
import re
from decimal import Decimal, InvalidOperation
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
_EVIDENCE_KEYS = {'kind', 'path', 'label', 'command', 'locator', 'note',
                  'columns', 'key'}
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
    errors += _columns_errors(entry, kind, where)
    return errors


def _columns_errors(entry: dict, kind, where: str) -> list[str]:
    """Schema for an ordered table-to-data column mapping.

    ``columns`` lists one data-file column per table column, in table order;
    the first (or ``key``) identifies the row. It is optional only for plans
    written before the mapping existed: the audit infers it from a matching
    table header where it can, and refuses the table where it cannot.
    """
    columns, key = entry.get('columns'), entry.get('key')
    errors = []
    if columns is None and key is not None:
        return [f'{where}: key {key!r} needs the ordered columns it names']
    if columns is None:
        return errors
    if kind != 'table':
        return [f'{where}: columns only apply to table evidence']
    if (not isinstance(columns, list) or len(columns) < 2
            or not all(isinstance(column, str) and column.strip()
                       for column in columns)):
        return [f'{where}: columns must list the row-key column and at least one '
                'value column of the data file, in table order']
    names = [column.strip() for column in columns]
    if len(set(names)) != len(names):
        errors.append(f'{where}: columns repeats a data column; each table column '
                      'maps once')
    if key is not None:
        if not isinstance(key, str) or not key.strip():
            errors.append(f'{where}: key must name one of the declared columns')
        elif key.strip() not in names:
            errors.append(f'{where}: key {key!r} is not one of the declared '
                          f'columns {names}')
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


#: An ordered table-to-data mapping: ``columns`` names the data-file column
#: behind each table column, ``key`` (default ``columns[0]``) names the column
#: whose value identifies the row. The gate compares each cell with that row's
#: value in that column; a value from another column of the same row fails.
_COLUMNS_HINT = ('add "columns": [...] in table order (one data-file column per '
                 'table column) and name the row identifier with "key"')
_COMMENT_RE = re.compile(r'(?<!\\)%.*$', re.MULTILINE)
_COMMAND_RE = re.compile(r'\\([A-Za-z@]+)\*?')
_ROW_PADDING_RE = re.compile(r'^\s*\[[^\]]*\]')
_HEADER_RULE_RE = re.compile(
    r'\\(?:midrule|cmidrule(?:\[[^\]]*\])?(?:\([^)]*\))?\{[^}]*\}'
    r'|cline\{[^}]*\})')
_TABLE_RULES = (
    re.compile(r'\\(?:toprule|midrule|bottomrule|hline|addlinespace|'
               r'endhead|endfirsthead|endfoot|endlastfoot|noalign)\b(?:\[[^\]]*\])?'),
    re.compile(r'\\cmidrule(?:\[[^\]]*\])?(?:\([^)]*\))?\{[^}]*\}'),
    re.compile(r'\\cline\{[^}]*\}'),
    re.compile(r'\\specialrule\{[^}]*\}\{[^}]*\}\{[^}]*\}'),
    re.compile(r'\\rowcolor(?:\[[^\]]*\])?\{[^{}]*\}'),
    re.compile(r'\\cellcolor(?:\[[^\]]*\])?\{[^{}]*\}'),
    re.compile(r'\\arrayrulecolor\{[^{}]*\}'),
)
_WRAPPER_COMMANDS = frozenset((
    'multicolumn', 'multirow', 'makecell', 'shortstack', 'thead', 'text',
    'textbf', 'textit', 'emph', 'underline', 'mathrm', 'mathbf', 'mathit',
    'textsc', 'texttt', 'textrm', 'textsf', 'num', 'textsuperscript',
    'textsubscript'))


class _DataFileError(ValueError):
    """The declared data file has no columns a table can be checked against."""


def _split_top_level(text: str, separator: str) -> list[str]:
    """Split on ``separator`` outside braces and escaped characters."""
    parts, start, depth, index = [], 0, 0, 0
    while index < len(text):
        if depth == 0 and text.startswith(separator, index):
            parts.append(text[start:index])
            index += len(separator)
            start = index
            continue
        char = text[index]
        if char == '\\':
            index += 2
            continue
        if char == '{':
            depth += 1
        elif char == '}':
            depth = max(0, depth - 1)
        index += 1
    parts.append(text[start:])
    return parts


def _balanced_end(text: str, start: int, opening: str, closing: str) -> int:
    """Index after the balanced group opening at ``start``, or -1."""
    depth = 0
    index = start
    while index < len(text):
        char = text[index]
        if char == '\\':
            index += 2
            continue
        if char == opening:
            depth += 1
        elif char == closing:
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return -1


def _skip_blank(text: str, index: int) -> int:
    while index < len(text) and text[index].isspace():
        index += 1
    return index


def _rewrite_wrappers(text: str) -> str:
    """Replace layout wrappers with their content (``\\textbf{x}`` -> ``x``).

    ``\\multicolumn``/``\\multirow`` keep their last argument; a wrapper used
    through several nesting levels is unwrapped over repeated passes."""
    for _ in range(4):
        out, index, changed = [], 0, False
        while index < len(text):
            match = _COMMAND_RE.match(text, index)
            if not match or match.group(1) not in _WRAPPER_COMMANDS:
                out.append(text[index])
                index += 1
                continue
            cursor, args = match.end(), []
            while True:
                cursor = _skip_blank(text, cursor)
                if cursor < len(text) and text[cursor] == '[':
                    end = _balanced_end(text, cursor, '[', ']')
                    if end < 0:
                        break
                    cursor = end
                elif cursor < len(text) and text[cursor] == '{':
                    end = _balanced_end(text, cursor, '{', '}')
                    if end < 0:
                        break
                    args.append(text[cursor + 1:end - 1])
                    cursor = end
                else:
                    break
            if not args:
                out.append(text[index:match.end()])
                index = match.end()
                continue
            out.append(args[-1])
            index, changed = cursor, True
        text = ''.join(out)
        if not changed:
            break
    return text


def _cell_text(cell: str) -> str:
    """A table cell as a reader sees it: wrappers and commands removed."""
    text = _rewrite_wrappers(cell or '')
    text = re.sub(r'\\(?:quad|qquad|enspace|thinspace|,|;|:|!)', ' ', text)
    text = _COMMAND_RE.sub(' ', text)
    text = text.replace('\\\\', ' ').replace('$', ' ')
    text = text.replace('{', ' ').replace('}', ' ')
    return ' '.join(text.split())


def _as_decimal(text: str) -> Decimal | None:
    try:
        return Decimal(str(text).replace('{,}', '').replace(',', '').strip())
    except (InvalidOperation, ValueError):
        return None


def _key_matches(cell: str, value: str) -> bool:
    """A row key matches by text (normalized) or by exact numeric value."""
    left, right = _cell_text(cell), str(value).strip()
    if _normal(left) == _normal(right):
        return True
    left_value, right_value = _as_decimal(left), _as_decimal(right)
    return (left_value is not None and right_value is not None
            and left_value == right_value)


def _table_rows(body: str) -> list[list[str]]:
    """Rows of a tabular body, with rule commands removed and cells stripped."""
    text = _COMMENT_RE.sub('', body or '')
    rows = []
    for raw in _split_top_level(text, '\\\\'):
        raw = _ROW_PADDING_RE.sub(' ', raw)
        for pattern in _TABLE_RULES:
            raw = pattern.sub(' ', raw)
        if not raw.strip():
            continue
        cells = []
        for cell in _split_top_level(raw, '&'):
            for pattern in _TABLE_RULES:
                cell = pattern.sub(' ', cell)
            cells.append(cell.strip())
        while cells and not cells[-1]:
            cells.pop()
        if any(cells):
            rows.append(cells)
    return rows


def _header_row_count(body: str) -> int:
    """Rows before the first booktabs header rule; 0 when there is no rule."""
    text = _COMMENT_RE.sub('', body or '')
    for match in _HEADER_RULE_RE.finditer(text):
        count = len(_split_top_level(text[:match.start()], '\\\\')) - 1
        if count:
            return count
    return 0


def _text_cell(value) -> str:
    if value is None:
        return ''
    if isinstance(value, bool):
        return 'true' if value else 'false'
    return str(value)


def _records_from_value(value, path: Path) -> tuple[list[str], list[dict[str, str]]]:
    if isinstance(value, list) and value and all(isinstance(row, dict) for row in value):
        header = [str(key) for key in value[0]]
        rows = [{key: _text_cell(row.get(key)) for key in header} for row in value]
        return header, rows
    if isinstance(value, list) and value and all(isinstance(row, list) for row in value):
        header = [_text_cell(cell).strip() for cell in value[0]]
        rows = [{key: (_text_cell(row[index]).strip() if index < len(row) else '')
                 for index, key in enumerate(header)} for row in value[1:]]
        return header, rows
    if isinstance(value, dict) and all(not isinstance(item, (dict, list))
                                       for item in value.values()):
        return list(value), [{str(key): _text_cell(item) for key, item in value.items()}]
    raise _DataFileError(
        f'{path.name} is not a columnar data file: use a list of objects, a list '
        'of rows with a header row, or an object of scalar fields')


def _delimited_rows(text: str, delimiter: str | None) -> list[list[str]]:
    if delimiter is None:
        return [[line.strip()] for line in text.splitlines() if line.strip()]
    rows = [[cell.strip() for cell in row]
            for row in csv.reader(io.StringIO(text), delimiter=delimiter)
            if any(cell.strip() for cell in row)]
    if delimiter == '|':
        rows = [row[1:-1] if row and row[0] == '' and row[-1] == '' else row
                for row in rows]
    return [row for row in rows
            if not all(re.fullmatch(r':?-{3,}:?', cell) for cell in row if cell)]


def _read_data_rows(path: Path) -> tuple[list[str], list[dict[str, str]]]:
    """The data file's header and rows, or :class:`_DataFileError`."""
    try:
        text = path.read_text(encoding='utf-8-sig', errors='replace')
    except OSError as exc:
        raise _DataFileError(f'cannot read {path.name}: {exc}') from exc
    suffix = path.suffix.lower()
    if suffix == '.json':
        try:
            value = json.loads(text)
        except ValueError as exc:
            raise _DataFileError(f'{path.name} is not valid JSON: {exc}') from exc
        return _records_from_value(value, path)
    if suffix == '.jsonl':
        records = []
        for number, line in enumerate(text.splitlines(), 1):
            if not line.strip():
                continue
            try:
                record = json.loads(line)
            except ValueError as exc:
                raise _DataFileError(f'{path.name}:{number} is not valid JSON: {exc}') from exc
            if not isinstance(record, dict):
                raise _DataFileError(f'{path.name}:{number} is not a JSON object')
            records.append(record)
        if not records:
            raise _DataFileError(f'{path.name} has no records')
        return _records_from_value(records, path)
    if suffix in ('.yaml', '.yml'):
        try:
            import yaml
        except ImportError as exc:
            raise _DataFileError(f'{path.name}: PyYAML is not installed') from exc
        try:
            value = yaml.safe_load(text)
        except yaml.YAMLError as exc:
            raise _DataFileError(f'{path.name} is not valid YAML: {exc}') from exc
        return _records_from_value(value, path)
    delimiter = {'.csv': ',', '.tsv': '\t'}.get(suffix)
    if delimiter is None:
        sample = '\n'.join(text.splitlines()[:20])
        try:
            delimiter = csv.Sniffer().sniff(sample, delimiters=',\t;|').delimiter
        except csv.Error:
            delimiter = None
    rows = _delimited_rows(text, delimiter)
    if not rows:
        raise _DataFileError(f'{path.name} has no rows')
    header = [cell.strip() for cell in rows[0]]
    if not all(header) or len(set(header)) != len(header):
        raise _DataFileError(f'{path.name} needs a header row with distinct, non-empty '
                             'column names')
    data = [{key: (row[index] if index < len(row) else '')
             for index, key in enumerate(header)} for row in rows[1:]]
    return header, data


def _table_columns(entry: dict, rows: list[list[str]], header: list[str], path: str,
                   where: str, label: str) -> tuple[list[str] | None, str | None, str | None]:
    """The declared mapping, or an inferred one that a matching header proves."""
    declared = entry.get('columns')
    if declared is None:
        first = rows[0]
        if (len(first) != len(header)
                or [_normal(_cell_text(cell)) for cell in first]
                != [_normal(name) for name in header]):
            return None, None, (
                f'{where}: table {label!r} does not declare its data columns and its '
                f'first row {first} does not name the columns of {path} ({header}); '
                + _COLUMNS_HINT)
        return list(header), header[0], None
    columns = [str(column).strip() for column in declared]
    key = str(entry.get('key') or columns[0]).strip()
    if len(columns) < 2:
        return None, None, (f'{where}: table {label!r} needs a row-key column and at '
                            'least one value column in "columns"')
    missing = [column for column in columns if column not in header]
    if missing:
        return None, None, (f'{where}: table {label!r} maps to data columns {missing}, '
                            f'which {path} does not have (columns: {header})')
    if key not in columns:
        return None, None, (f'{where}: table {label!r} key {key!r} is not one of its '
                            f'columns {columns}')
    return columns, key, None


def _is_header(row: list[str], index: int, columns: list[str], header: list[str],
               key_index: int, key: str, data_rows: list[dict[str, str]],
               header_limit: int) -> bool:
    norms = [_normal(_cell_text(cell)) for cell in row]
    if norms == [_normal(column) for column in columns]:
        return True
    if norms == [_normal(name) for name in header]:
        return True
    return (index < header_limit
            and not any(_key_matches(row[key_index], record.get(key, ''))
                        for record in data_rows))


def _table_errors(section: dict, entry: dict, root: Path) -> list[str]:
    from .provenance import SourcePool, check
    label = str(entry.get('label') or '')
    where = f'appendix section {section["label"]}'
    block = _table_block(section['text'], label)
    if block is None:
        return [f'{where}: table {label!r} is not in that section']
    body = _tabular_body(block)
    if not body.strip():
        return [f'{where}: table {label!r} has no tabular source; declare the '
                'artifact as a figure or provide the table source']
    path = str(entry.get('path') or '')
    rows = _table_rows(body)
    if not rows:
        return [f'{where}: table {label!r} has no rows to check']
    try:
        header, data_rows = _read_data_rows(root / path)
    except _DataFileError as exc:
        return [f'{where}: table {label!r}: {exc}']
    columns, key, error = _table_columns(entry, rows, header, path, where, label)
    if error:
        return [error]
    key_index = columns.index(key)
    header_limit = _header_row_count(body)
    errors, checked = [], 0
    for index, row in enumerate(rows):
        if _is_header(row, index, columns, header, key_index, key, data_rows,
                      header_limit):
            continue
        if len(row) != len(columns):
            errors.append(f'{where}: table {label!r} row {_cell_text(row[0])!r} has '
                          f'{len(row)} cells but columns declares {len(columns)}')
            continue
        checked += sum(check({'cell': cell}, SourcePool({}, ()))['checked']['numbers']
                       for column_index, cell in enumerate(row)
                       if column_index != key_index)
        key_cell = row[key_index]
        key_text = _cell_text(key_cell)
        candidates = [record for record in data_rows
                      if _key_matches(key_cell, record.get(key, ''))]
        if not candidates:
            errors.append(f'{where}: table {label!r} row {key_text!r} is not in '
                          f'{path}: column {key!r} has no such value')
            continue
        row_errors: list[str] = []
        for record in candidates:
            candidate_errors = []
            for column_index, cell in enumerate(row):
                if column_index == key_index:
                    continue
                mapped = record.get(columns[column_index], '')
                report = check({f'cell {column_index + 1}': cell},
                               SourcePool({'data': mapped}, ()))
                unsourced = [item for item in report['unsourced']
                             if item['kind'] == 'number']
                if unsourced:
                    values = ', '.join(f'{item["value"]!r}' for item in unsourced)
                    candidate_errors.append(
                        f'{where}: table {label!r} row {key_text!r} column '
                        f'{column_index + 1} ({columns[column_index]!r}) states '
                        f'{values}, but {path} row {key_text!r} has {mapped!r} in '
                        f'column {columns[column_index]!r}')
            if not candidate_errors:
                row_errors = []
                break
            row_errors = candidate_errors
        errors += row_errors
    if errors:
        return errors
    if checked == 0:
        return [f'{where}: table {label!r} has no numeric cell to trace; declare a '
                'prompt/hyperparameter/data artifact instead']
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
                        f'{where}: table {evidence_entry["label"]} matches '
                        f'{evidence_entry["path"]} column by column', where)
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

"""Bounded shell structure: command items, control structure, and rewrite text.

All lexical analysis, heredoc delimiting, compound-command pairing, and rewrite
coordinate projection live in the standalone pure-Rust ``tofu-project`` engine
(``packages/tofu-project/src/command_structure.rs``). This module preserves the
exact public Python data structures and entry points as a single-path Rust
bridge with zero Python fallback.
"""

from collections import namedtuple

from lib.project_mod import _rust_bridge


class ShellStructureUnknown(ValueError):
    """The source holds a construct this parser cannot delimit."""

    def __init__(self, reason, offset):
        super().__init__(f'{reason} at offset {offset}')
        self.reason = reason
        self.offset = offset


SimpleCommand = namedtuple(
    'SimpleCommand', ['words', 'redirects', 'separator', 'nested', 'heredocs'])
Subshell = namedtuple(
    'Subshell', ['body', 'separator', 'redirects', 'nested', 'heredocs'])
CaseClause = namedtuple(
    'CaseClause',
    ['patterns', 'words', 'redirects', 'separator', 'nested', 'heredocs'])
CaseEnd = namedtuple(
    'CaseEnd', ['words', 'redirects', 'separator', 'nested', 'heredocs'])


class Heredoc:
    """One heredoc: its body is stdin data for the command that owns it."""

    __slots__ = ('delimiter', 'quoted', 'strip_tabs', 'body', 'nested', 'offset',
                 'body_start', 'end')

    def __init__(self, delimiter, quoted, strip_tabs, offset):
        self.delimiter = delimiter
        self.quoted = quoted
        self.strip_tabs = strip_tabs
        self.body = ''
        self.nested = ()
        self.offset = offset
        self.body_start = None
        self.end = None


AndOr = namedtuple('AndOr', ['pipelines', 'background'])
Pipeline = namedtuple('Pipeline', ['commands'])
ItemRun = namedtuple('ItemRun', ['index', 'words'])
Compound = namedtuple('Compound', ['kind', 'parts', 'items'])
RewriteText = namedtuple('RewriteText', ['view', 'ranges'])


def _heredoc_from_dict(data):
    hd = Heredoc(data['delimiter'], bool(data['quoted']),
                 bool(data['strip_tabs']), int(data['offset']))
    hd.body = data['body']
    hd.nested = tuple(_items_from_list(sub) for sub in data['nested'])
    hd.body_start = data.get('body_start')
    hd.end = data.get('end')
    return hd


def _heredoc_to_dict(hd):
    return {
        'delimiter': hd.delimiter,
        'quoted': bool(hd.quoted),
        'strip_tabs': bool(hd.strip_tabs),
        'body': hd.body,
        'nested': [_items_to_list(sub) for sub in hd.nested],
        'offset': int(hd.offset),
        'body_start': hd.body_start,
        'end': hd.end,
    }


def _item_from_dict(data):
    kind = data['type']
    redirects = tuple((op, tgt) for op, tgt in data['redirects'])
    nested = tuple(_items_from_list(sub) for sub in data['nested'])
    heredocs = tuple(_heredoc_from_dict(hd) for hd in data['heredocs'])
    if kind == 'SimpleCommand':
        return SimpleCommand(tuple(data['words']), redirects, data['separator'],
                             nested, heredocs)
    if kind == 'Subshell':
        return Subshell(_items_from_list(data['body']), data['separator'],
                        redirects, nested, heredocs)
    if kind == 'CaseClause':
        return CaseClause(tuple(data['patterns']), tuple(data['words']),
                          redirects, data['separator'], nested, heredocs)
    if kind == 'CaseEnd':
        return CaseEnd(tuple(data['words']), redirects, data['separator'],
                       nested, heredocs)
    raise ValueError(f'unknown shell item type: {kind!r}')


def _items_from_list(raw_items):
    return tuple(_item_from_dict(item) for item in raw_items)


def _item_to_dict(item):
    redirects = [[op, tgt] for op, tgt in item.redirects]
    nested = [_items_to_list(sub) for sub in item.nested]
    heredocs = [_heredoc_to_dict(hd) for hd in item.heredocs]
    if isinstance(item, SimpleCommand):
        return {
            'type': 'SimpleCommand',
            'words': list(item.words),
            'redirects': redirects,
            'separator': item.separator,
            'nested': nested,
            'heredocs': heredocs,
        }
    if isinstance(item, Subshell):
        return {
            'type': 'Subshell',
            'body': _items_to_list(item.body),
            'separator': item.separator,
            'redirects': redirects,
            'nested': nested,
            'heredocs': heredocs,
        }
    if isinstance(item, CaseClause):
        return {
            'type': 'CaseClause',
            'patterns': list(item.patterns),
            'words': list(item.words),
            'redirects': redirects,
            'separator': item.separator,
            'nested': nested,
            'heredocs': heredocs,
        }
    if isinstance(item, CaseEnd):
        return {
            'type': 'CaseEnd',
            'words': list(item.words),
            'redirects': redirects,
            'separator': item.separator,
            'nested': nested,
            'heredocs': heredocs,
        }
    raise TypeError(f'unsupported shell item: {type(item).__name__}')


def _items_to_list(items):
    return [_item_to_dict(item) for item in items]


def _and_ors_from_list(raw):
    return tuple(
        AndOr(
            tuple((op, Pipeline(tuple(_node_from_dict(n) for n in pipe['commands'])))
                  for op, pipe in entry['pipelines']),
            bool(entry['background']),
        )
        for entry in raw
    )


def _node_from_dict(data):
    if data['type'] == 'ItemRun':
        words = data.get('words')
        return ItemRun(int(data['index']), None if words is None else tuple(words))
    parts_data = data['parts']
    variant = parts_data['variant']
    if variant == 'Group':
        parts = (_and_ors_from_list(parts_data['body']),)
    elif variant == 'If':
        clauses = tuple(
            (_and_ors_from_list(cond), _and_ors_from_list(body))
            for cond, body in parts_data['clauses']
        )
        eb = parts_data.get('else_body')
        parts = (clauses, None if eb is None else _and_ors_from_list(eb))
    elif variant == 'Loop':
        parts = (_and_ors_from_list(parts_data['condition']),
                 _and_ors_from_list(parts_data['body']))
    elif variant == 'For':
        parts = (tuple(parts_data['header']), _and_ors_from_list(parts_data['body']))
    elif variant == 'Case':
        clauses = tuple(
            (int(marker), _and_ors_from_list(body), sep)
            for marker, body, sep in parts_data['clauses']
        )
        parts = (clauses,)
    elif variant == 'Function':
        parts = (parts_data['name'], _node_from_dict(parts_data['body']))
    else:
        raise ValueError(f'unknown compound parts variant: {variant!r}')
    return Compound(data['kind'], parts, tuple(int(i) for i in data['items']))


def parse_shell_structure(source):
    """Return the items (``SimpleCommand``/``Subshell``, and the
    ``CaseClause``/``CaseEnd`` markers of a ``case``) of *source*, in order."""
    raw = _rust_bridge.call('parse_shell_structure', {'source': source})
    return _items_from_list(raw)


def control_structure(items):
    """Pair *items*' reserved words into a script of :class:`AndOr` lists,
    or None when the script's control syntax does not pair up."""
    raw = _rust_bridge.call('control_structure', {'items': _items_to_list(items)})
    return None if raw is None else _and_ors_from_list(raw)


def shell_rewrite_text(source, scripts=None):
    """Return the :class:`RewriteText` of *source*."""
    mode = 'none'
    if scripts is not None:
        from lib.project_mod.command_heredoc import shell_script_heredocs
        if scripts is shell_script_heredocs:
            mode = 'shell_script_heredocs'
        else:
            mode = 'shell_script_heredocs'
    raw = _rust_bridge.call('shell_rewrite_text', {
        'source': source,
        'scripts_mode': mode,
    })
    return RewriteText(raw['view'], tuple((int(s), int(e)) for s, e in raw['ranges']))

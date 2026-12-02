"""lib/repo_map/outline.py — Data model and Rust-backed definition extraction."""
from __future__ import annotations

from base64 import b64decode, b64encode
from dataclasses import dataclass, field
import os
from typing import Iterable

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)
_MAX_SOURCE_BYTES, _MAX_REF_BYTES, _FILE_DISCOVERY_LIMIT, _WALK_DEPTH_LIMIT, _CODE_EXTENSIONS_CACHE = 512 * 1024, 64 * 1024, 100_000, 8, None


def _to_wire(text: str) -> str:
    try:
        text.encode('utf-8')
        return text.replace('\x00', '\x000') if '\x00' in text else text
    except UnicodeEncodeError:
        return '\x00b' + b64encode(text.encode('utf-8', 'surrogatepass')).decode('ascii')


def _from_wire(wire: str) -> str:
    return wire if '\x00' not in wire else (b64decode(wire[2:]).decode('utf-8', 'surrogatepass') if wire.startswith('\x00b') else wire.replace('\x000', '\x00'))


def __getattr__(name: str):
    if name not in ('SKIP_EXTENSIONS', 'STOP_WORDS'):
        raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
    c = _call('rm_constants')
    globals().update(SKIP_EXTENSIONS=frozenset(c['skip_extensions']), STOP_WORDS=frozenset(c['stop_words']))
    return globals()[name]


def _is_generated(rel_path: str) -> bool:
    return bool(_call('rm_is_generated', {'rel_path': _to_wire(rel_path)}))


def _is_test_path(rel_path: str) -> bool:
    return bool(_call('rm_is_test_path', {'rel_path': _to_wire(rel_path)}))


@dataclass(frozen=True)
class Tag:
    rel_path: str
    name: str
    line: int
    kind: str
    signature: str
    indent: int = 0


@dataclass
class RepoMap:
    root: str
    files: list[str] = field(default_factory=list)
    tags: dict[str, list[Tag]] = field(default_factory=dict)
    references: dict[str, set[str]] = field(default_factory=dict)
    definitions: dict[str, set[str]] = field(default_factory=dict)

    def add_tag(self, tag: Tag) -> None:
        self.tags.setdefault(tag.rel_path, []).append(tag)
        self.definitions.setdefault(tag.name, set()).add(tag.rel_path)

    def add_references(self, rel_path: str, identifiers: Iterable[str]) -> None:
        for ident in (_call('rm_filter_identifiers', {'identifiers': items}) if (items := list(identifiers)) else ()):
            self.references.setdefault(ident, set()).add(rel_path)

    def add_file(self, rel_path: str, tags: Iterable[Tag], text: str, include_refs: bool) -> None:
        for tag in tags:
            self.add_tag(tag)
        if include_refs:
            self.add_references(rel_path, extract_identifiers(text[:_MAX_REF_BYTES]))


def _extract_python_tags(rel_path: str, source: str) -> list[Tag]:
    return [Tag(rel_path, **r) for r in _call('rm_extract_python_tags', {'source': _to_wire(source)})]


def _extract_treesitter_tags(rel_path: str, source: str) -> list[Tag]:
    try:
        from grep_ast.parsers import filename_to_lang
        from grep_ast.tsl import get_parser
        if not (lang := filename_to_lang(rel_path)):
            raise ValueError(f'Unknown language for {rel_path}')
        return _collect_tree_sitter_tags(get_parser(lang).parse(source.encode('utf8')), rel_path, source)
    except ImportError:
        logger.warning('[repo_map] grep_ast unavailable — only Python will be mapped')
        return []
    except Exception as exc:
        logger.debug('[repo_map] tree-sitter extraction failed for %s: %s', rel_path, exc)
        return []


def _collect_tree_sitter_tags(tree, rel_path: str, source: str) -> list[Tag]:
    cursor, cands, depth, cache = tree.walk(), [], 0, {}
    while True:
        node, nt = cursor.node, cursor.node.type
        if (meta := cache.get(nt)) is None:
            meta = cache[nt] = ('class' if 'class' in nt else ('def' if any(p in nt for p in ('function', 'method', 'def')) else ''), any(p in nt for p in ('class', 'function', 'method')))
        if meta[0] and (nn := node.child_by_field_name('name')) is not None:
            cands.append((nn.text.decode('utf8', 'replace'), node.start_point[0], meta[0], depth))
        if cursor.goto_first_child():
            depth += meta[1]
            continue
        while not cursor.goto_next_sibling():
            if not cursor.goto_parent():
                return [] if not cands else [Tag(rel_path, **r) for r in _call('rm_finalize_treesitter_tags', {'source': source, 'candidates': cands}, sanitize=True)]
            depth -= cache[cursor.node.type][1]


def _code_extensions() -> frozenset[str]:
    global _CODE_EXTENSIONS_CACHE
    if _CODE_EXTENSIONS_CACHE is None:
        try:
            from grep_ast.parsers import PARSERS
            exts = set(PARSERS)
        except Exception as exc:
            logger.debug('[repo_map] parser catalog unavailable, Python-only: %s', exc)
            exts = {'.py'}
        _CODE_EXTENSIONS_CACHE = frozenset(exts - (globals().get('SKIP_EXTENSIONS') or __getattr__('SKIP_EXTENSIONS')))
    return _CODE_EXTENSIONS_CACHE


def _is_code_path(rel_path: str) -> bool:
    return (ext := _call('rm_classify_extension', {'rel_path': _to_wire(rel_path)})) == 'py' or (ext != 'skip' and ext in _code_extensions())


def _read_code_source(root: str, rel_path: str) -> tuple[str, bool] | None:
    return None if (res := _call('rm_read_code_source', {'root': _to_wire(root), 'rel_path': _to_wire(rel_path), 'max_source_bytes': _MAX_SOURCE_BYTES, 'max_ref_chars': _MAX_REF_BYTES})) is None else (res['text'], res['admitted'])


def _collect_source_tags(rel_path: str, source: str) -> list[Tag]:
    return _extract_python_tags(rel_path, source) if rel_path.endswith('.py') else _extract_treesitter_tags(rel_path, source)


def collect_tags(root: str, rel_path: str) -> list[Tag]:
    return [] if (src := _read_code_source(root, rel_path)) is None or not src[1] else _collect_source_tags(rel_path, src[0])


def extract_identifiers(source: str) -> set[str]:
    return set(_call('rm_extract_identifiers', {'source': source}, sanitize=True))


def _discover(op: str, root: str, limit: int, with_env: bool = False) -> list[str]:
    from lib.project_mod.config import IGNORE_DIRS
    payload = {'root': _to_wire(os.path.abspath(root)), 'limit': limit, 'walk_depth_limit': _WALK_DEPTH_LIMIT, 'ignore_dirs': sorted(IGNORE_DIRS)}
    if with_env:
        from lib.tools.process_environment import inherited_child_environment
        payload['env'] = {_to_wire(k): _to_wire(v) for k, v in inherited_child_environment().items()}
    return [_from_wire(p) for p in _call(op, payload)]


def _walk_files(root: str, limit: int) -> list[str]:
    return _discover('rm_walk_files', root, limit)


def list_files(root: str, limit: int = _FILE_DISCOVERY_LIMIT) -> list[str]:
    return _discover('rm_list_files', root, limit, with_env=True)


def scan(root: str, path: str = '', focus: str = '', include_refs: bool = True, include_tests: bool = False) -> RepoMap:
    root = os.path.abspath(root)
    flt = _call('rm_filter_scan_files', {'files': [_to_wire(f) for f in list_files(root)], 'path': _to_wire(path), 'focus': _to_wire(focus), 'include_tests': include_tests})
    result = RepoMap(root=root, files=[_from_wire(f) for f in flt['files']])
    for item in flt['candidates']:
        rel_path = _from_wire(item['path'])
        if (not item['is_py'] and item['ext'] not in _code_extensions()) or (src := _read_code_source(root, rel_path)) is None:
            continue
        result.add_file(rel_path, _collect_source_tags(rel_path, src[0]) if src[1] else (), src[0], include_refs)
    return result

#!/usr/bin/env python3
"""Measure the repository's code structure: thin Python AST front-end over pure-Rust engine."""
from __future__ import annotations

import argparse
import ast
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
_CONCURRENT_READS = 32
_GRAPH_ROOTS = ('lib', 'routes')
_MIN_DUPLICATE_STATEMENTS = 4
_DEF_NODES = (ast.FunctionDef, ast.AsyncFunctionDef)


def _rust(op: str, payload: dict):
    repo_root = str(Path(__file__).resolve().parents[1])
    if repo_root not in sys.path:
        sys.path.insert(0, repo_root)
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(op, payload)


def tracked_files(root: Path = ROOT) -> list[str]:
    out = subprocess.run(
        ['git', '-C', str(root), 'ls-files', '-z', '--cached', '--others', '--exclude-standard'],
        check=True, capture_output=True,
    ).stdout.decode('utf-8', 'surrogateescape')
    return sorted(name for name in out.split('\0') if name)


def _read(root: Path, name: str) -> str | None:
    try:
        return (root / name).read_text(encoding='utf-8')
    except (OSError, UnicodeDecodeError):
        return None


def module_name(path: str) -> str:
    return _rust('scripts.code_structure_metrics.module_name', {'path': path})


def _toplevel_imports(tree: ast.Module):
    stack = list(tree.body)
    while stack:
        node = stack.pop()
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            yield node
        elif isinstance(node, ast.If):
            t = node.test
            if not ((isinstance(t, ast.Name) and t.id == 'TYPE_CHECKING')
                    or (isinstance(t, ast.Attribute) and t.attr == 'TYPE_CHECKING')):
                stack.extend(node.body + node.orelse)
        elif isinstance(node, ast.Try):
            stack.extend(node.body + node.orelse + node.finalbody + [s for h in node.handlers for s in h.body])
        elif isinstance(node, ast.With):
            stack.extend(node.body)


def _all_imports(tree: ast.Module):
    return (n for n in ast.walk(tree) if isinstance(n, (ast.Import, ast.ImportFrom)))


def _import_spec(node: ast.Import | ast.ImportFrom) -> dict:
    if isinstance(node, ast.Import):
        return {'is_import': True, 'module': None, 'level': 0, 'names': [a.name for a in node.names]}
    return {'is_import': False, 'module': node.module, 'level': node.level, 'names': [a.name for a in node.names]}


def _resolve(node, module: str, is_package: bool, modules: set[str]) -> list[str]:
    return _rust('scripts.code_structure_metrics.resolve', {
        'node': _import_spec(node), 'module': module, 'is_package': is_package, 'modules': sorted(modules),
    })


def _sccs(graph: dict[str, set[str]]) -> list[list[str]]:
    return _rust('scripts.code_structure_metrics.sccs', {'graph': {k: sorted(v) for k, v in graph.items()}})


def _eager_graph(trees: dict[str, ast.Module]) -> dict[str, set[str]]:
    files = {n: [_import_spec(x) for x in _toplevel_imports(t)] for n, t in trees.items()}
    return {k: set(v) for k, v in _rust('scripts.code_structure_metrics.eager_graph', {'files': files}).items()}


def _body_fingerprint(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str | None:
    body = node.body
    if (body and isinstance(body[0], ast.Expr) and isinstance(getattr(body[0], 'value', None), ast.Constant)
            and isinstance(body[0].value.value, str)):
        body = body[1:]
    if sum(1 for st in body for x in ast.walk(st) if isinstance(x, ast.stmt)) < _MIN_DUPLICATE_STATEMENTS:
        return None
    dumped = ast.dump(ast.Module(body=body, type_ignores=[]), annotate_fields=False) + ast.dump(node.args, annotate_fields=False)
    return hashlib.sha256(dumped.encode()).hexdigest()


def _collect_defs(node: ast.AST, prefix: str, want_fp: bool, out: list[list]) -> None:
    for child in ast.iter_child_nodes(node):
        if isinstance(child, (*_DEF_NODES, ast.ClassDef)):
            dotted = f'{prefix}{child.name}'
            if isinstance(child, _DEF_NODES):
                out.append([dotted, child.lineno, child.end_lineno, _body_fingerprint(child) if want_fp else None])
            _collect_defs(child, dotted + '.', want_fp, out)


def import_cycles(root: Path = ROOT) -> list[list[str]]:
    names = [n for n in tracked_files(root) if n.endswith('.py') and n.split('/')[0] in _GRAPH_ROOTS]
    with ThreadPoolExecutor(_CONCURRENT_READS) as pool:
        texts = dict(zip(names, pool.map(lambda n: _read(root, n), names)))
    files: dict[str, list[dict]] = {}
    for name, text in texts.items():
        if text is not None:
            try:
                files[name] = [_import_spec(x) for x in _toplevel_imports(ast.parse(text, filename=name))]
            except SyntaxError:
                pass
    return _rust('scripts.code_structure_metrics.import_cycles', {'files': files})


def measure(root: Path = ROOT) -> dict:
    names = tracked_files(root)
    py_names = [n for n in names if n.endswith('.py')]
    with ThreadPoolExecutor(_CONCURRENT_READS) as pool:
        py_texts = dict(zip(py_names, pool.map(lambda n: _read(root, n), py_names)))
    py_locs: dict[str, int] = {}
    py_asts: dict[str, dict] = {}
    for name, text in py_texts.items():
        if text is None:
            continue
        py_locs[name] = sum(1 for line in text.splitlines() if line.strip())
        try:
            tree = ast.parse(text, filename=name)
        except SyntaxError:
            continue
        in_graph = name.split('/')[0] in _GRAPH_ROOTS
        all_defs: list[list] = []
        _collect_defs(tree, '', in_graph and not name.startswith('tests/') and '/tests/' not in name, all_defs)
        py_asts[name] = {
            'eager_imports': [_import_spec(x) for x in _toplevel_imports(tree)] if in_graph else [],
            'all_imports': [_import_spec(x) for x in _all_imports(tree)],
            'all_defs': all_defs,
            'body_defs': [[n.name, n.lineno, bool(n.decorator_list)] for n in tree.body if isinstance(n, _DEF_NODES)] if in_graph else [],
        }
    return _rust('scripts.code_structure_metrics.measure', {'root': str(root), 'names': names, 'py_locs': py_locs, 'py_asts': py_asts})


def summary(report: dict) -> str:
    return _rust('scripts.code_structure_metrics.summary', {'report': report})


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or '').split('\n')[0])
    parser.add_argument('--json', action='store_true', help='print the full JSON report')
    args = parser.parse_args(argv)
    report = measure()
    print(json.dumps(report, indent=1) if args.json else summary(report))
    return 0


if __name__ == '__main__':
    sys.exit(main())

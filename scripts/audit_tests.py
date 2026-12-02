#!/usr/bin/env python3
"""Test-suite census: thin Python AST front-end over pure-Rust audit engine."""
from __future__ import annotations

import argparse
import ast
import json
import os
from pathlib import Path
import subprocess
import sys
from typing import Any

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BASELINE_PATH = os.path.join(REPO, 'tests', 'audit_baseline.json')
BLOCKING = ('A0', 'A1', 'A2', 'A', 'B', 'C', 'D', 'E', 'F', 'G')

_OP_TYPES = (ast.operator, ast.boolop, ast.unaryop, ast.cmpop)
_SKIP_FIELDS = frozenset({'ctx', 'type_comment', 'type_ignores', 'kind', 'simple'})
_SHARED_HELPERS_CACHE: dict[str, dict[str, ast.AST]] = {}
_UPLOADED_HELPERS: dict[int, tuple[int, dict, str, str, dict[str, str]]] = {}
_PARSED_TEST_MODS: dict[tuple[str, str, int, int], ast.Module] = {}
_UPLOADED_MODS: set[tuple[int, str]] = set()


def _bridge():
    repo_root = str(Path(__file__).resolve().parents[1])
    if repo_root not in sys.path:
        sys.path.insert(0, repo_root)
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge


def _rust(op: str, payload: dict[str, Any], *, strict: bool = False) -> Any:
    return _bridge().call(op, payload, strict=strict)


def _ser_val(val: Any, need_unparse: bool) -> Any:
    if isinstance(val, _OP_TYPES):
        return type(val).__name__
    return _ast_to_json(val, need_unparse=need_unparse) if isinstance(val, ast.AST) else val


def _ast_to_json(node: ast.AST, *, need_unparse: bool = False) -> dict[str, Any]:
    out: dict[str, Any] = {'t': type(node).__name__, 'i': id(node)}
    if hasattr(node, 'lineno'):
        out['l'] = node.lineno
    if isinstance(node, ast.With) and hasattr(node, 'end_lineno'):
        out['e'] = node.end_lineno
    if not need_unparse and isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
        need_unparse = any(isinstance(x, ast.Try) for x in ast.walk(node))
    if isinstance(node, ast.Constant):
        v = node.value
        if isinstance(v, str):
            out['vt'], out['v'] = 's', v
        elif isinstance(v, bool):
            out['vt'], out['v'] = 'b', v
        elif isinstance(v, int):
            out['vt'], out['v'] = 'i', v if -2**63 <= v < 2**63 else str(v)
        elif isinstance(v, float):
            out['vt'], out['v'] = 'f', repr(v)
        elif v is None:
            out['vt'] = 'n'
        elif isinstance(v, bytes):
            out['vt'] = 'y'
            if len(v) <= 256:
                out['v'] = v.hex()
        else:
            out['vt'] = 'o'
        return out
    if isinstance(node, ast.Name):
        out['id'] = node.id
        if isinstance(node.ctx, ast.Store):
            out['st'] = True
        return out
    if need_unparse:
        if isinstance(node, ast.Assert):
            out['u'] = ast.unparse(node.test)
        elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == 'append':
            out['u'] = ast.unparse(node.func.value)
    for field in node._fields:
        if field in _SKIP_FIELDS:
            continue
        val = getattr(node, field)
        if val is None or val == []:
            continue
        if isinstance(val, list):
            out[field] = [_ser_val(x, need_unparse) for x in val]
        elif isinstance(val, (_OP_TYPES, ast.AST, str, int, bool)):
            out[field] = _ser_val(val, need_unparse)
    return out


def _tracked(pattern: str) -> list[str]:
    out = subprocess.run(['git', 'ls-files', pattern], cwd=REPO, capture_output=True, text=True, timeout=120)
    if out.returncode != 0:
        raise RuntimeError(f'Cannot enumerate tracked files for {pattern!r}: git exited {out.returncode}: {out.stderr.strip()[:2000]}')
    return [ln.strip() for ln in out.stdout.splitlines() if ln.strip() and os.path.isfile(os.path.join(REPO, ln.strip()))]


def _shared_helper_defs() -> dict[str, ast.AST]:
    if REPO in _SHARED_HELPERS_CACHE:
        return _SHARED_HELPERS_CACHE[REPO]
    helpers: dict[str, ast.AST] = {}
    for rel in _tracked('tests/_*.py'):
        try:
            with open(os.path.join(REPO, rel), encoding='utf-8') as f:
                tree = ast.parse(f.read(), filename=rel)
        except (OSError, SyntaxError):
            continue
        for n in ast.walk(tree):
            if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef)):
                helpers.setdefault(n.name, n)
    _SHARED_HELPERS_CACHE[REPO] = helpers
    return helpers


def _referenced_test_modules(nodes: list[ast.AST]) -> set[str]:
    mods: set[str] = set()
    for root in nodes:
        for n in ast.walk(root):
            if isinstance(n, ast.ImportFrom) and not n.level:
                mod = n.module or ''
                cands = ([mod] if mod.startswith('tests.') else []) + [
                    f'{mod}.{a.name}' if mod else a.name for a in n.names if a.name != '*'
                ]
                mods.update(c for c in cands if c.startswith('tests.'))
            elif isinstance(n, ast.Import):
                mods.update(a.name for a in n.names if a.name.startswith('tests.'))
    return mods


def _ensure_test_modules_uploaded(initial_nodes: list[ast.AST], *, hops: int = 2) -> dict[str, str]:
    bridge, mod_keys, seen = _bridge(), {}, set()
    frontier = _referenced_test_modules(initial_nodes)
    for _ in range(hops):
        next_nodes: list[ast.AST] = []
        for mod_name in sorted(frontier - seen):
            seen.add(mod_name)
            rel = mod_name.replace('.', '/') + '.py'
            full = os.path.join(REPO, rel)
            try:
                st = os.stat(full)
            except OSError:
                continue
            ck = (REPO, rel, st.st_mtime_ns, st.st_size)
            tree = _PARSED_TEST_MODS.get(ck)
            if tree is None:
                try:
                    with open(full, encoding='utf-8') as f:
                        tree = ast.parse(f.read(), filename=rel)
                except (OSError, SyntaxError):
                    continue
                _PARSED_TEST_MODS[ck] = tree
            key = f'{REPO}\0{rel}\0{st.st_mtime_ns}\0{st.st_size}'
            gen = bridge.daemon_generation()
            if gen == 0 or (gen, key) not in _UPLOADED_MODS:
                bridge.call('scripts.audit_tests.store_test_module', {'key': key, 'tree': _ast_to_json(tree)}, strict=False)
                _UPLOADED_MODS.add((bridge.daemon_generation(), key))
            mod_keys[rel] = key
            next_nodes.append(tree)
        if not next_nodes:
            break
        frontier = _referenced_test_modules(next_nodes)
    return mod_keys


def _sync_shared_helpers() -> tuple[str | None, dict[str, str]]:
    helpers = _shared_helper_defs()
    if not helpers:
        return None, {}
    bridge = _bridge()
    cached = _UPLOADED_HELPERS.get(bridge.daemon_generation())
    if cached is not None and cached[0] == id(helpers) and cached[1] is helpers and cached[2] == REPO:
        return cached[3], cached[4]
    key = f'sh:{id(helpers)}:{REPO}'
    bridge.call('scripts.audit_tests.store_shared_helpers', {'key': key, 'helpers': {k: _ast_to_json(v) for k, v in helpers.items()}}, strict=False)
    helper_mods = _ensure_test_modules_uploaded(list(helpers.values()), hops=2)
    _UPLOADED_HELPERS[bridge.daemon_generation()] = (id(helpers), helpers, REPO, key, helper_mods)
    return key, helper_mods


class FileReport:
    def __init__(self, rel: str):
        self.rel, self.loc, self.n_tests = rel, 0, 0
        self.findings: list[tuple[str, int, str]] = []
        self.test_names: set[str] = set()
        self.imports: set[str] = set()
        self.module_mentions: set[str] = set()
        self.path_mentions: set[str] = set()

    def add(self, cat: str, line: int, detail: str):
        self.findings.append((cat, line, detail))


def _is_test_func(node: ast.AST) -> bool:
    return bool(_rust('scripts.audit_tests.is_test_func', {'node': _ast_to_json(node)}))


def _body_asserts(fn: ast.AST) -> bool:
    return bool(_rust('scripts.audit_tests.body_asserts', {'node': _ast_to_json(fn)}))


def _swallows(fn: ast.AST) -> str:
    return str(_rust('scripts.audit_tests.swallows', {'node': _ast_to_json(fn, need_unparse=True)}))


def _shipped_source_reads(tree: ast.AST) -> dict[tuple[int, str], tuple[str, str]]:
    rows = _rust('scripts.audit_tests.shipped_source_reads', {'repo': REPO, 'tree': _ast_to_json(tree)})
    return {(int(sid), str(var)): (str(text), str(rel)) for sid, var, text, rel in rows}


def analyze_file(rel: str) -> FileReport:
    rep = FileReport(rel)
    try:
        with open(os.path.join(REPO, rel), encoding='utf-8') as f:
            src = f.read()
    except OSError as e:
        rep.add('A0', 0, f'unreadable: {e}')
        return rep
    rep.loc = src.count('\n') + 1
    try:
        tree = ast.parse(src, filename=rel)
    except SyntaxError as e:
        rep.add('A0', e.lineno or 0, f'SyntaxError: {e.msg}')
        return rep
    sh_key, sh_mods = _sync_shared_helpers()
    res = _rust('scripts.audit_tests.analyze_file', {
        'repo': REPO, 'rel': rel, 'src': src, 'tree': _ast_to_json(tree),
        'shared_helpers_key': sh_key,
        'imported_module_keys': {**sh_mods, **_ensure_test_modules_uploaded([tree], hops=2)},
    })
    rep.loc, rep.n_tests = res['loc'], res['n_tests']
    rep.findings = [(c, ln, d) for c, ln, d in res['findings']]
    rep.test_names, rep.imports = set(res['test_names']), set(res['imports'])
    rep.module_mentions, rep.path_mentions = set(res['module_mentions']), set(res['path_mentions'])
    return rep


def _is_pure_facade(path: str) -> bool:
    try:
        with open(os.path.join(REPO, path), encoding='utf-8') as f:
            tree = ast.parse(f.read(), filename=path)
    except (OSError, SyntaxError):
        return False
    return bool(_rust('scripts.audit_tests.is_pure_facade', {'body_kinds': [type(n).__name__ for n in tree.body]}))


def coverage_gaps(reports: list[FileReport]) -> list[dict]:
    shipped = _tracked('lib/**/*.py') + _tracked('routes/**/*.py') + _tracked('lib/*.py') + _tracked('routes/*.py')
    candidates = _rust('scripts.audit_tests.coverage_gaps_candidates', {
        'reports': [{'imports': sorted(r.imports), 'module_mentions': sorted(r.module_mentions), 'path_mentions': sorted(r.path_mentions)} for r in reports],
        'shipped_files': shipped,
    })
    return _rust('scripts.audit_tests.coverage_gaps_finalize', {'repo': REPO, 'candidates': [c for c in candidates if not _is_pure_facade(c)]})


def duplicate_names(reports: list[FileReport]) -> list[tuple[str, list[str]]]:
    rows = _rust('scripts.audit_tests.duplicate_names', {'reports': [{'rel': r.rel, 'test_names': sorted(r.test_names)} for r in reports]})
    return [(n, fs) for n, fs in rows]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument('--json', help='write the full census here')
    ap.add_argument('--category', help='print every finding of one category')
    ap.add_argument('--check', action='store_true', help='CI ratchet: exit 1 if a blocking category grew')
    ap.add_argument('--write-baseline', action='store_true')
    ap.add_argument('--limit', type=int, default=25)
    args = ap.parse_args()
    files = sorted(set(_tracked('tests/test_*.py') + _tracked('tests/*/test_*.py')))
    if not files:
        raise RuntimeError('No tracked test files found; refusing an empty census')
    reports = [analyze_file(f) for f in files]
    dups = [] if args.category else duplicate_names(reports)
    gaps = [] if args.category else coverage_gaps(reports)
    res = _rust('scripts.audit_tests.build_report_and_check', {
        'files_count': len(files),
        'reports': [{'rel': r.rel, 'loc': r.loc, 'n_tests': r.n_tests, 'findings': [list(f) for f in r.findings]} for r in reports],
        'dups': [[n, fs] for n, fs in dups], 'gaps': gaps, 'category': args.category, 'limit': args.limit,
        'baseline_path': BASELINE_PATH, 'write_baseline': args.write_baseline, 'check': args.check,
    })
    for line in res['lines']:
        print(line)
    if args.json and res['census'] is not None:
        with open(args.json, 'w', encoding='utf-8') as f:
            json.dump(res['census'], f, indent=1, ensure_ascii=False)
        print(f'\nwrote {args.json}')
    if args.write_baseline and res['baseline'] is not None:
        with open(BASELINE_PATH, 'w', encoding='utf-8') as f:
            json.dump(res['baseline'], f, indent=1)
        print(f'wrote baseline {BASELINE_PATH}')
        return 0
    for line in res['check_lines']:
        print(line)
    return int(res['exit_code'])


if __name__ == '__main__':
    sys.exit(main())

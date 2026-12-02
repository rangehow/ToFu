#!/usr/bin/env python3
"""Measure the parity gate each row of the Rust rewrite phase plan declares."""
import argparse
from dataclasses import dataclass
import importlib.util
import json
from pathlib import Path
import sys

_REPO_ROOT = Path(__file__).resolve().parents[1]
ROOT = _REPO_ROOT
EVIDENCE_DOC, PHASE_SECTION, CONTRACT = 'docs/RUST_REWRITE_EVIDENCE.md', '### Phased plan', 'tofu.rust-phase-gate/v1'
PACKAGES, PRODUCT_NAME = 'packages', 'tofu'
INVENTORY_PATH, INVENTORY_GENERATOR = 'output/rust_rewrite/inventory.json', 'output/rust_rewrite/measure_inventory.py'

_spec = importlib.util.spec_from_file_location('_tofu_test_classification', Path(__file__).with_name('gen_test_classification.py'))
_classification = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_classification)
build_manifest, GenerationError, SURFACES = _classification.build_manifest, _classification.GenerationError, _classification.SURFACES


def _call_rust(op: str, payload: dict):
    if str(_REPO_ROOT) not in sys.path:
        sys.path.insert(0, str(_REPO_ROOT))
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f'scripts.rust_phase_gate.{op}', payload)


@dataclass(frozen=True)
class PhaseGate:
    """One plan row: its phase number, title, and declared test paths, verbatim."""
    phase: int
    title: str
    declared: tuple[str, ...]


PHASE_GATES = (
    PhaseGate(1, 'Rust front door', (
        'tests/sse', 'tests/websocket', 'tests/static_serving', 'tests/auth', 'tests/identity', 'tests/e2e', 'tests/visual')),
    PhaseGate(2, 'Manager and lifecycle', (
        'tests/server', 'tests/lifecycle_approval', 'tests/chaos/test_chaos_nodes.py')),
    PhaseGate(3, 'Storage clients and SQL authority', (
        'tests/storage', 'tests/storage_authority_sql', 'tests/tofudb', 'tests/json_store')),
    PhaseGate(4, 'Execution engine', (
        'tests/tasks_pkg', 'tests/turn_lifecycle', 'tests/compaction', 'tests/llm',
        'tests/llm_dispatch', 'tests/swarm', 'tests/chaos/test_chaos_faults.py')),
    PhaseGate(5, 'Domains, one owner at a time', (
        'tests/conversation', 'tests/conversation_sync', 'tests/project_mod', 'tests/model_routing',
        'tests/mcp_protocol', 'tests/channels', 'tests/feishu', 'tests/router', 'tests/orchestration',
        'tests/swarm', 'tests/scheduler', 'tests/automations', 'tests/memory', 'tests/knowledge',
        'tests/research', 'tests/paper', 'tests/slides', 'tests/browser', 'tests/desktop',
        'tests/search', 'packages/tofu-search/tests')),
    PhaseGate(6, 'Node and distribution', ('tests/desktop', 'tests/desktop_dist', 'tests/installer', 'tests/mobile')),
    PhaseGate(7, 'Endpoint', ('tests/slides', 'tests/pdf_parser', 'tests/doc_parser')),
)


def _extra_files(root: Path, declared, classified_paths) -> list[dict]:
    extras, seen = [], set()
    for path in declared:
        base = path.rstrip('/')
        if any(k == base or k.startswith(base + '/') for k in classified_paths) or not (root / base).exists():
            continue
        tracked = _classification._git_ls_files(root, base)
        by_dir = _classification.conftest_http_fixtures(root, [i for i in tracked if i.rsplit('/', 1)[-1] == 'conftest.py'])
        for item in tracked:
            if item in classified_paths or item in seen:
                continue
            if _classification.is_python_test(item):
                entry = _classification.classify_python(item, (root / item).read_bytes(), _classification._http_fixtures_for(item, by_dir))
                language = 'python'
            elif _classification.is_js_test(item):
                count = len(_classification.JS_TEST.findall((root / item).read_text('utf-8', 'replace')))
                entry = {'testCount': count, 'regexTestCount': count, 'kind': 'white-box', 'surfaces': [], 'signals': []}
                language = 'js'
            else:
                continue
            seen.add(item)
            extras.append({'path': item, 'language': language, 'owner': '/'.join(item.split('/')[:2]), **entry})
    return extras


def select_files(entries, declared) -> list[dict]: return _call_rust('select_files', {'entries': list(entries), 'declared': list(declared)})
def _totals(entries) -> dict: return _call_rust('totals', {'entries': list(entries)})
def _kind_totals(entries, kind: str) -> dict: return _call_rust('kind_totals', {'entries': list(entries), 'kind': kind})
def _surface_totals(entries, surface: str) -> dict: return _call_rust('surface_totals', {'entries': list(entries), 'surface': surface})
def _workspace_members(root: Path) -> set[str]: return set(_call_rust('workspace_members', {'root': str(root)}))
def _path_dependencies(data: dict, crate_dir: str) -> list[str]: return _call_rust('path_dependencies', {'data': data, 'crate_dir': crate_dir})
def _crate_tokens(root: Path, data: dict, crate_dir: str) -> list[str]: return _call_rust('crate_tokens', {'root': str(root), 'data': data, 'crate_dir': crate_dir})
def inventory_report(root: Path) -> dict: return _call_rust('inventory_report', {'root': str(root)})
def check_failures(rows) -> list[str]: return _call_rust('check_failures', {'rows': list(rows)})
def render(report: dict) -> str: return _call_rust('render', {'report': report, 'surfaces': list(SURFACES)})
def render_check(report: dict) -> str: return _call_rust('render_check', {'report': report})


def crate_report(root: Path) -> tuple[list[dict], list[str]]:
    res = _call_rust('crate_report', {'root': str(root)})
    return res['rows'], res['errors']


def build_report(manifest, root=None, phases=None) -> dict:
    root, phases = ROOT if root is None else Path(root), PHASE_GATES if phases is None else phases
    extras = _extra_files(root, [p for g in phases for p in g.declared], {e['path'] for e in manifest['files']})
    return _call_rust('build_report', {
        'manifest': manifest, 'extras': extras, 'root': str(root),
        'phases': [{'phase': g.phase, 'title': g.title, 'declared': list(g.declared)} for g in phases],
        'surfaces': list(SURFACES), 'contract': CONTRACT, 'evidence_doc': EVIDENCE_DOC, 'phase_section': PHASE_SECTION,
    })


def selected_phases(requested) -> tuple:
    wanted = set(_call_rust('selected_phases', {'requested': list(requested) if requested else None, 'phases': [g.phase for g in PHASE_GATES]}))
    return tuple(g for g in PHASE_GATES if g.phase in wanted)


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=f'Measure the Rust rewrite phase gates declared by {EVIDENCE_DOC} "Phased plan".')
    output = parser.add_mutually_exclusive_group()
    output.add_argument('--list', action='store_true', help='human-readable tables (the default)')
    output.add_argument('--json', action='store_true', help='machine-readable report')
    parser.add_argument('--phase', type=int, action='append', metavar='N', choices=tuple(g.phase for g in PHASE_GATES), help='limit the report to phase N (repeatable)')
    parser.add_argument('--check', action='store_true', help='exit 1 when a declared gate path is absent or a phase has no black-box file, printing why')
    return parser


def main(argv=None) -> int:
    args = _parser().parse_args(argv)
    try:
        report = build_report(build_manifest(ROOT), ROOT, selected_phases(args.phase))
    except (GenerationError, RuntimeError) as error:
        print(f'rust_phase_gate: {error}', file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(render(report))
        if args.check:
            print()
            print(render_check(report))
    return 0 if not args.check or report['check']['ok'] else 1


if __name__ == '__main__':
    sys.exit(main())

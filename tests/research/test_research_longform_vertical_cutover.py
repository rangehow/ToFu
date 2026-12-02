"""Vertical cutover verification for standalone pure-Rust `packages/tofu-research`
backing BOTH `lib/research/` (27 modules) and `lib/longform/` (19 modules).

Proves:
  1. Single-path Rust execution across ALL 46 cut-over modules (`lib/research/` + `lib/longform/`),
     with ZERO dual pure-Python fallback markers anywhere.
  2. Persistent `tofu-research-cli jsonl` daemon reuse across research AND longform modules.
  3. GC finalization safety for stateful Rust handles (`ExecutionStateReducer`,
     `ScientificReceiptReducer`, `SourcePool`) — lock-free `queue_drop`, zero RPC calls inside
     `__del__`, zero deadlocks.
  4. Strict bridge invariants: zero new env knobs / `os.environ` / `os.getenv`, and `_lock`
     held strictly around daemon lifecycle + pipe I/O only (NEVER across JSON encode/decode).
  5. Direct CLI subcommand execution (`tofu-research-cli <op> --json ...`).
  6. Fail-closed `RuntimeError` when `tofu-research-cli` is missing (for BOTH `lib/research/`
     and `lib/longform/`), plus clean recovery.
  7. Standalone pure-Rust crate invariants (`[workspace]`, `crate-type = ["rlib"]`,
     `#![forbid(unsafe_code)]`, offline `Cargo.lock`, Design Principle 3 zero CPU-count caps,
     zero `pyo3`, and `ldd` zero `libpython` linkage).
"""

from __future__ import annotations

import ast
import gc
import json
from pathlib import Path
import re
import subprocess
import sys

import pytest

from lib.research import _rust_bridge
from lib.research.action_budget import normalize_action_logical_budget
from lib.research.capabilities import suggest_capabilities
from lib.research.context import action_window, output_budget
from lib.research.contracts import normalize_research_request
from lib.research.decisions import authoritative, normalize_portfolio
from lib.research.discovery import query_families
from lib.research.draft import _idea_packet
from lib.research.entailment import verify_quote
from lib.research.evaluation import _clean_judgement
from lib.research.execution_observation import (
    ExecutionStateReducer,
    extract_execution_observation,
)
from lib.research.history import empty_history
from lib.research.literature import normalize_doi
from lib.research.manuscript import latex_escape
from lib.research.measurements import build_paired_observation
from lib.research.observation_audit import paired_statistics
from lib.research.persistence import research_direction_hash
from lib.research.program import default_program_fields, normalize_source_path
from lib.research.progress import project_progress
from lib.research.quality_comparison import compare_quality
from lib.research.receipt_pages import empty_reference as empty_receipt_page_ref
from lib.research.records import paper_projection
from lib.research.revision import identify as identify_revision
from lib.research.science_reduction import ScientificReceiptReducer
from lib.research.source_index import empty_reference as empty_source_index_ref
from lib.research.telemetry import aggregate_research_usage
from lib.research.workspace import empty_workspace

from lib.longform import recipe as longform_recipe
from lib.longform.documents import (
    appendix,
    compute_backends,
    conformance,
    content_rules,
    existing_draft,
    experiment_source,
    experiments,
    pipeline,
    portfolio_policy,
    provenance,
    references,
    render,
    review,
    rules,
    style_metrics,
    types as lf_types,
    venue_registry,
    venues,
)

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_RESEARCH_DIR = _REPO_ROOT / 'lib' / 'research'
_LONGFORM_DIR = _REPO_ROOT / 'lib' / 'longform'
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-research'

_RESEARCH_CUTOVER_MODULES = (
    'lib/research/action.py',
    'lib/research/action_budget.py',
    'lib/research/capabilities.py',
    'lib/research/context.py',
    'lib/research/contracts.py',
    'lib/research/decisions.py',
    'lib/research/discovery.py',
    'lib/research/draft.py',
    'lib/research/entailment.py',
    'lib/research/evaluation.py',
    'lib/research/execution_observation.py',
    'lib/research/history.py',
    'lib/research/literature.py',
    'lib/research/manuscript.py',
    'lib/research/measurements.py',
    'lib/research/observation_audit.py',
    'lib/research/persistence.py',
    'lib/research/program.py',
    'lib/research/progress.py',
    'lib/research/quality_comparison.py',
    'lib/research/receipt_pages.py',
    'lib/research/records.py',
    'lib/research/revision.py',
    'lib/research/science_reduction.py',
    'lib/research/source_index.py',
    'lib/research/telemetry.py',
    'lib/research/workspace.py',
)

_LONGFORM_CUTOVER_MODULES = (
    'lib/longform/recipe.py',
    'lib/longform/documents/appendix.py',
    'lib/longform/documents/compute_backends.py',
    'lib/longform/documents/conformance.py',
    'lib/longform/documents/content_rules.py',
    'lib/longform/documents/existing_draft.py',
    'lib/longform/documents/experiment_source.py',
    'lib/longform/documents/experiments.py',
    'lib/longform/documents/pipeline.py',
    'lib/longform/documents/portfolio_policy.py',
    'lib/longform/documents/provenance.py',
    'lib/longform/documents/references.py',
    'lib/longform/documents/render.py',
    'lib/longform/documents/review.py',
    'lib/longform/documents/rules.py',
    'lib/longform/documents/style_metrics.py',
    'lib/longform/documents/types.py',
    'lib/longform/documents/venue_registry.py',
    'lib/longform/documents/venues.py',
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r'\b_USE_RUST\b'),
    re.compile(r'\bRUST_ENABLED\b'),
    re.compile(r'\bUSE_RUST_BRIDGE\b'),
    re.compile(r'\bfallback_python\b'),
    re.compile(r'\b_PYTHON_FALLBACK\b'),
    re.compile(r'\b_FALLBACK_TO_PYTHON\b'),
    re.compile(r'\bTOFU_RESEARCH_USE_RUST\b'),
    re.compile(r'\bTOFU_RESEARCH_CLI\b'),
    re.compile(r'\bTOFU_LONGFORM_USE_RUST\b'),
    re.compile(r'\bTOFU_LONGFORM_CLI\b'),
)


def test_cli_binary_has_zero_libpython_and_version():
    cli = _rust_bridge.resolve_cli_bin()
    assert Path(cli).is_file()
    ver = subprocess.run([cli, '--version'], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith('tofu-research-cli ')
    if sys.platform.startswith('linux'):
        ldd = subprocess.run(['ldd', cli], capture_output=True, text=True, check=True)
        assert 'python' not in ldd.stdout.lower(), f'Unexpected libpython linkage: {ldd.stdout}'


def test_standalone_crate_invariants():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-research-cli"' in cargo_toml
    assert 'pyo3' not in cargo_toml.lower()
    assert (_CRATE_DIR / 'Cargo.lock').is_file()

    for entry in (_CRATE_DIR / 'src' / 'lib.rs', _CRATE_DIR / 'src' / 'bin' / 'tofu_research_cli.rs'):
        src = entry.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in src, f'Missing #![forbid(unsafe_code)] in {entry}'

    # Design Principle 3: zero hardware-derived worker caps or concurrency semaphores
    forbidden_rust = ('available_parallelism', 'num_cpus', 'sysinfo', 'pyo3')
    for rs_path in sorted((_CRATE_DIR / 'src').rglob('*.rs')):
        src = rs_path.read_text(encoding='utf-8')
        for marker in forbidden_rust:
            assert marker not in src, f'Forbidden marker {marker!r} found in {rs_path}'


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in (*_RESEARCH_CUTOVER_MODULES, *_LONGFORM_CUTOVER_MODULES):
        src = (_REPO_ROOT / rel).read_text(encoding='utf-8')
        assert '_rust_bridge' in src, f'{rel} does not route through _rust_bridge'

    for root in (_RESEARCH_DIR, _LONGFORM_DIR):
        for py_path in sorted(root.rglob('*.py')):
            src = py_path.read_text(encoding='utf-8')
            for pat in _FORBIDDEN_FALLBACK_PATTERNS:
                assert pat.search(src) is None, (
                    f'Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}'
                )


def test_rust_bridge_has_zero_env_knobs_strict_io_locking_and_gc_safe_del():
    bridge_path = _RESEARCH_DIR / '_rust_bridge.py'
    source = bridge_path.read_text(encoding='utf-8')
    tree = ast.parse(source)

    # 1. Zero environment variable reads anywhere in _rust_bridge.py
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in ('environ', 'getenv'):
            pytest.fail(f'_rust_bridge.py must not read env vars (found .{node.attr})')

    # 2. _lock must NEVER be held across JSON serialization/deserialization or sanitization
    forbidden_inside_lock = {
        '_JSON_DUMPS', '_JSON_LOADS', 'dumps', 'loads', 'sanitize_json', '_encode_frame',
    }
    for node in ast.walk(tree):
        if isinstance(node, ast.With):
            uses_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if not uses_lock:
                continue
            for sub in ast.walk(node):
                if isinstance(sub, ast.Call):
                    fn = sub.func
                    name = (
                        fn.id if isinstance(fn, ast.Name)
                        else (fn.attr if isinstance(fn, ast.Attribute) else '')
                    )
                    assert name not in forbidden_inside_lock, (
                        f'_rust_bridge._lock must not be held across {name}()'
                    )

    # 3. Zero synchronous bridge calls inside any __del__ across lib/research/ and lib/longform/
    for root in (_RESEARCH_DIR, _LONGFORM_DIR):
        for py_path in sorted(root.rglob('*.py')):
            py_tree = ast.parse(py_path.read_text(encoding='utf-8'))
            for node in ast.walk(py_tree):
                if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                    for sub in ast.walk(node):
                        if isinstance(sub, ast.Call) and isinstance(sub.func, ast.Attribute):
                            assert sub.func.attr != 'call', (
                                f'Synchronous bridge call found inside __del__ in {py_path}'
                            )


def test_cli_subcommands_execute_pure_rust():
    cli = _rust_bridge.resolve_cli_bin()

    def _run(op: str, payload: dict | None = None):
        cmd = [cli, op]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    info = _run('version')
    assert info['crate'] == 'tofu-research'
    assert info['version']

    ping = _run('ping')
    assert ping['crate'] == 'tofu-research'
    assert ping['protocol'] == 1

    ops = _run('ops')
    assert isinstance(ops, list) and len(ops) >= 300
    assert 'research_normalize_request' in ops
    assert 'longform_check_texts' in ops

    req = _run('research_normalize_request', {'direction': 'Neural scaling', 'lang': 'en'})
    assert req['direction'] == 'Neural scaling'
    assert req['lang'] == 'en'

    stats = _run('research_paired_statistics', {'method_values': [0.8, 0.9], 'baseline_values': [0.7, 0.7]})
    assert pytest.approx(stats[0]) == 0.15

    assert _run('research_normalize_source_path', {'value': './sections/intro.tex'}) == 'sections/intro.tex'

    prose = _run('longform_prose', {'latex': r'\section{Intro} We evaluate \cite{a} at 92.5\%.'})
    assert 'We evaluate' in prose and r'\cite' not in prose

    end_idx = _run('longform_break_end', {'text': r'\pagebreak[4]\label{a}', 'start': 0, 'end': 10})
    assert end_idx == len(r'\pagebreak[4]')


def test_persistent_jsonl_daemon_reused_across_research_and_longform():
    info = _rust_bridge.call('version', {})
    assert info['crate'] == 'tofu-research'
    gen_before = _rust_bridge.daemon_generation()
    pid_before = _rust_bridge._daemon_proc.pid if _rust_bridge._daemon_proc else 0
    assert gen_before >= 1 and pid_before > 0

    # --- lib/research/ single-path Rust checks ---
    req = normalize_research_request('Sparse attention', lang='en')
    assert req.direction == 'Sparse attention'
    assert normalize_source_path('sections/method.tex') == 'sections/method.tex'
    assert default_program_fields()['runs'] == []
    assert research_direction_hash('Sparse attention')
    assert normalize_doi('https://doi.org/10.1234/ABC.5') == '10.1234/abc.5'
    assert latex_escape('100% & $5') == r'100\% \& \$5'
    assert query_families('Sparse attention mechanisms for long context')
    assert isinstance(suggest_capabilities({'tool': 'run_command', 'description': 'Run experiment'}), list)
    assert action_window('unknown-model-xyz') > 0
    assert output_budget('unknown-model-xyz') > 0
    assert normalize_action_logical_budget({'token_budget': 1000, 'dispatch_budget': 5}) == {
        'token_budget': 1000, 'dispatch_budget': 5,
    }
    mean_diff, _se = paired_statistics([0.85, 0.87], [0.75, 0.77])
    assert mean_diff == pytest.approx(0.10)
    assert extract_execution_observation({'job': {'id': 'j-1', 'status': 'running'}}) == {
        'state': 'running', 'job_id': 'j-1',
    }
    assert authoritative({'execution_status': 'running'}) is False
    assert normalize_portfolio({}) == {}
    assert empty_history({'protocol': {}, 'hypothesis': 'H'})['count'] == 0
    assert empty_receipt_page_ref()['count'] == 0
    assert empty_source_index_ref()['count'] == 0
    assert paper_projection({'arxivId': '2401.00001', 'title': 'Paper'})['paperId'] == 'arxiv:2401.00001'
    assert empty_workspace('Sparse attention')['revision'] == 0
    assert _idea_packet({'id': 'idea-1', 'title': 'Sparse', 'hypothesis': 'H'})['title'] == 'Sparse'
    import hashlib
    _qtext = 'Hello 世界 test'
    assert verify_quote(
        {
            'arxiv_id': '2401.00001', 'source': 'parsed_text',
            'start': 6, 'end': 8, 'quote': '世界',
            'snapshot_sha256': hashlib.sha256(_qtext.encode('utf-8')).hexdigest(),
        },
        {'2401.00001': {'source': 'parsed_text', 'content': _qtext}},
    )
    assert _clean_judgement({
        'scores': {
            'survey_coverage': 4, 'evidence_traceability': 4, 'gap_specificity': 4,
            'synthesis_quality': 4, 'idea_relevance': 4, 'idea_mechanism_depth': 4,
            'idea_falsifiability': 4, 'gate_selectivity': 4,
        },
        'worth_following_up': True,
        'summary': 'Strong work.',
    }, model='judge-a') is not None
    assert identify_revision({'accepted': [{'title': 'A'}]})['accepted'][0]['idea_id']
    assert aggregate_research_usage({'total_tokens': 10}, {'total_tokens': 20})['total']['total_tokens'] == 30
    assert project_progress(None, {'type': 'heartbeat'})['execution_state'] == 'running'
    assert compare_quality([])['valid_pair_count'] == 0
    from tests.support.research_observations import observation_payload
    _proto = {
        'dataset': 'held-out', 'primary_metric': 'accuracy', 'baseline': 'reference',
        'random_seeds': [1, 2],
        'decision_rule': {'direction': 'higher', 'minimum_effect': 0.0, 'uncertainty_multiplier': 2.0},
    }
    _seed_obs = observation_payload(_proto, 'synthetic')['scientific_observations']
    obs = build_paired_observation(
        _proto,
        comparison=_seed_obs['comparison'],
        partitions=_seed_obs['partitions'],
        method_samples=[{'seed': 1, 'value': 0.9}, {'seed': 2, 'value': 0.92}],
        baseline_samples=[{'seed': 1, 'value': 0.8}, {'seed': 2, 'value': 0.82}],
    )
    assert obs['scientific_observations']['samples']['seeds'] == [1, 2]

    # --- lib/longform/ single-path Rust checks ---
    assert lf_types.document_type('paper').name == 'paper'
    assert style_metrics.prose(r'\section{A} Hello world.').strip() == 'A Hello world.'
    assert isinstance(rules.lint_text(rules.rules_for('paper'), 'intro', 'Clean academic prose.'), list)
    pool = provenance.SourcePool({'src': 'Accuracy reaches 92.5%.'}, bib_keys={'k1'})
    assert provenance.check({'intro': r'Accuracy reaches 92.5\% \cite{k1}.'}, pool, latex=True)['unsourced'] == []
    assert existing_draft.macros(r'\newcommand{\ours}{ToFu}')['commands']['ours'] == (0, 'ToFu')
    ed = venue_registry.edition('neurips-2026')
    assert isinstance(content_rules.content_rule_rows(ed, r'\section{Intro} Text.'), list)
    assert portfolio_policy.assess(portfolio_policy.OWNER_CCF_A, 'NeurIPS')['policy'] == portfolio_policy.OWNER_CCF_A
    assert references.describe({'key': 'k1', 'status': 'missing_bib'})
    assert venues.venue_terms('neurips', year=2026)['edition'] == 'neurips-2026'
    assert conformance.headings(r'\section{Introduction} Text') == ['Introduction']
    assert isinstance(appendix.plan_paths({'sections': [{'path': 'appendix/a.tex'}]}), list)
    assert 'calibrated' in review.review_verdict(8, judge_model='judge', digest='d' * 64)
    assert 'figure' in render.figure_block({'path': 'fig.pdf', 'caption': 'Cap', 'label': 'fig:1'})
    assert compute_backends._same_json_value({'a': 1}, {'a': 1}) is True
    from types import SimpleNamespace
    _code = b'print(1)\n'
    _root, _zip_bytes, _src_meta, _manifest = experiment_source._bundle(
        SimpleNamespace(scope='test-actor', project_root='/tmp/tofu-test-exp'),
        _code, hashlib.sha256(_code).hexdigest(), {'arms': ['base']}, 'local',
        'cell-0', 'base', 1, 1,
    )
    assert _zip_bytes and _manifest['code_sha256'] == hashlib.sha256(_code).hexdigest()
    assert experiments._python_block('```python\nprint(1)\n```').strip() == 'print(1)'
    assert pipeline._slug('Hello World!') == 'Hello-World'
    assert longform_recipe._parse_json('{"ok": true}') == {'ok': True}

    # Exact same persistent JSONL daemon process handled ALL research + longform calls!
    assert _rust_bridge.daemon_generation() == gen_before
    assert _rust_bridge._daemon_proc is not None
    assert _rust_bridge._daemon_proc.pid == pid_before


def test_gc_finalizer_drops_stateful_handles_without_deadlock():
    _rust_bridge.call('version', {})
    gen_before = _rust_bridge.daemon_generation()

    for _ in range(12):
        exec_red = ExecutionStateReducer()
        assert exec_red._handle > 0
        exec_red.observe({'tool': 'run_command', 'status': 'done'}, 'completed')
        sci_red = ScientificReceiptReducer()
        assert sci_red._handle > 0
        pool = provenance.SourcePool({'s': 'accuracy 91.2%'}, bib_keys={'k1'})
        assert pool._handle > 0
        assert provenance.check({'intro': 'accuracy 91.2%'}, pool, latex=False)['unsourced'] == []
        del exec_red, sci_red, pool

    gc.collect()
    # Queued drops are drained lock-free on the next RPC call without deadlocking.
    ver = _rust_bridge.call('version', {})
    assert ver['crate'] == 'tofu-research'
    assert _rust_bridge.daemon_generation() == gen_before


def test_fail_closed_when_cli_binary_missing_and_recovers():
    original = _rust_bridge.resolve_cli_bin()
    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-research-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            normalize_research_request('Fail closed check', lang='en')
        with pytest.raises(RuntimeError, match='not executable'):
            style_metrics.prose('Fail closed check')
    finally:
        _rust_bridge.set_cli_bin(None)

    assert Path(_rust_bridge.resolve_cli_bin()) == Path(original)
    assert normalize_research_request('Recovered', lang='en').direction == 'Recovered'
    assert style_metrics.prose('Recovered').strip() == 'Recovered'

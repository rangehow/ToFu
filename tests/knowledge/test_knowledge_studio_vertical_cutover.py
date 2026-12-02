"""Vertical cutover verification for standalone pure-Rust `packages/tofu-knowledge-studio`
backing ALL 5 domains:
  - `lib/translate/` (21 cut-over modules)
  - `lib/skills/` (19 cut-over modules)
  - `lib/knowledge/` (12 cut-over modules + shared `_rust_bridge.py`)
  - `lib/daily_report/` (8 cut-over modules)
  - `lib/optimizer/` (13 cut-over modules)

Proves:
  1. Single-path Rust execution across ALL 5 domains (73 cut-over modules),
     with ZERO dual pure-Python fallback markers anywhere across all 5 trees.
  2. Persistent `tofu-knowledge-studio-cli jsonl` daemon PID & generation reuse
     across `translate`, `skills`, `knowledge`, `daily_report`, and `optimizer`.
  3. GC finalization lock safety for stateful Rust handles (`CompletedTranslationCache`,
     `_FrozenCache`, `IncrementalOperationBuffer`) — lock-free `queue_drop`, zero
     synchronous RPC calls inside `__del__`, zero deadlocks.
  4. Strict bridge invariants on `lib/knowledge/_rust_bridge.py`:
     - Zero new env knobs / `os.environ` / `os.getenv`.
     - Fork-safe via `os.register_at_fork`.
     - Stdlib JSON codecs and subprocess entry points bound at import time.
     - `_lock` held STRICTLY around daemon lifecycle + pipe I/O ONLY (NEVER across
       `_JSON_DUMPS`, `_JSON_LOADS`, `sanitize_json`, or `_encode_frame`).
     - Zero `lib.*` imports at module scope (storage-free & startup-dormant).
     - Zero synchronous bridge calls inside any `__del__` across all 5 domains.
  5. Direct CLI subcommand execution (`tofu-knowledge-studio-cli <op> --json ...`)
     spanning `version`, `ping`, `ops`, and all 5 domain op prefixes.
  6. Fail-closed `RuntimeError` when `tofu-knowledge-studio-cli` is missing across
     ALL 5 domains, plus clean recovery.
  7. Standalone pure-Rust crate invariants (`[workspace]`, `crate-type = ["rlib"]`,
     `rust-version = "1.85"`, `#![forbid(unsafe_code)]`, offline `Cargo.lock`,
     Design Principle 3 zero hardware-derived worker caps, zero `pyo3`, and `ldd`
     zero `libpython` linkage).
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

from lib.knowledge import _rust_bridge
from lib.knowledge.assets import detect_image_mime, proxy_text
from lib.knowledge.chunking import chunk_document
from lib.knowledge.ingest import detect_kind
from lib.knowledge.resource_policy import resolve_knowledge_visual_budget
from lib.knowledge.store import search_tokens
from lib.knowledge.tool import _format_results as format_knowledge_results

from lib.translate import (
    _completed_cache,
    _operation_buffer,
    dedup as translate_dedup,
    notranslate as translate_notranslate,
    prompt as translate_prompt,
    skip_policy as translate_skip_policy,
    status as translate_status,
)
from lib.translate.engine import (
    _quality_checks as translate_quality_checks,
    _split as translate_split,
)

from lib.skills import (
    activation as skills_activation,
    catalog as skills_catalog,
    discovery as skills_discovery,
    env as skills_env,
    online_catalog as skills_online_catalog,
    search_policy as skills_search_policy,
    tools as skills_tools,
)

from lib.daily_report import (
    conversations as dr_conversations,
    cost as dr_cost,
    llm as dr_llm,
    prompts as dr_prompts,
    storage as dr_storage,
    todos as dr_todos,
)

from lib.optimizer import proposer as opt_proposer
from lib.optimizer.analyzer import (
    _audit as opt_audit,
    _domains as opt_domains,
    _issues as opt_issues,
    _logs as opt_logs,
)

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-knowledge-studio'
_DOMAIN_DIRS = (
    _REPO_ROOT / 'lib' / 'translate',
    _REPO_ROOT / 'lib' / 'skills',
    _REPO_ROOT / 'lib' / 'knowledge',
    _REPO_ROOT / 'lib' / 'daily_report',
    _REPO_ROOT / 'lib' / 'optimizer',
)

_DIRECT_BRIDGE_CUTOVER_MODULES = (
    # lib/translate (21)
    'lib/translate/_completed_cache.py',
    'lib/translate/_operation_buffer.py',
    'lib/translate/commit.py',
    'lib/translate/dedup.py',
    'lib/translate/display_texts.py',
    'lib/translate/engine/_candidate.py',
    'lib/translate/engine/_engine.py',
    'lib/translate/engine/_quality_checks.py',
    'lib/translate/engine/_split.py',
    'lib/translate/errors.py',
    'lib/translate/execution.py',
    'lib/translate/incremental.py',
    'lib/translate/model_gate.py',
    'lib/translate/notranslate.py',
    'lib/translate/pptx.py',
    'lib/translate/prompt.py',
    'lib/translate/runtime/_segments.py',
    'lib/translate/runtime/_worker.py',
    'lib/translate/skip_policy.py',
    'lib/translate/status.py',
    'lib/translate/terminal.py',
    # lib/skills (19)
    'lib/skills/activation.py',
    'lib/skills/automation/artifacts.py',
    'lib/skills/automation/mtskills_cli.py',
    'lib/skills/automation/source_records.py',
    'lib/skills/automation/source_settings.py',
    'lib/skills/catalog.py',
    'lib/skills/catalog_install.py',
    'lib/skills/discovery.py',
    'lib/skills/env.py',
    'lib/skills/injection.py',
    'lib/skills/installer.py',
    'lib/skills/load.py',
    'lib/skills/online_catalog.py',
    'lib/skills/paths.py',
    'lib/skills/promote.py',
    'lib/skills/registry.py',
    'lib/skills/search_policy.py',
    'lib/skills/settings.py',
    'lib/skills/tools.py',
    # lib/knowledge (12)
    'lib/knowledge/assets.py',
    'lib/knowledge/chunking.py',
    'lib/knowledge/enrichment.py',
    'lib/knowledge/enrichment_lane.py',
    'lib/knowledge/image_ocr_jobs.py',
    'lib/knowledge/ingest.py',
    'lib/knowledge/ocr.py',
    'lib/knowledge/repository.py',
    'lib/knowledge/resource_policy.py',
    'lib/knowledge/search.py',
    'lib/knowledge/store.py',
    'lib/knowledge/tool.py',
    # lib/daily_report (8)
    'lib/daily_report/calendar_overview.py',
    'lib/daily_report/conversations.py',
    'lib/daily_report/cost.py',
    'lib/daily_report/llm.py',
    'lib/daily_report/prompts.py',
    'lib/daily_report/storage.py',
    'lib/daily_report/todos.py',
    'lib/daily_report/token_costs.py',
    # lib/optimizer (7 direct + 6 analyzer submodules via _logs._rcall)
    'lib/optimizer/actions/block_search_domain.py',
    'lib/optimizer/analyzer/_cache.py',
    'lib/optimizer/analyzer/_logs.py',
    'lib/optimizer/applier.py',
    'lib/optimizer/orchestrator.py',
    'lib/optimizer/proposer.py',
    'lib/optimizer/storage.py',
)

_OPTIMIZER_RCALL_MODULES = (
    'lib/optimizer/analyzer/_audit.py',
    'lib/optimizer/analyzer/_domains.py',
    'lib/optimizer/analyzer/_issues.py',
    'lib/optimizer/analyzer/_metrics.py',
    'lib/optimizer/analyzer/_model.py',
    'lib/optimizer/analyzer/_signals.py',
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r'\b_USE_RUST\b'),
    re.compile(r'\bRUST_ENABLED\b'),
    re.compile(r'\bUSE_RUST_BRIDGE\b'),
    re.compile(r'\bfallback_python\b'),
    re.compile(r'\b_PYTHON_FALLBACK\b'),
    re.compile(r'\b_FALLBACK_TO_PYTHON\b'),
    re.compile(r'\bTOFU_KNOWLEDGE_STUDIO_USE_RUST\b'),
    re.compile(r'\bTOFU_KNOWLEDGE_STUDIO_CLI\b'),
)


def test_cli_binary_has_zero_libpython_and_version():
    cli = _rust_bridge.resolve_cli_bin()
    assert Path(cli).is_file()
    ver = subprocess.run([cli, '--version'], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith('tofu-knowledge-studio-cli ')
    if sys.platform.startswith('linux'):
        ldd = subprocess.run(['ldd', cli], capture_output=True, text=True, check=True)
        assert 'python' not in ldd.stdout.lower(), f'Unexpected libpython linkage: {ldd.stdout}'


def test_standalone_crate_invariants():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-knowledge-studio-cli"' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'pyo3' not in cargo_toml.lower()
    assert (_CRATE_DIR / 'Cargo.lock').is_file()

    for entry in (
        _CRATE_DIR / 'src' / 'lib.rs',
        _CRATE_DIR / 'src' / 'bin' / 'tofu_knowledge_studio_cli.rs',
    ):
        src = entry.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in src, f'Missing #![forbid(unsafe_code)] in {entry}'

    # Design Principle 3: zero hardware-derived worker caps or concurrency semaphores
    forbidden_rust = ('available_parallelism', 'num_cpus', 'sysinfo', 'pyo3')
    for rs_path in sorted((_CRATE_DIR / 'src').rglob('*.rs')):
        src = rs_path.read_text(encoding='utf-8')
        for marker in forbidden_rust:
            assert marker not in src, f'Forbidden marker {marker!r} found in {rs_path}'


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in _DIRECT_BRIDGE_CUTOVER_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding='utf-8')
        assert '_rust_bridge' in src, f'{rel} does not route through _rust_bridge'

    for rel in _OPTIMIZER_RCALL_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding='utf-8')
        assert ('_rcall' in src or '_scan_with_spy' in src), (
            f'{rel} does not route through _logs._rcall/_scan_with_spy'
        )

    for root in _DOMAIN_DIRS:
        for py_path in sorted(root.rglob('*.py')):
            src = py_path.read_text(encoding='utf-8')
            for pat in _FORBIDDEN_FALLBACK_PATTERNS:
                assert pat.search(src) is None, (
                    f'Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}'
                )


def test_rust_bridge_has_zero_env_knobs_strict_io_locking_fork_safety_and_gc_safe_del():
    bridge_path = _REPO_ROOT / 'lib' / 'knowledge' / '_rust_bridge.py'
    source = bridge_path.read_text(encoding='utf-8')
    tree = ast.parse(source)

    # 1. Zero environment variable reads anywhere in _rust_bridge.py
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in ('environ', 'getenv'):
            pytest.fail(f'_rust_bridge.py must not read env vars (found .{node.attr})')

    # 2. Fork safety registered and stdlib JSON/subprocess bindings captured at import time
    assert 'register_at_fork' in source
    assert '_JSON_DUMPS = json.dumps' in source
    assert '_JSON_LOADS = json.loads' in source
    assert '_SUBPROCESS_POPEN = subprocess.Popen' in source

    # 3. Zero top-level `lib.*` imports in _rust_bridge.py (storage-free & startup-dormant)
    for node in tree.body:
        if isinstance(node, ast.Import):
            for alias in node.names:
                assert not alias.name.startswith('lib'), f'Top-level lib import in bridge: {alias.name}'
        elif isinstance(node, ast.ImportFrom) and node.module:
            assert not node.module.startswith('lib'), f'Top-level lib import in bridge: {node.module}'

    # 4. _lock must NEVER be held across JSON serialization/deserialization or sanitization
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

    # 5. Zero synchronous bridge calls inside any __del__ across all 5 domains
    for root in _DOMAIN_DIRS:
        for py_path in sorted(root.rglob('*.py')):
            py_tree = ast.parse(py_path.read_text(encoding='utf-8'))
            for node in ast.walk(py_tree):
                if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                    for sub in ast.walk(node):
                        if isinstance(sub, ast.Call) and isinstance(sub.func, ast.Attribute):
                            assert sub.func.attr not in ('call', 'call_with_bytes'), (
                                f'Synchronous bridge call found inside __del__ in {py_path}'
                            )


def test_cli_subcommands_execute_pure_rust_across_all_five_domains():
    cli = _rust_bridge.resolve_cli_bin()

    def _run(op: str, payload: dict | None = None):
        cmd = [cli, op]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    info = _run('version')
    assert info['crate'] == 'tofu-knowledge-studio'
    assert info['protocol'] == 1

    ping = _run('ping')
    assert ping['ok'] is True
    assert ping['crate'] == 'tofu-knowledge-studio'

    ops = _run('ops')
    assert isinstance(ops, list) and len(ops) >= 340
    for prefix in ('translate_', 'skills_', 'knowledge_', 'daily_report_', 'optimizer_'):
        assert any(op.startswith(prefix) for op in ops), f'Missing {prefix}* ops'

    # 1. translate_*
    assert _run('translate_wrap_for_translation', {'text': 'Hello'}) == '<translate>\nHello\n</translate>'
    # 2. skills_*
    assert _run('skills_search_words', {'value': 'Android Frida'}) == ['android', 'frida']
    # 3. knowledge_*
    assert 'quantum' in _run('knowledge_search_tokens', {'text': 'Quantum computing notes'})
    # 4. daily_report_*
    assert _run('daily_report_is_report_date', {'date': '2026-08-27'}) is True
    assert _run('daily_report_is_report_date', {'date': '../etc/passwd'}) is False
    # 5. optimizer_*
    assert _run('optimizer_domain_of', {'url': 'https://docs.example.org/guide'}) == 'docs.example.org'


def test_persistent_jsonl_daemon_reused_across_all_five_domains():
    info = _rust_bridge.call('version', {})
    assert info['crate'] == 'tofu-knowledge-studio'
    gen_before = _rust_bridge.daemon_generation()
    pid_before = _rust_bridge._daemon_proc.pid if _rust_bridge._daemon_proc else 0
    assert gen_before >= 1 and pid_before > 0

    # --- 1. lib/translate/ ---
    assert '翻译' in translate_prompt._build_translate_prompt('Chinese')
    assert translate_status._format_status_message({'kind': 'translating', 'attempt': 1, 'elapsed': 2})
    cleaned, blocks = translate_notranslate._extract_notranslate_blocks('Hi <notranslate>x()</notranslate>')
    assert translate_notranslate._reattach_notranslate_blocks(cleaned, blocks) == 'Hi x()'
    assert translate_dedup._dedup_repetition_loop('clean text')[1] is False
    assert translate_skip_policy.identity_invariant_reason('12345', 'Chinese')[0] is True
    assert translate_split._ends_midsentence('Complete sentence.') is False
    assert translate_quality_checks._targets_chinese('Chinese') is True

    # --- 2. lib/skills/ ---
    assert len(skills_tools.ALL_SKILL_TOOLS) == 4
    assert skills_search_policy.words('Android Frida') == ['android', 'frida']
    assert len(skills_catalog.get_catalog()) == 15
    assert isinstance(skills_discovery.search_skill_catalog('pdf'), list)
    assert skills_env.entry_name('demo', 'API_KEY', owner_user_id=1) == 'skill.u1.demo.api_key'
    cid = skills_online_catalog.build_clawhub_catalog_id('owner', 'demo-skill')
    assert skills_online_catalog.parse_clawhub_catalog_id(cid) == ('owner', 'demo-skill')
    assert skills_activation.instruction_receipt('demo', 'abc123', trigger='explicit')['skill_id'] == 'demo'

    # --- 3. lib/knowledge/ ---
    assert len(chunk_document('# Heading\n\nBody text for knowledge chunking.')) == 1
    assert 'token' in search_tokens('Knowledge token check')
    assert detect_kind(b'%PDF-1.7\n', 'doc.pdf') == '.pdf'
    assert detect_image_mime(b'\x89PNG\r\n\x1a\n' + b'\x00' * 16) == 'image/png'
    assert 'Chart' in proxy_text('deck.pdf', {'caption': 'Chart'})
    assert resolve_knowledge_visual_budget({}).max_asset_bytes > 0
    assert 'No matching' in format_knowledge_results([])

    # --- 4. lib/daily_report/ ---
    assert len(dr_prompts._QUOTES) > 0
    assert dr_llm._pick_persona({'totalConversations': 1})['name']
    assert dr_todos._fuzzy_todo_match('Finish Rust cutover', 'finish rust cutover') is True
    assert dr_storage._is_report_date('2026-12-02') is True
    assert dr_conversations._safe_int_ts('1700000000') == 1700000000
    assert dr_cost._should_pin_day('2026-01-01', '2026-01-02', {'2026-01-01'}) is True

    # --- 5. lib/optimizer/ ---
    assert opt_logs._parse_app_log_ts('2026-08-27 12:34:56,789 INFO hello') is not None
    assert opt_audit._parse_audit_line('{"event": "test"}') == {'event': 'test'}
    assert opt_issues._classify_error_signature('TimeoutError: request timed out') is not None
    assert opt_domains._domain_of('https://sub.example.com/a') == 'sub.example.com'
    assert '[REDACTED' in opt_proposer._redact('sk-abcdefghijklmnopqrstuvwxyz123456')

    # Exact same persistent JSONL daemon process handled ALL 5 domains!
    assert _rust_bridge.daemon_generation() == gen_before
    assert _rust_bridge._daemon_proc is not None
    assert _rust_bridge._daemon_proc.pid == pid_before


def test_gc_finalizer_drops_stateful_handles_without_deadlock():
    _rust_bridge.call('version', {})
    gen_before = _rust_bridge.daemon_generation()

    for idx in range(10):
        cache = _completed_cache.CompletedTranslationCache()
        cache.put_pair(f'seg-{idx}', 'hello', '你好')
        frozen = cache.freeze()
        assert frozen.translations[f'seg-{idx}'] == '你好'
        frozen.close()

        buf = _operation_buffer.IncrementalOperationBuffer()
        buf.put_segment(f'seg-{idx}', 'hello')
        buf.close()

        del frozen, cache, buf

    gc.collect()
    # Queued handle drops are drained lock-free on the next RPC call without deadlocking.
    ver = _rust_bridge.call('version', {})
    assert ver['crate'] == 'tofu-knowledge-studio'
    assert _rust_bridge.daemon_generation() == gen_before


def test_fail_closed_when_cli_binary_missing_and_recovers():
    original = _rust_bridge.resolve_cli_bin()
    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-knowledge-studio-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            translate_prompt._wrap_for_translation('fail closed')
        with pytest.raises(RuntimeError, match='not executable'):
            skills_search_policy.words('fail closed')
        with pytest.raises(RuntimeError, match='not executable'):
            chunk_document('fail closed')
        with pytest.raises(RuntimeError, match='not executable'):
            dr_storage._is_report_date('2026-12-02')
        with pytest.raises(RuntimeError, match='not executable'):
            opt_domains._domain_of('https://example.com')
    finally:
        _rust_bridge.set_cli_bin(None)

    assert Path(_rust_bridge.resolve_cli_bin()) == Path(original)
    assert translate_prompt._wrap_for_translation('ok') == '<translate>\nok\n</translate>'
    assert skills_search_policy.words('Recovered') == ['recovered']
    assert len(chunk_document('Recovered text')) == 1
    assert dr_storage._is_report_date('2026-12-02') is True
    assert opt_domains._domain_of('https://example.com') == 'example.com'

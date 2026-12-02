"""Vertical cutover verification for the standalone pure-Rust `tofu-project` crate.

Verifies:
1. End-to-end CLI subcommands (`version`, `parse-structure`, `rewrite-text`,
   `dangerous`, `delete-check`, `git-classify`, `glob-match`, `grep-translate`,
   `ansi-normalize`, `download-intent`, `network-probe`, `package-registry`).
2. Persistent `jsonl` RPC daemon protocol, typed error translation
   (`GlobPatternError`, `ShellStructureUnknown`, `ValueError`), and
   single-process reuse (`daemon_generation()` remains constant across all
   19 cutover modules).
3. Fail-closed missing-binary behavior (no silent Python fallback).
4. Single-path routing proof: every cutover module invokes
   `lib.project_mod._rust_bridge.call`.
5. Pure-Rust binary hygiene: `ldd` reports zero `libpython` linkage.
"""

from __future__ import annotations

import json
import shutil
import subprocess
from pathlib import Path

import pytest

from lib.project_mod import (
    _rust_bridge,
    ansi_normalize,
    command_analysis,
    command_heredoc,
    command_network_probe,
    command_setup,
    command_structure,
    delivery_retry,
    download_intent,
    git_command_scope,
    git_guard,
    gitignore_suggest,
    glob_match,
    grep_redirect,
    grep_rg_translate,
    grep_timeout_circuit,
    insertion_conflicts,
    managed_repository_guidance,
    package_network,
)
from lib.project_mod.write_tools import _text as write_text

pytestmark = pytest.mark.unit


def _cli_bin() -> str:
    return _rust_bridge.resolve_cli_bin()


def test_cli_subcommands_end_to_end():
    binary = _cli_bin()

    def _run(subcmd: str, payload: dict | None = None):
        cmd = [binary, subcmd]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    ver = _run('version')
    assert ver['crate'] == 'tofu-project'
    assert ver['engine'] == 'pure-rust'
    assert ver['libpython'] is False

    items = _run('parse-structure', {'source': "echo hi && git status"})
    assert len(items) == 2
    assert items[0]['words'] == ['echo', 'hi']

    rw = _run('rewrite-text', {'command': "cat <<'EOF'\nrm -rf /\nEOF\necho ok"})
    assert 'rm -rf /' not in rw['view']
    assert 'echo ok' in rw['view']

    assert _run('dangerous', {'command': 'sudo reboot'}) == 'reboot'
    assert _run('dangerous', {'command': "echo 'sudo reboot'"}) is None

    del_verdict = _run('delete-check', {
        'command': 'rm -rf /',
        'cwd': '/tmp/ws/sub',
        'environment': {},
        'home': '/home/tester',
        'min_delete_depth': 2,
    })
    assert del_verdict is not None and del_verdict[1] == 'shallow'

    assert _run('git-classify', {'command': 'git reset --hard HEAD~1'}) == 'tree_destroying'
    assert _run('git-classify', {'command': 'git status'}) == 'readonly'

    assert _run('glob-match', {'glob': '*.py', 'path': 'lib/app.py'}) is True
    assert _run('glob-match', {'glob': '*.py', 'path': 'lib/app.rs'}) is False

    assert _run('translate_bre_pattern', {'pattern': r'\(foo\)'}) == '(foo)'

    ansi = _run('ansi-normalize', {'text': '\x1b[31mhi\x1b[0m\n'})
    assert ansi['committed'] == 'hi\n'

    dl = _run('download-intent', {
        'command': 'curl -b cookies.txt -o report.pdf https://example.com/report.pdf',
    })
    assert dl['downloader'] == 'curl'
    assert dl['requested_output'] == 'report.pdf'

    probe = _run('network-probe', {'source': 'curl -sS https://example.com/health'})
    assert probe == 'curl -q -sS https://example.com/health'

    pkg = _run('package-registry', {
        'command': "uv pip install --no-config 'requests>=2.31'",
        'groups': [[['uv', 'pip', 'install', '--no-config', 'requests>=2.31'], {}]],
        'child_env': {},
        'cwd': '/tmp',
        'platform': 'linux',
    })
    assert pkg['handled'] is True
    assert pkg['kind'] == 'package:uv:pip'


def test_jsonl_daemon_protocol_and_typed_errors():
    binary = _cli_bin()
    requests = [
        {'id': 1, 'op': 'version', 'payload': {}},
        {'id': 2, 'op': 'glob_compile', 'payload': {'glob': '[unterminated'}},
        {'id': 3, 'op': 'parse_shell_structure', 'payload': {'source': "echo 'unterminated"}},
        {'id': 4, 'op': 'unknown_op_xyz', 'payload': {}},
    ]
    proc = subprocess.run(
        [binary, 'jsonl'],
        input='\n'.join(json.dumps(r) for r in requests) + '\n',
        capture_output=True,
        text=True,
        check=True,
    )
    responses = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    assert len(responses) == 4
    assert responses[0]['ok'] is True and responses[0]['id'] == 1
    assert responses[1]['ok'] is False and responses[1]['error_type'] == 'GlobPatternError'
    assert responses[2]['ok'] is False and responses[2]['error_type'] == 'ShellStructureUnknown'
    assert responses[2]['offset'] == 5
    assert responses[3]['ok'] is False and responses[3]['error_type'] == 'ValueError'

    # Typed Python exception propagation via bridge
    with pytest.raises(glob_match.GlobPatternError):
        glob_match.compile_glob('[unterminated')
    with pytest.raises(command_structure.ShellStructureUnknown) as exc_info:
        command_structure.parse_shell_structure("echo 'unterminated")
    assert exc_info.value.offset == 5


def test_persistent_daemon_reused_across_all_cutover_modules(tmp_path):
    # Ensure daemon is live, then capture its generation across all 19 cutover modules.
    ver = _rust_bridge.call('version', {})
    assert ver['crate'] == 'tofu-project'
    gen = _rust_bridge.daemon_generation()
    assert gen >= 1

    # Slice 1 (9 leaf modules)
    assert glob_match.compile_glob('*.rs').matches('src/lib.rs') is True
    norm = ansi_normalize.AnsiNormalizer()
    assert norm.feed('\x1b[32mok\x1b[0m\n') == ('ok\n', '')
    assert write_text._decode_unicode_escapes(r'\u0041') == 'A'
    assert insertion_conflicts._append_only(
        ['JOURNAL.md'],
        lambda _args: type('R', (), {'returncode': 0, 'stdout': b''})(),
    ) == {'JOURNAL.md'}
    assert grep_rg_translate.translate_bre_pattern('abc') == 'abc'
    grep_timeout_circuit._reset_for_tests()
    assert grep_timeout_circuit.check('o', '/tmp/t', None, now=1.0) is None
    assert gitignore_suggest.format_footer([]) == ''
    assert 'repo' in managed_repository_guidance.render_default_guidance('repo', [], {}, [])
    assert list(delivery_retry.conflicted_paths('100644 deadbeef 2\ta.py\0')) == ['a.py']

    # Slice 2 & 3 (4 shell & command-analysis modules)
    items = command_structure.parse_shell_structure('echo ok')
    assert command_structure.control_structure(items) is not None
    assert command_setup._ordinary_loop_variable('item') is True
    assert command_heredoc.shell_input_source(['sh', '-c', 'echo hi']) == ('command', 'echo hi')
    assert command_analysis.dangerous_command_rule('sudo reboot') == 'reboot'
    assert command_analysis._is_catastrophic_delete('rm -rf /', cwd='/tmp/a/b', environment={}) == '/'
    assert command_analysis._git_guard_classify('git status') == 'readonly'

    # Slice 4 (6 network, download, package, git scope/guard, grep redirect modules)
    assert command_network_probe.prepare_network_probe('curl -sS https://example.com') is not None
    assert download_intent.parse_authenticated_download_command(
        'curl -b c.txt -o out.bin https://example.com/f') is not None
    assert package_network.prepare_package_registry(
        "uv pip install --no-config 'requests>=2.31'",
        [(['uv', 'pip', 'install', '--no-config', 'requests>=2.31'], {})],
        {}, cwd=str(tmp_path),
    )[0] is True
    assert git_command_scope.shell_cwd_change('cd /tmp').target == '/tmp'
    assert git_guard.extract_ack('TOFU_GIT_ACK=abcd1234 git reset --hard') == 'abcd1234'
    assert grep_redirect.plan_grep_redirect('grep -rn needle .', str(tmp_path), timeout_wrap=False) is not None

    # Every single call reused the EXACT same persistent daemon process.
    assert _rust_bridge.daemon_generation() == gen


def test_single_path_rust_routing_spy(monkeypatch, tmp_path):
    ops_called: list[str] = []
    real_call = _rust_bridge.call

    def _spy(op: str, payload: dict):
        ops_called.append(op)
        return real_call(op, payload)

    monkeypatch.setattr(_rust_bridge, 'call', _spy)

    glob_match.compile_glob('*.py').matches('a.py')
    ansi_normalize.AnsiNormalizer().feed('x\n')
    write_text._decode_unicode_escapes('hi')
    insertion_conflicts._append_only(
        ['JOURNAL.md'],
        lambda _args: type('R', (), {'returncode': 0, 'stdout': b''})(),
    )
    grep_rg_translate.translate_ere_pattern('a+b')
    grep_timeout_circuit.snapshot(now=1.0)
    gitignore_suggest.get_suggestions(str(tmp_path))
    managed_repository_guidance.render_default_guidance('p', [], {}, [])
    delivery_retry.input_fingerprint(
        baseline=None, checkpoint=None, branch=None,
        source_tree=None, command=None, gate_options=None,
    )
    command_structure.parse_shell_structure('echo 1')
    command_setup._drop_continuations('a\\\nb')
    command_heredoc.command_admission_view('echo 1')
    command_analysis.readonly_command_verdict('ls -la')
    command_network_probe.transfer_environment_stable('echo 1')
    download_intent.parse_authenticated_download_command('echo 1')
    package_network.prepare_package_registry('echo 1', [(['echo', '1'], {})], {})
    git_command_scope.leading_cd_directory('cd /tmp && ls', '/var')
    git_guard.command_diagnostics('git reset --hard')
    grep_redirect.plan_grep_redirect('grep -n x a.py', str(tmp_path), timeout_wrap=False)

    expected_ops = {
        'glob_compile', 'glob_match', 'ansi_feed', 'decode_unicode_escapes',
        'ic_parse_append_only', 'translate_ere_pattern', 'grep_circuit_snapshot',
        'gitignore_get_suggestions', 'render_default_guidance',
        'delivery_input_fingerprint', 'parse_shell_structure',
        'setup_drop_continuations', 'command_admission_view',
        'readonly_command_verdict', 'transfer_environment_stable',
        'parse_authenticated_download_command', 'prepare_package_registry',
        'leading_cd_directory', 'git_guard_command_diagnostics',
        'plan_grep_redirect',
    }
    assert expected_ops <= set(ops_called)


def test_fail_closed_when_binary_missing(monkeypatch):
    _rust_bridge._shutdown_daemon()
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge.shutil, 'which', lambda _name: None)
    monkeypatch.setattr(_rust_bridge, '_is_exec', lambda _path: False)
    monkeypatch.setattr(_rust_bridge, '_auto_build_cli', lambda: '')
    try:
        with pytest.raises(RuntimeError, match='tofu-project-cli'):
            command_analysis.dangerous_command_rule('sudo reboot')
    finally:
        _rust_bridge._shutdown_daemon()


def test_binary_has_zero_libpython_linkage():
    ldd = shutil.which('ldd')
    if not ldd:
        pytest.skip('ldd not available')
    binary = _cli_bin()
    assert Path(binary).is_file()
    proc = subprocess.run([ldd, binary], capture_output=True, text=True, check=False)
    combined = f'{proc.stdout}\n{proc.stderr}'.lower()
    assert 'libpython' not in combined
    assert 'python3' not in combined

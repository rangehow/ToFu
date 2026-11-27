"""Legacy Cargo CLI: local-only ordinary commands, explicit refusal for unsafe migration.

Every executable below is a fake: no test runs Cargo, Hope, a network request,
or changes a real target directory.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

ROOT = Path(__file__).resolve().parents[2]
WRAPPER = ROOT / 'scripts' / 'remote_cargo.py'
pytestmark = pytest.mark.unit


@pytest.fixture
def harness(tmp_path: Path):
    crate = tmp_path / 'project with spaces' / 'crate'
    crate.mkdir(parents=True)
    target = crate / 'target'
    target.mkdir()
    (target / 'keep').write_text('real-target-is-not-a-scratch-directory')
    binary = tmp_path / 'bin'
    binary.mkdir()
    log = tmp_path / 'calls.jsonl'
    (binary / 'cargo').write_text(
        f'#!{sys.executable}\n'
        'import json, os, sys\n'
        'with open(os.environ["CALLS"], "a") as f:\n'
        ' f.write(json.dumps({"executable": os.path.basename(sys.argv[0]), '
        '"argv": sys.argv[1:], "cwd": os.getcwd(), '
        '"target": os.environ.get("CARGO_TARGET_DIR"), '
        '"marker": os.environ.get("TEST_MARKER")}) + "\\n")\n'
        'if sys.argv[1:] == ["--list", "--color=never"]:\n'
        ' print("Installed Commands:")\n'
        ' print(os.environ.get("CLIPPY_ROW", "    clippy   Formats the crate"))\n'
        ' sys.exit(int(os.environ.get("LIST_STATUS", "0")))\n'
        'if os.environ.get("CARGO_SELF_SIGNAL"):\n'
        ' os.kill(os.getpid(), int(os.environ["CARGO_SELF_SIGNAL"]))\n'
        'sys.exit(int(os.environ.get("CARGO_STATUS", "0")))\n'
    )
    (binary / 'cargo').chmod(0o755)
    # Cargo normally runs this plugin with 'clippy' as argv[1].  Its separate
    # fake proves that a late alias change cannot redirect the actual action.
    (binary / 'cargo-clippy').write_text((binary / 'cargo').read_text())
    (binary / 'cargo-clippy').chmod(0o755)
    (binary / 'hope').write_text(
        f'#!{sys.executable}\n'
        'import os\n'
        'open(os.environ["HOPE_CALLED"], "w").write("UNEXPECTED")\n'
    )
    (binary / 'hope').chmod(0o755)
    env = dict(os.environ)
    env.update(PATH=f'{binary}{os.pathsep}{env.get("PATH", "")}', CALLS=str(log),
               HOPE_CALLED=str(tmp_path / 'hope-called'), TEST_MARKER='value with spaces',
               CARGO_TARGET_DIR=str(target), HOME=str(tmp_path / 'home'),
               CARGO_HOME=str(tmp_path / 'cargo-home'), HOPE_HOME_DIR=str(tmp_path / 'hope-home'))
    for name in ('CARGO_STATUS', 'LIST_STATUS', 'CLIPPY_ROW', 'CARGO_ALIAS_CLIPPY', 'CARGO_SELF_SIGNAL'):
        env.pop(name, None)

    def run(args, **updates):
        result = subprocess.run([sys.executable, str(WRAPPER), '-C', str(crate), *args],
                                cwd=tmp_path, env={**env, **updates}, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
        assert (target / 'keep').read_text() == 'real-target-is-not-a-scratch-directory'
        assert not Path(env['HOPE_CALLED']).exists()
        return result, calls

    return crate, target, run


@pytest.mark.parametrize('args', [
    ['build', '--locked', '--offline', '--features', 'one,two'],
    ['test', '--offline', '--locked', '--lib', 'my filter', '--', '--nocapture'],
    ['check', '--offline', '--all-targets'],
    ['clippy', '--offline', '--all-targets', '--', '-D', 'warnings'],
])
@pytest.mark.parametrize('status', [0, 37])
def test_routine_commands_are_local_and_preserve_arguments_cwd_environment_status(harness, args, status):
    crate, target, run = harness
    result, calls = run(args, CARGO_STATUS=str(status))
    assert result.returncode == status
    if args[0] == 'clippy':
        assert calls[0]['argv'] == ['--list', '--color=never']
        calls = calls[1:]
    assert calls == [{'executable': 'cargo-clippy' if args[0] == 'clippy' else 'cargo',
                      'argv': args, 'cwd': str(crate), 'target': str(target),
                      'marker': 'value with spaces'}]
    assert 'local' in result.stderr.lower()


@pytest.mark.parametrize('args', [
    ['clean'], ['clean', '--target-dir', '/do-not-touch'],
    ['wipe'], ['alias-for-clean'], ['+stable', 'clean'],
    ['--config', 'alias.clippy="clean"', 'clippy'],
    ['--after-build', 'release/bin', 'tests/oracle.sh', 'build', '--offline'],
    ['--after-build', 'release/bin', 'tests/oracle.sh', '--clean-source', 'build', '--offline'],
    ['build', '--after-build', 'release/bin', 'tests/oracle.sh'],
])
def test_legacy_unsafe_or_incompatible_invocations_refuse_before_any_cargo(harness, args):
    _, _, run = harness
    result, calls = run(args)
    assert result.returncode == 125
    assert calls == []
    assert 'no cargo build/test/check/clippy ran' in result.stderr.lower()
    assert 'remote_cargo.py' in result.stderr
    assert 'docs/RUST_BUILDS.md' in result.stderr
    if '--after-build' in args:
        assert '--after-build' in result.stderr


def test_legacy_clippy_alias_refuses_instead_of_dispatching_unknown_alias(harness):
    _, _, run = harness
    result, calls = run(['clippy', '--offline'], CLIPPY_ROW='    clippy   alias: wipe')
    assert result.returncode == 125
    assert [c['argv'] for c in calls] == [['--list', '--color=never']]
    assert 'alias' in result.stderr.lower()
    assert 'no cargo build/test/check/clippy ran' in result.stderr.lower()


@pytest.mark.parametrize('updates', [
    {'CLIPPY_ROW': ''}, {'CLIPPY_ROW': '    clippy   alias: clean'}, {'LIST_STATUS': '1'},
])
def test_legacy_clippy_refuses_if_plugin_identity_is_ambiguous(harness, updates):
    _, _, run = harness
    result, calls = run(['clippy', '--offline'], **updates)
    assert result.returncode == 125
    assert [c['argv'] for c in calls] == [['--list', '--color=never']]


def test_separator_preserves_cargo_test_arguments_that_look_like_wrapper_flags(harness):
    crate, target, run = harness
    args = ['test', '--offline', '--', '--after-build', 'value', '-C', 'name']
    result, calls = run(['--', *args])
    assert result.returncode == 0
    assert calls == [{'executable': 'cargo-clippy' if args[0] == 'clippy' else 'cargo',
                      'argv': args, 'cwd': str(crate), 'target': str(target),
                      'marker': 'value with spaces'}]


def test_legacy_directory_option_after_command_retains_original_parser_semantics(harness):
    crate, target, run = harness
    other = crate.parent / 'another crate'
    other.mkdir()
    result, calls = run(['test', '--offline', '-C', str(other), '--', '-C', 'test-value'])
    assert result.returncode == 0
    assert calls == [{'executable': 'cargo', 'argv': ['test', '--offline', '--', '-C', 'test-value'],
                      'cwd': str(other), 'target': str(target), 'marker': 'value with spaces'}]


def test_legacy_joined_directory_option_is_honored(harness):
    crate, target, run = harness
    other = crate.parent / 'another crate'
    other.mkdir()
    result, calls = run(['check', '-C=' + str(other), '--offline'])
    assert result.returncode == 0
    assert calls == [{'executable': 'cargo', 'argv': ['check', '--offline'], 'cwd': str(other),
                      'target': str(target), 'marker': 'value with spaces'}]


@pytest.mark.parametrize('verb', ['build', 'clippy'])
def test_local_command_signal_status_is_not_translated_to_a_normal_exit(harness, verb):
    import signal
    _, _, run = harness
    result, _ = run([verb, '--offline'], CARGO_SELF_SIGNAL=str(signal.SIGTERM))
    assert result.returncode == -signal.SIGTERM


def test_legacy_help_before_separator_never_starts_cargo(harness):
    _, _, run = harness
    result, calls = run(['test', '--help'])
    assert result.returncode == 0
    assert 'usage:' in result.stdout
    assert calls == []


def test_help_after_separator_goes_to_cargo(harness):
    crate, target, run = harness
    args = ['test', '--', '--help']
    result, calls = run(args)
    assert result.returncode == 0
    assert calls == [{'executable': 'cargo', 'argv': args, 'cwd': str(crate),
                      'target': str(target), 'marker': 'value with spaces'}]


def test_environment_clippy_alias_is_refused_even_when_cargo_list_omits_it(harness):
    _, _, run = harness
    # Real Cargo can execute CARGO_ALIAS_CLIPPY even though --list reports
    # the installed plugin instead.  Never silently replace that alias.
    result, calls = run(['clippy', '--offline'], CARGO_ALIAS_CLIPPY='wipe')
    assert result.returncode == 125
    assert not any(call['argv'][:1] == ['clippy'] for call in calls)
    assert 'alias' in result.stderr.lower()

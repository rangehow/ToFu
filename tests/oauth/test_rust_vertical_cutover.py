"""Vertical-cutover verification for standalone pure-Rust `packages/tofu-oauth`.

Proves:
  1. Single-path Rust execution across cutover `lib/oauth/` modules via the
     persistent `tofu-oauth-cli jsonl` daemon (reusing one process, zero Python
     fallback).
  2. Fail-closed `RuntimeError` when `tofu-oauth-cli` is unavailable.
  3. Direct CLI subcommands (`version`, `pkce`, `jwt-decode`, `auth-url`,
     `cloak`, `pricing`, `relay-html`, `redact`) and `jsonl` RPC framing.
  4. Zero `libpython` linkage in the compiled `tofu-oauth-cli` binary.
"""

from __future__ import annotations

import base64
import json
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

from lib.oauth import _rust_bridge

pytestmark = pytest.mark.unit


def _make_jwt(payload: dict) -> str:
    header = base64.urlsafe_b64encode(
        json.dumps({'alg': 'RS256', 'typ': 'JWT'}).encode()
    ).decode().rstrip('=')
    body = base64.urlsafe_b64encode(
        json.dumps(payload).encode()
    ).decode().rstrip('=')
    return f'{header}.{body}.sig'


def _run_cli(*args: str, stdin_text: str | None = None) -> subprocess.CompletedProcess[str]:
    binary = _rust_bridge.resolve_cli_bin()
    return subprocess.run(
        [binary, *args],
        input=stdin_text,
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )


def test_cli_subcommands_end_to_end():
    ver = json.loads(_run_cli('version').stdout)
    assert ver['crate'] == 'tofu-oauth'
    assert ver['engine'] == 'pure-rust'
    assert ver['libpython'] is False

    pkce = json.loads(_run_cli('pkce').stdout)
    assert len(pkce['code_verifier']) >= 43
    assert len(pkce['code_challenge']) == 43

    jwt = _make_jwt({
        'email': 'alice@example.com',
        'https://api.openai.com/auth': {
            'chatgpt_account_id': 'acct_123',
            'chatgpt_plan_type': 'plus',
        },
    })
    decoded = json.loads(
        _run_cli('jwt-decode', '--json', json.dumps({'token': jwt})).stdout
    )
    assert decoded['email'] == 'alice@example.com'

    auth = json.loads(
        _run_cli('auth-url', '--json', json.dumps({'provider': 'claude', 'use_loopback': True})).stdout
    )
    assert auth['provider'] == 'claude'
    assert auth['redirect_uri'] == 'http://localhost:54545/callback'
    assert 'code_challenge_method=S256' in auth['auth_url']

    cloaked = json.loads(
        _run_cli(
            'cloak',
            '--json',
            json.dumps({
                'body': {
                    'model': 'claude-sonnet-4-6',
                    'system': 'Hello operator',
                    'messages': [{'role': 'user', 'content': [{'type': 'text', 'text': 'hi'}]}],
                    'tools': [{'name': 'bash', 'description': 'run'}],
                    'temperature': 0.5,
                }
            }),
        ).stdout
    )
    assert cloaked['reverse'] == {'Bash': 'bash'}
    assert 'temperature' not in cloaked['body']
    assert cloaked['body']['system'][0]['text'].startswith('x-anthropic-billing-header: ')

    pricing = json.loads(
        _run_cli(
            'pricing',
            '--json',
            json.dumps({'provider': 'codex', 'rate': 7.2, 'selected_tier': 'Plus'}),
        ).stdout
    )
    assert pricing['status'] == 'known'
    assert pricing['selected']['name'] == 'Plus'
    assert pricing['selected']['amountUsd'] == 20.0

    relay = json.loads(
        _run_cli(
            'relay-html',
            '--json',
            json.dumps({
                'provider': 'codex',
                'request_path': '/auth/callback?code=c123&state=s456',
                'expected_state': 's456',
            }),
        ).stdout
    )
    assert relay['outcome'] == 'ok'
    assert 'var code = "c123";' in relay['html']

    redacted = json.loads(
        _run_cli(
            'redact',
            '--json',
            json.dumps({'text': f'Authorization: Bearer {jwt} sk-ant-oat01-secretvalue123456'}),
        ).stdout
    )
    assert 'alice@example.com' not in redacted
    assert 'secretvalue123456' not in redacted


def test_persistent_jsonl_daemon_reuses_single_process_and_holds_state():
    from lib.oauth import codex_turn_state, outbound, pkce

    _ = pkce.generate_pkce_codes()
    gen_before = _rust_bridge.daemon_generation()
    assert gen_before >= 1

    # Multiple operations across modules reuse the same persistent daemon.
    pair = pkce.generate_pkce_codes()
    assert len(pair['code_challenge']) == 43
    assert outbound.claude_oauth_url('https://api.anthropic.com/v1/messages').endswith('?beta=true')

    codex_turn_state.release_turn_state('cutover-task-1')
    codex_turn_state.observe_turn_state('cutover-task-1', 'ts_token_alpha')
    assert codex_turn_state.turn_state('cutover-task-1') == 'ts_token_alpha'
    codex_turn_state.release_turn_state('cutover-task-1')
    assert codex_turn_state.turn_state('cutover-task-1') == ''

    outbound._session_ids.clear()
    sid1 = outbound._session_id_for_token('tok-demo-1')
    sid2 = outbound._session_id_for_token('tok-demo-1')
    assert sid1 == sid2
    assert len(outbound._session_ids) == 1
    outbound._session_ids.clear()
    assert len(outbound._session_ids) == 0

    assert _rust_bridge.daemon_generation() == gen_before


def test_jsonl_subcommand_direct_protocol():
    requests = '\n'.join([
        json.dumps({'id': 1, 'op': 'version', 'payload': {}}),
        json.dumps({'id': 2, 'op': 'account_fingerprint', 'payload': {'account_id': 'acct_42'}}),
        json.dumps({'id': 3, 'op': 'validate_codex_destination',
                    'payload': {'endpoint': 'https://chatgpt.com/backend-api/codex/responses'}}),
        json.dumps({'id': 4, 'op': 'unknown_op_xyz', 'payload': {}}),
    ]) + '\n'
    proc = _run_cli('jsonl', stdin_text=requests)
    lines = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    assert len(lines) == 4
    assert lines[0]['ok'] is True and lines[0]['id'] == 1
    assert lines[1]['ok'] is True and len(lines[1]['result']) == 64
    assert lines[2]['ok'] is True and lines[2]['result'] is True
    assert lines[3]['ok'] is False and lines[3]['id'] == 4 and lines[3]['error_type'] == 'ValueError'


def test_fail_closed_when_explicit_binary_is_missing():
    from lib.oauth import codex, outbound, pkce, subscriptions

    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-oauth-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            pkce.generate_pkce_codes()
        with pytest.raises(RuntimeError, match='not executable'):
            outbound.claude_oauth_url('https://api.anthropic.com/v1/messages')
        with pytest.raises(RuntimeError, match='not executable'):
            codex.account_fingerprint('acct_1')
        with pytest.raises(RuntimeError, match='not executable'):
            subscriptions.canonical_subscription_id('kimi_code')
    finally:
        _rust_bridge.set_cli_bin(None)

    # Confirm recovery after clearing override.
    assert len(pkce.generate_pkce_codes()['code_challenge']) == 43


def test_fail_closed_when_all_discovery_paths_disabled(monkeypatch):
    from lib.oauth import account_usage, pkce

    _rust_bridge.set_cli_bin(None)
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_auto_build_cli', lambda: '')
    monkeypatch.setattr(_rust_bridge, '_is_exec', lambda _p: False)
    monkeypatch.setattr(shutil, 'which', lambda *_a, **_kw: None)
    with _rust_bridge._lock:
        _rust_bridge._close_daemon_locked()

    with pytest.raises(RuntimeError, match='tofu-oauth-cli binary not found'):
        pkce.generate_pkce_codes()
    with pytest.raises(RuntimeError, match='tofu-oauth-cli binary not found'):
        account_usage.summarize_request_records([], account_ids=[], provider='codex')


def test_cutover_modules_route_exclusively_through_rust_bridge(monkeypatch):
    from lib.oauth import (
        account_dispatch,
        account_usage,
        antigravity,
        claude,
        codex,
        codex_catalog,
        codex_shared_login,
        codex_usage,
        codex_version,
        kimi,
        outbound,
        pkce,
        plan_accounts,
        subscriptions,
    )

    seen_ops: list[str] = []
    real_call = _rust_bridge.call

    def spy_call(op: str, payload=None, *, sanitize: bool = False):
        seen_ops.append(op)
        return real_call(op, payload, sanitize=sanitize)

    for mod in (
        pkce, outbound, claude, codex, kimi, subscriptions, plan_accounts,
        account_usage, codex_usage, codex_catalog, codex_version,
        account_dispatch, codex_shared_login, antigravity,
    ):
        for attr in ('call_rust', '_rust_call', 'call'):
            if hasattr(mod, attr) and getattr(mod, attr) is real_call:
                monkeypatch.setattr(mod, attr, spy_call)

    pkce.generate_pkce_codes()
    outbound._merge_betas('x-custom', has_tools=True)
    claude._explain_exchange_failure(403, '{"error":"blocked"}', 'claude')
    codex.account_fingerprint('acct-1')
    kimi._positive_seconds('120')
    subscriptions.canonical_subscription_id('kimi_code')
    plan_accounts.account_id_for_credential('glm', 'cred_1')
    account_usage.summarize_request_records([], account_ids=[], provider='codex')
    codex_usage._parse_iso_timestamp('2030-02-01T00:00:00Z')
    codex_catalog._next_refresh_interval(180.0, {'ok': True})
    codex_version._parse('0.146.0')
    account_dispatch.require_codex_destination('https://chatgpt.com/backend-api/codex/responses')
    codex_shared_login._snapshot(None)
    antigravity._normalize_models([{'id': 'gemini-3', 'name': 'Gemini 3'}])

    expected_ops = {
        'generate_pkce_codes',
        'merge_betas',
        'explain_exchange_failure',
        'account_fingerprint',
        'kimi_positive_seconds',
        'canonical_subscription_id',
        'account_id_for_credential',
        'summarize_request_records',
        'parse_iso_timestamp',
        'next_refresh_interval',
        'parse_semver_tuple',
        'validate_codex_destination',
        'validate_desktop_snapshot',
        'antigravity_normalize_models',
    }
    assert expected_ops <= set(seen_ops)


@pytest.mark.skipif(not sys.platform.startswith('linux') or not shutil.which('ldd'),
                    reason='ldd check is Linux-specific')
def test_cli_binary_has_zero_libpython_linkage():
    binary = Path(_rust_bridge.resolve_cli_bin())
    out = subprocess.run(['ldd', str(binary)], capture_output=True, text=True, check=False)
    combined = (out.stdout or '') + (out.stderr or '')
    assert 'python' not in combined.lower(), f'unexpected libpython linkage: {combined}'

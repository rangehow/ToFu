"""Tests for verified Antigravity external-runtime catalog and Rust bridge execution."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import threading

import pytest

from lib.conv_config import resolve_conv_config, resolve_conv_settings
from lib.identity import PERSONAL_USER_ID, PrincipalContext
from lib.model_routing.repository import InMemoryModelRoutingRepository, OwnerBoundary
from lib.oauth.accounts import SubscriptionAccounts
from lib.oauth.antigravity import (
    clear_cached_antigravity_models,
    load_cached_antigravity_models,
    save_cached_antigravity_models,
    verified_antigravity_runtime_catalog,
)
from lib.tasks_pkg.external_runtime_bridge import (
    ExternalRuntimeError,
    close_all_external_runtime_sessions,
    extract_turn_prompt_and_handoff,
    resolve_agent_runtime_binary,
    run_external_runtime_turn,
    validate_external_runtime_task,
)
from lib.tasks_pkg.orchestrator._round_state import RoundState

pytestmark = pytest.mark.unit


def _personal_principal() -> PrincipalContext:
    return PrincipalContext(
        kind='user',
        subject_id=f'user:{PERSONAL_USER_ID}',
        owner_user_id=PERSONAL_USER_ID,
        tenant_id=None,
        scopes=frozenset({'admin', 'chat', 'providers'}),
    )


def _bind_verified_antigravity(repo: InMemoryModelRoutingRepository) -> None:
    service = SubscriptionAccounts(repo)
    boundary = OwnerBoundary.create(PERSONAL_USER_ID, None)
    service.bind_local_cli(
        boundary,
        'antigravity',
        verified_subject='antigravity-cli:test-host:1000',
        verified_at=1_800_000_000,
    )


def test_antigravity_catalog_cache_and_projection(monkeypatch, tmp_path):
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: tmp_path)
    monkeypatch.setattr('lib.oauth.antigravity.antigravity_owner_supported', lambda _p: True)

    principal = _personal_principal()
    repo = InMemoryModelRoutingRepository()

    # Unverified owner sees nothing.
    assert verified_antigravity_runtime_catalog(principal, repository=repo) is None

    # Verified owner with empty cache gets refreshing=True (no sync CLI spawn).
    _bind_verified_antigravity(repo)
    catalog = verified_antigravity_runtime_catalog(principal, repository=repo)
    assert catalog is not None
    assert catalog['connected'] is True
    assert catalog['refreshing'] is True
    assert catalog['models'] == []

    # Saving verified models populates cache cleanly and flips refreshing=False.
    saved = save_cached_antigravity_models(PERSONAL_USER_ID, [
        {'id': 'gemini-4-neon-high', 'name': 'Gemini 4 Neon (High)'},
        {'id': 'claude-opus-5-5-high', 'name': 'Claude Opus 5.5 (High)'},
        {'id': 'gemini-4-neon-high', 'name': 'Duplicate ignored'},
    ])
    assert len(saved) == 2
    assert load_cached_antigravity_models(PERSONAL_USER_ID) == saved

    catalog = verified_antigravity_runtime_catalog(principal, repository=repo)
    assert catalog is not None
    assert catalog['refreshing'] is False
    assert catalog['models'] == saved

    clear_cached_antigravity_models(PERSONAL_USER_ID)
    assert load_cached_antigravity_models(PERSONAL_USER_ID) == []


def test_conv_config_normalizes_external_runtime_and_keeps_route_exclusive():
    resolved = resolve_conv_config(
        conv_settings={
            'model': 'gemini-4-neon-high',
            'modelRef': {'creator_id': 'google', 'model_id': 'gemini-4-neon-high'},
            'preferredProviderId': 'prov_1',
            'externalRuntime': {'runtime': 'acp', 'subscription': 'antigravity'},
        },
        overrides={},
        is_active=False,
    )
    assert resolved['externalRuntime'] == {'runtime': 'acp', 'subscription': 'antigravity'}
    assert resolved['modelRef'] is None
    assert resolved['preferredProviderId'] == ''
    assert resolved['routing'] == {}

    # Unknown runtimes fail closed to None.
    invalid = resolve_conv_settings(
        {'model': 'x', 'externalRuntime': {'runtime': 'shell', 'subscription': 'bad'}},
        {},
    )
    assert invalid['externalRuntime'] is None


def test_external_runtime_admission_refuses_non_interactive_and_unverified(monkeypatch):
    monkeypatch.setattr('lib.oauth.antigravity.antigravity_owner_supported', lambda _p: True)
    principal = _personal_principal()
    repo = InMemoryModelRoutingRepository()

    base_cfg = {
        'model': 'claude-opus-5-5-high',
        'externalRuntime': {'runtime': 'acp', 'subscription': 'antigravity'},
    }
    with pytest.raises(ExternalRuntimeError) as exc_unverified:
        validate_external_runtime_task(base_cfg, principal=principal, model_routing_repository=repo)
    assert exc_unverified.value.kind == 'external_runtime_not_connected'

    _bind_verified_antigravity(repo)
    validated = validate_external_runtime_task(
        base_cfg, principal=principal, model_routing_repository=repo,
    )
    assert validated == {
        'runtime': 'acp',
        'subscription': 'antigravity',
        'model': 'claude-opus-5-5-high',
    }

    for extra in (
        {'autopilot': True},
        {'flowId': 'flow-1'},
        {'_coordinatorSource': 'router'},
        {'_projectDispatchAdmission': {'job': '1'}},
    ):
        with pytest.raises(ExternalRuntimeError) as exc:
            validate_external_runtime_task(
                {**base_cfg, **extra},
                principal=principal,
                model_routing_repository=repo,
            )
        assert exc.value.kind == 'external_runtime_interactive_only'

    with pytest.raises(ExternalRuntimeError) as exc_child:
        validate_external_runtime_task(
            base_cfg, principal=principal, model_routing_repository=repo, is_child=True,
        )
    assert exc_child.value.kind == 'external_runtime_interactive_only'


def test_extract_turn_prompt_and_handoff():
    prompt, handoff = extract_turn_prompt_and_handoff([
        {'role': 'user', 'content': 'first question', '_msgId': 'u1'},
        {'role': 'assistant', 'content': 'first answer', '_msgId': 'a1'},
        {'role': 'user', 'content': [{'type': 'text', 'text': 'follow up'}], '_msgId': 'u2'},
    ])
    assert prompt == 'follow up'
    assert handoff is not None
    joined = '\n'.join(handoff['completed'])
    assert 'first question' in joined
    assert 'first answer' in joined
    assert handoff['covered_turn_ids'] == ['u1', 'a1']


def test_run_external_runtime_turn_end_to_end_via_rust_binary(monkeypatch, tmp_path):
    try:
        resolve_agent_runtime_binary()
    except ExternalRuntimeError:
        pytest.skip('tofu-agent-runtime binary not built')

    repo_root = Path(__file__).resolve().parents[2]
    fake_src = repo_root / 'packages' / 'tofu-agent-runtime' / 'tests' / 'fixtures' / 'fake_acp.py'
    fake_exe = tmp_path / 'fake_acp.py'
    shutil.copy2(fake_src, fake_exe)
    fake_exe.chmod(fake_exe.stat().st_mode | stat.S_IXUSR)

    workspace = tmp_path / 'workspace'
    workspace.mkdir()
    home = tmp_path / 'home'
    home.mkdir()
    trace = tmp_path / 'trace.jsonl'

    events: list[dict] = []
    monkeypatch.setattr(
        'lib.tasks_pkg.external_runtime_bridge.append_event',
        lambda _task, evt: events.append(evt),
    )
    monkeypatch.setattr(
        'lib.tasks_pkg.external_runtime_bridge.emit_phase',
        lambda _task, phase, **kw: events.append({'type': 'phase', 'phase': phase, **kw}),
    )

    def _make_task(conv_id: str, model: str) -> dict:
        return {
            'id': 'task-ext-1',
            'convId': conv_id,
            '_userId': PERSONAL_USER_ID,
            'model': model,
            'content': '',
            'thinking': '',
            'aborted': False,
            'content_lock': threading.Lock(),
            '_externalRuntime': {
                'runtime': 'acp',
                'subscription': 'antigravity',
                'model': model,
            },
        }

    try:
        # Turn 1: opens session with prior-turn handoff and selects requested model.
        task1 = _make_task('conv-acp-e2e', 'claude-opus-5-5-high')
        rs1 = RoundState(model='claude-opus-5-5-high', preset='claude-opus-5-5-high', thinking_enabled=True)
        run_external_runtime_turn(
            task=task1,
            rs=rs1,
            messages=[
                {'role': 'user', 'content': 'earlier context', '_msgId': 'm1'},
                {'role': 'assistant', 'content': 'earlier reply', '_msgId': 'm2'},
                {'role': 'user', 'content': 'new prompt 1', '_msgId': 'm3'},
            ],
            cfg={'systemPrompt': 'be concise'},
            model='claude-opus-5-5-high',
            project_path=str(workspace),
            project_enabled=True,
            tid='ext1',
            executable=str(fake_exe),
            binding_options={
                'home': str(home),
                'env': {'FAKE_ACP_TRACE': str(trace)},
            },
        )
        assert task1['content'] == 'fake reply'
        assert task1['thinking'] == 'plan step'
        assert rs1.last_finish_reason == 'stop'
        assert rs1.assistant_msg == {
            'role': 'assistant',
            'content': 'fake reply',
            'reasoning_content': 'plan step',
        }
        assert any(e.get('type') == 'delta' and e.get('content') == 'fake ' for e in events)
        assert any(e.get('type') == 'delta' and e.get('thinking') == 'plan step' for e in events)

        # Turn 2 on same conversation reuses the warm Rust session (no second session/new
        # and no replayed handoff).
        task2 = _make_task('conv-acp-e2e', 'claude-opus-5-5-high')
        rs2 = RoundState(model='claude-opus-5-5-high', preset='claude-opus-5-5-high', thinking_enabled=True)
        run_external_runtime_turn(
            task=task2,
            rs=rs2,
            messages=[
                {'role': 'user', 'content': 'earlier context', '_msgId': 'm1'},
                {'role': 'assistant', 'content': 'earlier reply', '_msgId': 'm2'},
                {'role': 'user', 'content': 'new prompt 1', '_msgId': 'm3'},
                {'role': 'assistant', 'content': 'fake reply', '_msgId': 'm4'},
                {'role': 'user', 'content': 'turn 2 prompt', '_msgId': 'm5'},
            ],
            cfg={'systemPrompt': 'be concise'},
            model='claude-opus-5-5-high',
            project_path=str(workspace),
            project_enabled=True,
            tid='ext2',
            executable=str(fake_exe),
            binding_options={
                'home': str(home),
                'env': {'FAKE_ACP_TRACE': str(trace)},
            },
        )
        assert task2['content'] == 'fake reply'
        assert rs2.last_finish_reason == 'stop'
    finally:
        close_all_external_runtime_sessions()

    rows = [json.loads(line) for line in trace.read_text(encoding='utf-8').splitlines() if line.strip()]
    set_models = [row for row in rows if row.get('method') == 'session/set_model']
    assert len(set_models) == 1
    assert set_models[0]['params']['modelId'] == 'claude-opus-5-5-high'

    prompts = [row for row in rows if row.get('method') == 'session/prompt']
    assert len(prompts) == 2
    first_prompt_text = prompts[0]['params']['prompt'][0]['text']
    second_prompt_text = prompts[1]['params']['prompt'][0]['text']
    assert 'earlier context' in first_prompt_text
    assert 'new prompt 1' in first_prompt_text
    assert second_prompt_text == 'turn 2 prompt'

"""Vertical cutover verification for `tofu-turn-lifecycle` and `lib/conversations/`."""
from __future__ import annotations

import importlib
import json
from pathlib import Path
import subprocess

import pytest

from lib import turn_lifecycle
from lib.conversations import _rust_bridge as rb

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]


def test_turn_lifecycle_has_zero_python_fallbacks_or_dual_native_dispatch():
    python_fallbacks = [name for name in dir(turn_lifecycle) if name.startswith('_python_')]
    assert python_fallbacks == [], f'unexpected _python_* fallbacks: {python_fallbacks}'
    source = (ROOT / 'lib' / 'turn_lifecycle.py').read_text(encoding='utf-8')
    assert 'def _python_' not in source
    assert 'if _native is not None' not in source
    assert 'if (_native is not None' not in source


def test_cli_single_shot_ping_and_jsonl_daemon_roundtrip():
    binary = rb.resolve_cli_bin()
    proc = subprocess.run(
        [binary, 'ping'],
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(proc.stdout)
    assert info['service'] == 'tofu-turn-lifecycle-cli'
    assert 'projection' in info['operations']
    assert 'conversations_ext' in info['operations']

    daemon_info = rb.call('ping', {})
    assert daemon_info['service'] == 'tofu-turn-lifecycle-cli'
    assert rb.invoke('text', 'collapse_ws', text='  hello\n\tworld  ') == 'hello world'


def test_rust_bridge_fails_closed_when_binary_missing():
    try:
        rb.set_cli_bin('/nonexistent/tofu-turn-lifecycle-cli-missing')
        with pytest.raises(RuntimeError, match='tofu-turn-lifecycle-cli'):
            rb.invoke('text', 'collapse_ws', text='hello')
    finally:
        rb.set_cli_bin(None)
    assert rb.invoke('text', 'collapse_ws', text='  ok  ') == 'ok'


@pytest.mark.parametrize('mod_name', [
    'lib.conversations.attachment_secrets',
    'lib.conversations.catalog',
    'lib.conversations.compaction_policy',
    'lib.conversations.coordinator_board_rebase',
    'lib.conversations.coordinator_commitments',
    'lib.conversations.coordinator_continuation',
    'lib.conversations.coordinator_conversations',
    'lib.conversations.coordinator_parallel_evidence',
    'lib.conversations.coordinator_progress',
    'lib.conversations.coordinator_progress_evidence',
    'lib.conversations.coordinator_report_links',
    'lib.conversations.coordinator_reports',
    'lib.conversations.coordinator_task_history',
    'lib.conversations.coordinator_tools',
    'lib.conversations.coordinator_work_evidence',
    'lib.conversations.coordinator_workers',
    'lib.conversations.diagnostic',
    'lib.conversations.folders',
    'lib.conversations.lead_deliverables',
    'lib.conversations.project_brain',
    'lib.conversations.project_brain_startup',
    'lib.conversations.project_coordination',
    'lib.conversations.project_identity',
    'lib.conversations.project_messages',
    'lib.conversations.repository',
    'lib.conversations.restart_resume',
    'lib.conversations.review_loops',
    'lib.conversations.search',
    'lib.conversations.search_index',
    'lib.conversations.session_control',
    'lib.conversations.session_model',
    'lib.conversations.settings_store',
    'lib.conversations.title_gen',
])
def test_conversations_modules_route_through_rust_bridge(mod_name: str):
    mod = importlib.import_module(mod_name)
    assert getattr(mod, '_rb', None) is rb


def test_batch_f_rust_domain_operations():
    closure = rb.invoke('projection', 'format_later_turn_closure', rows=[
        {'turnId': 't2', 'laneId': 'main', 'ordinal': 2, 'actor': 'assistant',
         'kind': 'reply', 'status': 'completed', 'createdAt': 200, 'projection': {'content': 'second'}},
        {'turnId': 't1', 'laneId': 'main', 'ordinal': 1, 'actor': 'human',
         'kind': 'input', 'status': 'completed', 'createdAt': 100, 'projection': {'content': 'first'}},
    ])
    assert closure['count'] == 2
    assert closure['turnIds'] == ['t1', 't2']
    assert closure['turns'][0]['preview'] == 'first'

    fb = rb.invoke(
        'projection', 'settlement_fallback_error',
        cause='provider_stream_error', finish='', is_dispatch_authority_abort=False,
        dispatch_stop_detail='', raw_event_detail='stream drop', raw_event_content='', model='m1',
    )
    assert fb == {'kind': 'premature_close', 'detail': 'stream drop', 'model': 'm1'}

    settlement = rb.invoke(
        'projection', 'build_settlement_payload',
        status='interrupted', outcome='interrupted', cause='server_shutdown',
        evidence='shutdown_quiesce', stream_state=None, finish_reason=None, error=None,
        content_tail=False, has_thinking=False, is_pause_cause=True,
        replayable_rounds_len=0, blocked_position=None, blocked_reason=None,
        gap_round=None, kept_boundary=None, retained_positions=None,
        retry_chain=[], next_turn_id='', next_attempt_id='',
    )
    assert [opt['operation'] for opt in settlement['resumeOptions']] == ['continue', 'regenerate']

    summary = rb.invoke(
        'conversations_ext', 'finalize_worker_wait_summary',
        rows=[
            {'assignment_id': 'a1', 'status': 'running'},
            {'assignment_id': 'a2', 'status': 'completed'},
        ],
        fresh_ids=['a2'], named_ids=['a1', 'a2'], outcome='progress', is_loop=False,
    )
    assert summary['running'] == ['a1']
    assert summary['status'] == 'progress'

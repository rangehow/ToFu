"""End-to-end tests of Rust ``tofu-sql-authority`` native checkpoint C ABI v3.

Exercises the compiled Rust SQL authority subprocess (selected automatically by
``StorageSupervisor`` when ``tofu-sql-authority`` is built or on ``PATH``, or
pinned via ``TOFU_TEST_SQL_AUTHORITY_BIN``) against a real compiled
``libtofu_runtime.so`` (``TOFU_CHECKPOINT_SQL_TEST_LIBRARY`` /
``TOFU_CHECKPOINT_SQL_TEST_SHA256``):
- strict config admission & sticky bad-pin refusal
- lazy C ABI v3 open/control/close lifecycle & owner isolation
- accepted-attempt ``handoff`` (``tofu_checkpoint_storage_validate_handoff``)
- whole Goal ``goal_claim`` + ``goal_handoff`` with all 13 nested SQLite IO
  callbacks (``tofu_checkpoint_storage_goal_transaction``)
- Rust-produced logical outbox capture replayed through Python passive replay.
"""
from __future__ import annotations

from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import time
import uuid

import pytest

from lib.storage import StorageSupervisor
from lib.storage.errors import StorageError
from lib.storage.supervisor import _resolve_sql_authority_binary
from lib.storage_authority_sql.generated_checkpoint_storage_contract import SPEC
from lib.task_replay.task_result_checkpoint_contract import TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
from tests.storage_authority_sql.test_native_checkpoint_rpc import ApplicationPort
from tests.storage_authority_sql.test_native_checkpoint_storage import acquire, binding, call, snapshot
from tests.support.native_sql_goal import EVIDENCE, fixture, goal_call

pytestmark = [pytest.mark.api, pytest.mark.serial]


def _rust_binary_override() -> tuple[str, ...] | None:
    explicit = os.environ.get('TOFU_TEST_SQL_AUTHORITY_BIN', '').strip()
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file() or not os.access(path, os.X_OK):
            pytest.fail(f'TOFU_TEST_SQL_AUTHORITY_BIN={explicit} is not executable')
        return (str(path), 'serve')
    if _resolve_sql_authority_binary() is None:
        pytest.skip('tofu-sql-authority binary not on PATH or release dir')
    return None


def _checkpoint_env(
    *,
    sha256_override: str | None = None,
    tenant_id: int = 3,
    owner_user_id: int = 7,
    document_bytes: int = EVIDENCE,
    identity_bytes: int = 1024,
) -> str:
    path = os.environ.get('TOFU_CHECKPOINT_SQL_TEST_LIBRARY', '').strip()
    digest = os.environ.get('TOFU_CHECKPOINT_SQL_TEST_SHA256', '').strip()
    if not path or not digest:
        pytest.skip('TOFU_CHECKPOINT_SQL_TEST_LIBRARY / TOFU_CHECKPOINT_SQL_TEST_SHA256 required')
    image = Path(path).resolve()
    assert hashlib.sha256(image.read_bytes()).hexdigest() == digest
    return json.dumps({
        'format': SPEC['application']['configuration_format'],
        'library_path': str(image),
        'sha256': sha256_override or digest,
        'binary_bytes': image.stat().st_size,
        'tenant_id': tenant_id,
        'owner_user_id': owner_user_id,
        'document_bytes': document_bytes,
        'identity_bytes': identity_bytes,
    })


@contextmanager
def _running_rust_authority(
    root: Path,
    monkeypatch,
    *,
    native_checkpoint_json: str | None = None,
    extra_env: dict[str, str] | None = None,
):
    override = _rust_binary_override()
    monkeypatch.setenv('TOFU_STORAGE_FASTPATH', 'off')
    monkeypatch.setenv('TOFU_STORAGE_SQLITE_READ_POOL', '1')
    monkeypatch.delenv('TOFU_STORAGE_CONNECTION_FILE', raising=False)
    if native_checkpoint_json is None:
        monkeypatch.delenv(SPEC['application']['environment'], raising=False)
    else:
        monkeypatch.setenv(SPEC['application']['environment'], native_checkpoint_json)
    if extra_env:
        for key, value in extra_env.items():
            monkeypatch.setenv(key, value)
    supervisor = StorageSupervisor(
        project_root=root,
        backend='sqlite',
        connection_file='',
        sqlite_fastpath_mode='off',
        sql_authority_command=override,
    )
    client = supervisor.start()
    try:
        health = client.health()
        assert health['backend'] == 'sqlite'
        assert health['authority_implementation'] == 'rust'
        yield supervisor, client, ApplicationPort(client)
    finally:
        supervisor.stop()


def _sqlite_checkpoint_rows(root: Path) -> list[tuple[str, str, int, bytes]]:
    headers = SPEC['namespaces']['headers']
    snapshots = SPEC['namespaces']['snapshots']
    conn = sqlite3.connect(root / 'data' / 'tofu.db')
    try:
        return conn.execute(
            'SELECT namespace, record_key, version, value_json FROM storage_records '
            'WHERE namespace IN (?, ?) ORDER BY namespace, record_key',
            (headers, snapshots),
        ).fetchall()
    finally:
        conn.close()


def test_rust_authority_native_checkpoint_journal_lifecycle_and_owner_bounds(tmp_path, monkeypatch):
    cfg = _checkpoint_env()
    with _running_rust_authority(tmp_path, monkeypatch, native_checkpoint_json=cfg) as (_, client, port):
        with pytest.raises(StorageError) as forbidden:
            client.native_checkpoint_available(user_id=8)
        assert forbidden.value.code == 'database_forbidden'

        assert client.native_checkpoint_available(user_id=7) is True
        assert call(port, 'invoice', invoice={'owner_user_id': 7, 'task_id': 'task', 'header_bytes': 4096})['state'] is None

        cap = acquire(port)
        assert call(port, 'load', cap)['state'] is None
        assert call(port, 'begin', cap, round=0)['accepted']
        state = snapshot()
        assert call(port, 'complete', cap, state=state)['accepted']
        assert call(port, 'finish', cap, status='aborted', suspended=True)['accepted']
        assert call(port, 'release', cap)['accepted']
        assert call(port, 'forget', cap)['accepted']

        resumed = acquire(port, token='resumed')
        assert call(port, 'load', resumed)['state'] == state
        assert call(port, 'begin', resumed, round=1)['accepted']
        assert call(port, 'seal', resumed)['accepted']
        assert call(port, 'invoice', invoice={'owner_user_id': 7, 'task_id': 'task', 'header_bytes': 4096})['state'] == {
            'phase': 'terminal',
            'wallet_settlement': None,
        }
        assert len(_sqlite_checkpoint_rows(tmp_path)) == 2


def test_rust_authority_native_checkpoint_accepted_handoff(tmp_path, monkeypatch):
    cfg = _checkpoint_env()
    with _running_rust_authority(tmp_path, monkeypatch, native_checkpoint_json=cfg) as (_, client, port):
        assert client.native_checkpoint_available(user_id=7) is True

        # Seed source checkpoint through Rust authority.
        cap = acquire(port)
        assert call(port, 'load', cap)['state'] is None
        assert call(port, 'begin', cap, round=0)['accepted']
        assert call(port, 'complete', cap, state=snapshot())['accepted']
        assert call(port, 'release', cap)['accepted']

        # Build accepted Turn/Attempt lineage through Rust RPC.
        def run(operation, payload, *, query=False):
            full = {**payload, 'user_id': 7}
            return client.query(operation, full) if query else client.command(operation, full, str(uuid.uuid4()))

        pair = run('turn.create_pair', {
            'conversation_id': 'conversation',
            'command_id': 'create',
            'input_projection': {'content': 'question'},
            'config': {},
            'conversation_defaults': {'allowCreate': True, 'title': 'Handoff', 'settings': {}},
        })
        source_attempt = pair['attempt']['attemptId']
        turn_id = pair['turn']['turnId']

        def bind(attempt_id, task_id):
            assert run('turn.attempt.claim', {'attempt_id': attempt_id, 'dispatch_owner_id': 'test'})
            run('turn.attempt.bind', {'attempt_id': attempt_id, 'task_id': task_id, 'dispatch_owner_id': 'test'})
            assert run('turn.attempt.start', {'attempt_id': attempt_id, 'task_id': task_id})['status'] == 'running'

        bind(source_attempt, 'task')
        run('turn.event.record', {
            'attempt_id': source_attempt,
            'task_id': 'task',
            'terminal': True,
            'status': 'interrupted',
            'slim': False,
            'content': '',
            'thinking': 'checkpoint',
            'projection': {'content': '', 'thinking': 'checkpoint', 'toolRounds': [], 'segments': []},
            'settlement': {
                'outcome': 'interrupted',
                'cause': 'user_abort',
                'resumeOptions': [{'operation': 'continue', 'anchor': {'type': 'replay_only', 'contentChars': 0}}],
            },
            'error': {},
            'event_type': 'aborted',
            'event_payload': {},
            'now': 1000,
        })
        current = run('turn.get', {'conversation_id': 'conversation', 'turn_id': turn_id}, query=True)
        target = run('turn.attempt.create', {
            'conversation_id': 'conversation',
            'turn_id': turn_id,
            'command_id': 'continue',
            'operation': 'continue',
            'expected_projection_revision': current['projectionRevision'],
            'config': {'_resumeSource': {'taskId': 'forged'}},
        })
        target_attempt = target['attempt']['attemptId']
        bind(target_attempt, 'target')

        lineage = {
            'conversation_id': 'conversation',
            'turn_id': turn_id,
            'source_attempt_id': source_attempt,
            'target_attempt_id': target_attempt,
            'source_task_id': 'task',
            'reserved_micro': 0,
        }
        result = call(port, 'handoff', parameters=binding(task='target', token='new'), resume=lineage)
        assert result['accepted'], result
        assert call(port, 'load', result['capability_id'])['state'] == snapshot(task='target')
        assert call(port, 'invoice', invoice={'owner_user_id': 7, 'task_id': 'task', 'header_bytes': 4096})['state'] == {
            'phase': 'terminal',
            'wallet_settlement': None,
        }
        assert not call(port, 'handoff', parameters=binding(task='target', token='retry'), resume=lineage)['accepted']


@pytest.mark.parametrize('cost_only', [False, True])
def test_rust_authority_native_checkpoint_whole_goal_claim_and_handoff(tmp_path, monkeypatch, cost_only):
    cfg = _checkpoint_env()
    source = fixture('native_goal_actor_claim')
    if cost_only:
        source['invoice']['format'] = 'tofu.native-aggregate-cost/v1'
        for key in ('wallet_user_id', 'reserved_micro'):
            source['invoice'].pop(key)

    # Phase 1: seed Goal state and pending actor checkpoints in a first Rust
    # authority process, then stop it cleanly so its PID is dead/quiescent.
    with _running_rust_authority(tmp_path, monkeypatch, native_checkpoint_json=cfg) as (_, client, port):
        assert client.native_checkpoint_available(user_id=7) is True

        def cmd(op, **payload):
            return client.command(op, {'user_id': 7, **payload}, str(uuid.uuid4()))

        def qry(op, **payload):
            return client.query(op, {'user_id': 7, **payload})

        def apply_wallet(kind, amount, root, reference='reserve'):
            return cmd('billing.wallet.apply', user_id='wallet-7', kind=kind, amount_micro=amount,
                       ref_type=reference, ref_id=root, note='Goal fixture', ledger_id=f'{root}-{kind}', occurred_at=1000)

        def reserve(root, amount):
            if not cost_only:
                apply_wallet('reserve', -amount, root)
                apply_wallet('native_admission', 0, root)

        def bind(attempt_id, task_id):
            assert cmd('turn.attempt.claim', attempt_id=attempt_id, dispatch_owner_id='test')
            cmd('turn.attempt.bind', attempt_id=attempt_id, task_id=task_id, dispatch_owner_id='test')
            assert cmd('turn.attempt.start', attempt_id=attempt_id, task_id=task_id)['status'] == 'running'

        def start_goal(root):
            return cmd('goal.run.start', run_id='goal_' + root, conversation_id='conversation',
                       objective='Preserve work', tenant_id='3', definition={'nodes': []}, policy=source['goal_policy'])

        def cursor_of(root):
            return qry('orchestration.event.page', run_id='goal_' + root, tenant_id='3', cursor=0)['next_cursor']

        def append_ev(root, cursor, event):
            return cmd('orchestration.event.append', run_id='goal_' + root, tenant_id='3', sequence=cursor, event=event)

        def launch_ev(root, attempt):
            metadata = {
                'format': 'tofu.goal-execution-launch/v2',
                'run_id': 'goal_' + root,
                'task_id': root,
                'turn_id': attempt['turnId'],
                'attempt_id': attempt['attemptId'],
                'conversation_id': 'conversation',
                'owner_user_id': 7,
                'tenant_id': '3',
                'launch_id': 'launch' if root == 'source-root' else 'target-launch',
                'objective': 'Preserve work',
                'launch': {'model': 'alpha'},
            }
            if cost_only:
                metadata['fee_account'] = {'mode': 'cost'}
            return {'type': 'execution_journal_start', 'launch_metadata': metadata}

        for owner in range(2, 8):
            account = cmd('tenant.user.create', user_id=f'wallet-{owner}', email=f'{owner}@example.test',
                          password_hash='fixture', display_name='fixture', role='user', metadata={}, created_at=1000)
            assert account['owner_user_id'] == owner
        apply_wallet('topup', 200000, 'source-root', reference='payment')
        reserve('source-root', 100000)
        src_pair = cmd('turn.create_pair', conversation_id='conversation', command_id='source',
                       input_projection={'content': 'Preserve work'},
                       config={'_goalObjective': 'Preserve work', '_turnPrincipalTenantId': '3'},
                       conversation_defaults={'allowCreate': True, 'title': 'Atomic Goal', 'settings': {}})
        bind(src_pair['attempt']['attemptId'], 'source-root')
        start_goal('source-root')
        launch_seq = cursor_of('source-root')
        append_ev('source-root', launch_seq, launch_ev('source-root', src_pair['attempt']))
        cursor = launch_seq + 1
        actors = []
        for task in ('pending-a', 'pending-b', 'finished-c'):
            birth = cmd('invocation.register_child', conversation_id='conversation',
                        parent_task_id='source-root', child_task_id=task)
            binding_doc = {'format': 'tofu.flow.invocation-completion/v1', 'nonce': 'a' * 32,
                           'identity': birth, 'account_root_task_id': 'source-root'}
            admission = {'type': 'execution_effect_started', 'key': f'root:agent:{task}:0:0', 'kind': 'agent',
                         'input_hash': 'a' * 64, 'invocation_id': task, 'invocation_completion': binding_doc}
            append_ev('source-root', cursor, admission)
            record = qry('record.get', namespace='task_results', key=task)
            if task == 'finished-c':
                receipt = {'kind': 'agent', 'input_hash': 'a' * 64, 'invocation_id': task,
                           'invocation_completion': binding_doc, 'execution_account': source['cut']['snapshot'],
                           'result': {'output': 'Preserved completion'}}
                record['value']['flow_invocation_completion'] = {
                    'admission': admission, 'receipt': receipt, 'native_fees': source['completed_fees']}
                cmd('task_results.checkpoint', key=task, value=record['value'], expected_version=record['version'],
                    guard_contract=TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, require_parent=True)
                record = qry('record.get', namespace='task_results', key=task)
            actors.append({'event_sequence': cursor, 'registration_version': record['version'],
                           **({'checkpoint_version': 3} if task != 'finished-c' else {})})
            cursor += 1
        account_seq = cursor
        append_ev('source-root', cursor, {'type': 'execution_account_frontier', 'launch_id': 'launch', 'frontier': source['cut']})
        cursor += 1
        cmd('orchestration.run.update_status', run_id='goal_source-root', tenant_id='3', status='error',
            error={'kind': 'worker_lost', 'source': 'orchestration.startup_recovery'})
        cmd('turn.event.record', attempt_id=src_pair['attempt']['attemptId'], task_id='source-root', terminal=True,
            status='interrupted', slim=False, content='', thinking='checkpoint',
            projection={'content': '', 'thinking': 'checkpoint', 'toolRounds': [], 'segments': []},
            settlement={'outcome': 'interrupted', 'cause': 'server_restart', 'resumeOptions': []},
            error={}, event_type='aborted', event_payload={}, now=1000)
        tgt_pair = cmd('turn.create_pair', conversation_id='conversation',
                       command_id='goal-recovery-' + hashlib.sha256(b'goal_source-root').hexdigest(),
                       input_actor='virtual_user', input_kind='continuation', parent_turn_id=src_pair['turn']['turnId'],
                       input_projection={'content': 'Continue'},
                       config={'_goalObjective': 'Preserve work', '_turnPrincipalTenantId': '3',
                               '_goalRecoverySourceRunId': 'goal_source-root'})
        target_attempt = tgt_pair['attempt']
        bind(target_attempt['attemptId'], 'target-root')
        start_goal('target-root')

        # Persist the two pending actors' native checkpoints from this authority PID.
        for task, state in source['states'].items():
            cap = acquire(port, task=task)
            call(port, 'load', cap)
            assert call(port, 'begin', cap, round=0)['accepted']
            assert call(port, 'pending', cap, state=state)['accepted']

        claim_request = {
            'format': 'tofu.native-goal-actor-claim/v1',
            'tenant_id': '3',
            'source_run_id': 'goal_source-root',
            'target_attempt_id': target_attempt['attemptId'],
            'source_cursor': cursor,
            'launch_sequence': launch_seq,
            'account_sequence': account_seq,
            'actors': actors,
            'invoice': source['invoice'],
        }
        # While writer PID is alive, claim must refuse!
        assert not goal_call(port, 'goal_claim', {
            'owner_user_id': 7, 'header_bytes': 4096, 'snapshot_bytes': 262144,
            'evidence_bytes': EVIDENCE, 'request': claim_request,
        })['accepted']

    # Phase 2: fresh Rust authority process (previous writer PID is now dead).
    with _running_rust_authority(tmp_path, monkeypatch, native_checkpoint_json=cfg) as (_, client, port):
        assert client.native_checkpoint_available(user_id=7) is True
        claim_payload = {
            'owner_user_id': 7, 'header_bytes': 4096, 'snapshot_bytes': 262144,
            'evidence_bytes': EVIDENCE, 'request': claim_request,
        }
        claim = goal_call(port, 'goal_claim', claim_payload)
        assert claim['accepted'], claim
        assert goal_call(port, 'goal_claim', claim_payload) == claim

        wallet = client.query('billing.wallet.get', {'user_id': 'wallet-7'})
        assert wallet['balance_micro'] == (200000 if cost_only else 177221)

        # Prepare target actors & run goal_handoff atomically.
        target_fixture = fixture('native_goal_actor_handoff')
        tgt_launch = client.query('orchestration.event.page',
                                  {'user_id': 7, 'run_id': 'goal_target-root', 'tenant_id': '3', 'cursor': 0})['next_cursor']
        tgt_ev = {
            'type': 'execution_journal_start',
            'parent_run_id': 'goal_source-root',
            'launch_metadata': {
                'format': 'tofu.goal-execution-launch/v2',
                'run_id': 'goal_target-root',
                'task_id': 'target-root',
                'turn_id': target_attempt['turnId'],
                'attempt_id': target_attempt['attemptId'],
                'conversation_id': 'conversation',
                'owner_user_id': 7,
                'tenant_id': '3',
                'launch_id': 'target-launch',
                'objective': 'Preserve work',
                'launch': {'model': 'alpha'},
                **({'fee_account': {'mode': 'cost'}} if cost_only else {}),
            },
        }
        client.command('orchestration.event.append',
                       {'user_id': 7, 'run_id': 'goal_target-root', 'tenant_id': '3', 'sequence': tgt_launch, 'event': tgt_ev},
                       str(uuid.uuid4()))
        client.command('orchestration.event.append',
                       {'user_id': 7, 'run_id': 'goal_target-root', 'tenant_id': '3',
                        'sequence': tgt_launch + 1, 'event': {'type': 'execution_journal_ready'}},
                       str(uuid.uuid4()))
        tgt_actors = []
        for src_task, dst_task in (('pending-a', 'target-a'), ('pending-b', 'target-b')):
            client.command('invocation.register_child',
                           {'user_id': 7, 'conversation_id': 'conversation',
                            'parent_task_id': 'target-root', 'child_task_id': dst_task},
                           str(uuid.uuid4()))
            rec = client.query('record.get', {'user_id': 7, 'namespace': 'task_results', 'key': dst_task})
            tgt_actors.append({'source_task_id': src_task, 'target_task_id': dst_task, 'target_registration_version': rec['version']})
        tgt_account = tgt_launch + 2
        client.command('orchestration.event.append',
                       {'user_id': 7, 'run_id': 'goal_target-root', 'tenant_id': '3', 'sequence': tgt_account,
                        'event': {'type': 'execution_account_frontier', 'launch_id': 'target-launch',
                                  'frontier': target_fixture['before']}},
                       str(uuid.uuid4()))
        if not cost_only:
            client.command('billing.wallet.apply',
                           {'user_id': 'wallet-7', 'kind': 'reserve', 'amount_micro': -50000, 'ref_type': 'reserve',
                            'ref_id': 'target-root', 'note': 'Goal fixture', 'ledger_id': 'target-root-reserve', 'occurred_at': 1000},
                           str(uuid.uuid4()))
            client.command('billing.wallet.apply',
                           {'user_id': 'wallet-7', 'kind': 'native_admission', 'amount_micro': 0, 'ref_type': 'reserve',
                            'ref_id': 'target-root', 'note': 'Goal fixture', 'ledger_id': 'target-root-native_admission', 'occurred_at': 1000},
                           str(uuid.uuid4()))
        group = {
            'owner_user_id': 7,
            'header_bytes': 4096,
            'snapshot_bytes': 262144,
            'identity_bytes': 1024,
            'evidence_bytes': EVIDENCE,
            'source_root_task_id': 'source-root',
            'target_root_task_id': 'target-root',
            'authorization': {
                'format': 'tofu.native-goal-actor-handoff/v1',
                'claim_request': claim_request,
                'target_launch_sequence': tgt_launch,
                'target_account_sequence': tgt_account,
                'target_cursor': tgt_account + 1,
                'target_reserved_micro': 0 if cost_only else 50000,
                'actors': tgt_actors,
                'account_frontiers': target_fixture['frontiers'],
            },
            'actors': [
                {'source_task_id': src_task, 'task_id': dst_task, 'epoch': 'epoch', 'binding': 'binding',
                 'token': 'resume-' + dst_task}
                for src_task, dst_task in (('pending-a', 'target-a'), ('pending-b', 'target-b'))
            ],
        }
        resumed = goal_call(port, 'goal_handoff', group)
        assert resumed['accepted'], resumed
        assert goal_call(port, 'goal_handoff', group) == resumed
        assert len(resumed['state']['leases']) == 2
        for lease in resumed['state']['leases']:
            loaded = call(port, 'load', lease['capability_id'])
            assert loaded['accepted']
            assert loaded['state']['task_id'] == lease['task_id']
            assert loaded['state']['shared_model_account']['root_task_id'] == 'target-root'


def test_rust_authority_native_checkpoint_logical_outbox_replays_in_python(tmp_path, monkeypatch):
    from cryptography.fernet import Fernet
    from lib.secret_envelope import reset_secret_envelope_for_test
    from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend
    from lib.storage_authority_sql.logical_replay import BackendReplayTarget, replay_records
    from lib.storage_authority_sql.logical_shadow import LogicalCommitShadow
    from tests.storage_authority_sql.test_sqlite_read_pool import _config

    cfg = _checkpoint_env()
    source_root = tmp_path / 'source'
    sink_dir = tmp_path / 'logical-sink'
    fernet_key = Fernet.generate_key().decode()
    reset_secret_envelope_for_test()
    extra = {
        'TOFU_SECRET_ENCRYPTION_KEY': fernet_key,
        'TOFU_STORAGE_LOGICAL_SHADOW': 'required',
        'TOFU_STORAGE_LOGICAL_SHADOW_DIR': str(sink_dir),
        'TOFU_PROCESS_ROLE': 'all',
    }
    try:
        with _running_rust_authority(source_root, monkeypatch, native_checkpoint_json=cfg, extra_env=extra) as (_, client, port):
            assert client.native_checkpoint_available(user_id=7) is True
            cap = acquire(port)
            assert call(port, 'load', cap)['accepted']
            assert call(port, 'begin', cap, round=0)['accepted']
            assert call(port, 'complete', cap, state=snapshot())['accepted']
            assert call(port, 'begin', cap, round=1)['accepted']
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                status = client.health().get('logical_outbox', {})
                if status.get('published_sequence', 0) >= 4 and status.get('pending_records', 1) == 0:
                    break
                time.sleep(0.05)
            outbox_status = client.health()['logical_outbox']
            assert outbox_status['published_sequence'] == 4
            assert outbox_status['pending_records'] == 0
            stream_id = outbox_status['stream_id']

        with LogicalCommitShadow(sink_dir, stream_id=stream_id) as sink:
            records = sink.read_records()
        assert len(records) == 4
        for rec in records:
            assert rec['tenant_id'] == '3'
            assert rec['owner_user_id'] == 7
            assert rec['payload']['contract']['payload_codec'] == SPEC['logical_replay']['payload_codec']

        # Replay all 4 Rust-produced native-checkpoint records onto a fresh SQLite target via Python!
        target_root = tmp_path / 'target'
        target_root.mkdir()
        monkeypatch.setenv('TOFU_STORAGE_LOGICAL_SHADOW', 'off')
        target_backend = SQLiteBackend(_config(target_root))
        target_backend.start()
        try:
            replay = BackendReplayTarget(target_backend, target_name='native-rust-source', stream_id=stream_id)
            summary = replay_records(records, replay)
            assert summary.applied_records == 4
            fences = target_backend.query(
                'test.fences',
                lambda s: s.fetch_one('SELECT COUNT(*) AS c FROM storage_records WHERE namespace=?',
                                      (SPEC['namespaces']['replay_fences'],)),
                time.monotonic() + 10,
            )
            assert fences['c'] == 1
        finally:
            target_backend.close()
    finally:
        reset_secret_envelope_for_test()


def test_rust_authority_native_checkpoint_bad_pin_and_disabled(tmp_path, monkeypatch):
    bad_cfg = _checkpoint_env(sha256_override='0' * 64)
    with _running_rust_authority(tmp_path / 'bad', monkeypatch, native_checkpoint_json=bad_cfg) as (_, client, _):
        for _ in range(2):
            with pytest.raises(StorageError) as caught:
                client.native_checkpoint_available(user_id=7)
            assert caught.value.code == 'database_unavailable'

    with _running_rust_authority(tmp_path / 'off', monkeypatch, native_checkpoint_json=None) as (_, client, port):
        assert client.native_checkpoint_available(user_id=7) is False
        with pytest.raises(StorageError, match='lacks durable'):
            call(port, 'create', parameters=binding())

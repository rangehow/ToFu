"""Real SIGKILL/reopen Python test-oracle adapter for ``process_faults.py``.

Connects to a parent-owned, outliving storage authority specified by
``--storage-config FILE`` (never spawning its own authority). Drives the real
Python root agent loop, durable Turn/Attempt lifecycle, accepted successor
creation (``turn.attempt.create`` + ``dispatch_attempt_to_worker`` +
``StorageWorkerJobStore.claim_next`` + ``mark_task_started``), and
``read_accepted_resume_lineage`` across an actual OS SIGKILL boundary.

Kept separate from ``tests.rust_parity_engine.reference`` so the legacy
in-process reference continues to refuse ``process`` requests cleanly.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import sys
import time
import traceback
import uuid

from . import reference


def _canonical(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(',', ':'),
                      ensure_ascii=False)


def _resume_execution_digest(content: str, thinking: str = '') -> str:
    encoded = _canonical({'content': content, 'thinking': thinking}).encode('utf-8')
    return hashlib.sha256(encoded).hexdigest()


class _ExternalStorageRuntime:
    """Attach process storage lookups to a parent-owned outliving authority."""

    def __init__(self, config: dict):
        self._config = config
        backend = str(config.get('backend') or 'sqlite')
        host = str(config.get('host') or '127.0.0.1')
        port = int(config['port'])
        if backend == 'tofudb' or config.get('protocol') == 2:
            from lib.storage.v2_client import StorageV2Client
            token_hex = config.get('token_hex')
            secret = (bytes.fromhex(token_hex) if isinstance(token_hex, str)
                      else str(config['token']).encode('utf-8'))
            owner = int(config.get('owner_user_id') or config.get('ownerId') or 1)
            tenant = config.get('tenant_id', config.get('tenantId', 1))
            self._client = StorageV2Client(
                host, port, secret, owner_id=owner,
                tenant_id=None if tenant is None else int(tenant))
        else:
            from lib.storage.client import StorageClient
            self._client = StorageClient(host, port, str(config['token']))
        self._backend = backend
        self._port = port

    def start(self):
        return self._client

    def client(self, *, write: bool = False, cancellation=None):
        del write, cancellation
        return self._client

    def status(self) -> dict[str, object]:
        return {
            'ready': True,
            'state': 'ready',
            'backend': self._backend,
            'pid': None,
            'port': self._port,
            'restarting': False,
            'degraded': False,
            'restart_attempts': 0,
            'last_exit_code': None,
            'last_error': '',
        }

    def stop(self, timeout: float = 10.0) -> None:
        del timeout
        close = getattr(self._client, 'close', None)
        if callable(close):
            close()

    def close(self, timeout: float = 10.0) -> None:
        self.stop(timeout=timeout)


def _install_common_patches(case_input, monkeypatch):
    primary = str(case_input['model'])
    fallback = case_input.get('fallbackModel') or ''
    models = [primary] + ([fallback] if fallback and fallback != primary else [])
    reference._install_route(models)
    import lib as lib_module
    monkeypatch.setattr(lib_module, 'FALLBACK_MODEL', fallback)
    from lib.tasks_pkg.stream_handler import _budget
    monkeypatch.setattr(_budget, '_interruptible_sleep', lambda *args: None)
    monkeypatch.setattr(
        'lib.tasks_pkg.turn_retry.auto_turn_backoff_seconds', lambda _: 0)
    monkeypatch.setenv('TOFU_GATEWAY_OUTAGE_BUDGET_S', '0.001')
    from lib.tasks_pkg.executor import _resolver as resolver_module
    monkeypatch.setattr(
        resolver_module, 'resolver_for',
        lambda task, *a, **k: reference._ScriptedResolver(
            reference._scripted_handler(case_input.get('toolOutcomes') or {})))
    from lib.tasks_pkg import streaming_tool_executor
    monkeypatch.setattr(streaming_tool_executor, '_STREAMABLE_TOOLS', frozenset())
    from lib.tools import environment_capabilities as environment
    monkeypatch.setattr(environment, '_snapshot',
                        environment.EVERY_CAPABILITY_AVAILABLE)
    monkeypatch.setattr(environment, '_stale', False)
    monkeypatch.setattr(environment, 'probe_environment',
                        lambda environ, *, local_kernel: {})
    monkeypatch.delenv('TOFU_DISABLE_CONFIGURED_SLOTS', raising=False)
    from lib.model_routing import health as routing_health
    routing_health.reset_owner_health_registries()


def _message_to_post_row(msg: dict) -> dict:
    row: dict = {
        'role': msg['role'],
        'content': reference._text_content(msg.get('content')),
    }
    if msg.get('tool_calls'):
        row['tool_calls'] = [
            {
                'id': c['id'],
                'type': 'function',
                'function': {
                    'name': (c.get('function') or {}).get('name', ''),
                    'arguments': (c.get('function') or {}).get('arguments', '{}'),
                },
            }
            for c in msg['tool_calls']
        ]
    if msg.get('tool_call_id'):
        row['tool_call_id'] = msg['tool_call_id']
    return row


def _save_checkpoint_archive(client, *, owner: int, conv_id: str, task_id: str,
                             turn_id: str, attempt_id: str, archive_id: str,
                             post_messages: list[dict], content: str) -> dict:
    now_ms = int(time.time() * 1000)
    tool_rounds = sum(1 for m in post_messages if m.get('role') == 'tool')
    receipt = {
        'status': 'completed',
        'implementation': 'suspended_working_context',
        'trigger': 'checkpoint',
        'turnId': turn_id,
        'attemptId': attempt_id,
        'resumeWitness': {
            'version': 1,
            'turnId': turn_id,
            'toolRoundCount': tool_rounds,
            'executionDigest': _resume_execution_digest(content, ''),
        },
    }
    client.command('compaction_archive.create', {
        'archive_id': archive_id,
        'conversation_id': conv_id,
        'archive_scope': '',
        'user_id': owner,
        'messages': [],
        'summary': '',
        'trigger': 'checkpoint',
        'task_id': task_id,
        'created_at_ms': now_ms,
        'receipt': {
            'status': 'pending',
            'implementation': 'suspended_working_context',
            'trigger': 'checkpoint',
        },
    }, f'ckpt-create-{archive_id}')
    client.command('compaction_archive.update_summary', {
        'archive_id': archive_id,
        'archive_scope': '',
        'user_id': owner,
        'summary': '',
        'tokens_after': 0,
        'msgs_after': len(post_messages),
        'receipt': receipt,
        'post_messages': post_messages,
    }, f'ckpt-update-{archive_id}')
    readback = client.query('compaction_archive.get', {
        'conversation_id': conv_id,
        'user_id': owner,
        'archive_scope': '',
        'archive_id': archive_id,
        'include_messages': False,
        'include_post_messages': True,
    })
    return {
        'archiveId': archive_id,
        'turnId': turn_id,
        'attemptId': attempt_id,
        'resumeWitness': readback['archive']['receipt']['resumeWitness'],
    }


def _run_initial(storage_cfg: dict, data_root: Path, request_id: str,
                 case_input: dict, real_stdout) -> None:
    from pytest import MonkeyPatch
    from lib.storage import get_storage_client
    from lib.storage.service import install_runtime_for_test
    from lib.tasks_pkg.orchestrator import _root_agent_loop as root_loop
    from lib.tasks_pkg.orchestrator._config_resolution import resolve_and_seed_model_config
    from lib.tasks_pkg.orchestrator._round_state import RoundState
    from lib.tasks_pkg.orchestrator._tool_assembly_prep import assemble_round_tools
    from lib.conversation_sync.command_service import restore_accepted_attempt_config
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.manager._registry import _create_chat_task
    from lib.turn_lifecycle import get_turn
    from tests._seed import seed_conversation

    owner = int(storage_cfg.get('owner_user_id') or storage_cfg.get('ownerId') or 1)
    authority_id = str(storage_cfg.get('authority_id') or storage_cfg.get('serviceId')
                       or f"sqlite:{storage_cfg.get('host', '127.0.0.1')}:{storage_cfg['port']}")
    runtime = _ExternalStorageRuntime(storage_cfg)
    install_runtime_for_test(runtime)
    monkeypatch = MonkeyPatch()
    try:
        _install_common_patches(case_input, monkeypatch)
        primary = str(case_input['model'])
        fallback = case_input.get('fallbackModel') or ''
        conv_id = f'cv-proc-rec-{uuid.uuid4().hex[:10]}'
        user_prompt = str(case_input.get('user') or '')
        seed_conversation(conv_id, messages=[
            {'role': 'user', 'content': user_prompt, 'timestamp': 1},
            {'role': 'assistant', 'content': '', 'thinking': '',
             'toolRounds': [], 'timestamp': 2},
        ], title='process-recovery')
        schemas, documents = reference._tool_surface(case_input)
        client = get_storage_client(write=True)
        now_ms = int(time.time() * 1000)
        pair_cmd = f'proc-rec-{uuid.uuid4().hex}'
        turn_result = client.command('turn.create_pair', {
            'conversation_id': conv_id,
            'user_id': owner,
            'command_id': pair_cmd,
            'input_projection': {'content': user_prompt},
            'config': {
                'model': primary,
                'webSearchEnabled': False,
                'plugins': [],
                'disableModelFallback': not bool(fallback),
            },
            'now': now_ms,
        }, pair_cmd)
        turn_id = turn_result['attempt']['turnId']
        attempt_id = turn_result['attempt']['attemptId']
        config = restore_accepted_attempt_config(
            turn_result['turn'], turn_result['attempt'], user_id=owner)
        config.update({'model': primary, 'webSearchEnabled': False,
                       'plugins': [], 'tools': schemas,
                       'disableModelFallback': not bool(fallback)})
        principal = PrincipalContext.user(subject_id=f'user:{owner}', owner_user_id=owner)
        initial_task_id = f'py-proc-initial-{attempt_id}'
        client.command('turn.attempt.bind', {
            'attempt_id': attempt_id,
            'task_id': initial_task_id,
            'user_id': owner,
        }, f'py-bind-{attempt_id}')
        client.command('turn.attempt.start', {
            'attempt_id': attempt_id,
            'task_id': initial_task_id,
            'user_id': owner,
        }, f'py-start-{attempt_id}')
        task = _create_chat_task(
            conv_id, [{'role': 'user', 'content': user_prompt}],
            config, user_id=owner, principal=principal,
            prepared_task_id=initial_task_id)
        task['config']['autoTurnRetryMax'] = 1
        mcfg = resolve_and_seed_model_config(task['config'], task)
        tool_list, _ = assemble_round_tools(task['config'], task, mcfg)
        task['_toolContractDocumentsByName'] = documents
        task['config']['_toolContractDocumentsByName'] = documents
        state = RoundState(model=mcfg['model'], preset=mcfg['preset'],
                           thinking_enabled=bool(mcfg['thinking_enabled']))
        system_prompt = ('You are Tofu, a coding assistant running an engine '
                         'session parity case. Answer the user directly and '
                         'use the available tools when asked.')
        messages = [{'role': 'system', 'content': system_prompt},
                    {'role': 'user', 'content': user_prompt}]
        request = root_loop.RootLoopRequest(
            task=task, state=state, messages=messages, tool_list=tool_list,
            all_search_results_text=[], cfg=task['config'],
            tid=task['id'][:8], thinking_depth=mcfg['thinking_depth'],
            temperature=mcfg['temperature'], max_tokens=4096,
            response_format=None, project_path=None, project_enabled=False,
            search_enabled=False)

        rows, after, errors = reference._synthesise_script(case_input)
        crash_after = int(case_input['restartAfterRequest'])
        after[crash_after - 1] = 'crash'
        script_path = data_root / 'script_initial.jsonl'
        script_path.write_text(
            ''.join(_canonical(row) + '\n' for row in rows), encoding='utf-8')
        session = reference._CaseReplaySession(
            script_path, cwd=str(data_root), after_event=None,
            after=after, errors=errors)
        session.install(monkeypatch)

        try:
            root_loop.run_root_agent_loop(request)
        except reference.SimulatedCrash:
            pass
        else:
            raise RuntimeError('initial child finished without hitting crash barrier')

        # Flush event batcher so all committed events & deltas are durable before SIGKILL.
        reference._stop_event_workers()

        client = get_storage_client(write=True)
        frontier_body = session.requests[crash_after - 1]
        scrubbed = reference._scrub_context_injections(frontier_body.get('messages') or [])
        post_messages = [
            _message_to_post_row(m) for m in scrubbed
            if isinstance(m, dict) and m.get('role') != 'system'
        ]
        durable_turn = get_turn(conv_id, turn_id, user_id=owner)
        durable_content = (durable_turn.get('projection') or {}).get('content') or ''
        archive_id = f'py-ckpt-{attempt_id}'
        checkpoint_receipt = _save_checkpoint_archive(
            client, owner=owner, conv_id=conv_id, task_id=str(task['id']),
            turn_id=turn_id, attempt_id=attempt_id, archive_id=archive_id,
            post_messages=post_messages, content=durable_content)

        operations = reference._operation_ids(
            task, (durable_turn.get('projection') or {}).get('toolRounds') or [])
        requests_before = reference._project_requests(session.requests, operations)
        cut_step = case_input['requests'][crash_after - 1]
        cut_announced = [
            {'id': c['id'], 'name': c['name']}
            for c in (cut_step.get('calls') or [])
        ]
        handoff = {
            'conversationId': conv_id,
            'turnId': turn_id,
            'sourceAttemptId': attempt_id,
            'sourceTaskId': str(task['id']),
            'sourcePid': os.getpid(),
            'archiveId': archive_id,
            'consumedSteps': crash_after,
            'requestsBeforeCrash': requests_before,
            'cutAnnouncedCalls': cut_announced,
        }
        handoff_path = data_root / 'handoff.json'
        handoff_path.write_text(_canonical(handoff), encoding='utf-8')

        barrier = {
            'kind': 'fault_ready',
            'requestId': request_id,
            'storageAuthority': authority_id,
            'checkpoint': checkpoint_receipt,
        }
        real_stdout.write(_canonical(barrier) + '\n')
        real_stdout.flush()
        while True:
            signal.pause()
    finally:
        monkeypatch.undo()


def _run_resume(storage_cfg: dict, data_root: Path, request_id: str,
                case_input: dict) -> dict:
    from pytest import MonkeyPatch
    from lib.storage import get_storage_client
    from lib.storage.service import install_runtime_for_test
    from lib.tasks_pkg.orchestrator import _root_agent_loop as root_loop
    from lib.tasks_pkg.orchestrator._config_resolution import resolve_and_seed_model_config
    from lib.tasks_pkg.orchestrator._post_loop import finalize_after_loop
    from lib.tasks_pkg.orchestrator._round_state import RoundState
    from lib.tasks_pkg.orchestrator._tool_assembly_prep import assemble_round_tools
    from lib.conversation_sync.command_service import restore_accepted_attempt_config
    from lib.conversation_sync.dispatch_contract import (
        read_accepted_resume_lineage, read_resume_source_snapshot,
    )
    from lib.durable_worker import StorageWorkerJobStore, WorkerExecutionContext, WorkerJobClaim
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.event_log import read_events
    from lib.tasks_pkg.manager import create_task
    from lib.tasks_pkg.worker_binding import record_worker_entry
    from lib.turn_lifecycle import (
        dispatch_attempt_to_worker, get_attempt, get_turn, mark_task_started,
    )

    handoff = json.loads((data_root / 'handoff.json').read_text(encoding='utf-8'))
    owner = int(storage_cfg.get('owner_user_id') or storage_cfg.get('ownerId') or 1)
    authority_id = str(storage_cfg.get('authority_id') or storage_cfg.get('serviceId')
                       or f"sqlite:{storage_cfg.get('host', '127.0.0.1')}:{storage_cfg['port']}")

    # 1. Prove the initial process exited before retiring its Attempt.
    source_pid = int(handoff['sourcePid'])
    try:
        os.kill(source_pid, 0)
    except ProcessLookupError:
        pass
    else:
        raise RuntimeError(f'source process {source_pid} is still alive')

    runtime = _ExternalStorageRuntime(storage_cfg)
    install_runtime_for_test(runtime)
    monkeypatch = MonkeyPatch()
    try:
        _install_common_patches(case_input, monkeypatch)
        client = get_storage_client(write=True)
        conv_id = handoff['conversationId']
        turn_id = handoff['turnId']
        source_attempt_id = handoff['sourceAttemptId']
        source_task_id = handoff['sourceTaskId']
        archive_id = handoff['archiveId']
        consumed_steps = int(handoff['consumedSteps'])
        primary = str(case_input['model'])
        fallback = case_input.get('fallbackModel') or ''
        schemas, documents = reference._tool_surface(case_input)

        # 2. Retire dead source Attempt to interrupted and pin via turn.resume.plan.read.
        source_turn = get_turn(conv_id, turn_id, user_id=owner)
        source_events = read_events(source_task_id, raise_on_error=True) or []
        raw_log = client.query('event.list', {
            'task_id': source_task_id, 'after_sequence': 0, 'limit': 1000,
        }) or []
        next_seq = (max(int(r.get('sequence') or 0) for r in raw_log) + 1
                    if raw_log else 1)
        base_rev = int(source_turn['projectionRevision'])
        now_ms = int(time.time() * 1000)
        retire_ack = client.command('turn.event.record', {
            'attempt_id': source_attempt_id,
            'user_id': owner,
            'task_id': source_task_id,
            'terminal': True,
            'status': 'interrupted',
            'settlement': {
                'outcome': 'interrupted',
                'cause': 'server_restart',
                'evidence': 'system_recovery',
                'streamState': None,
                'providerFinishReason': 'interrupted',
                'error': None,
                'resumeOptions': [
                    {'operation': 'continue', 'anchor': {}},
                    {'operation': 'checkpoint_resume', 'anchor': {}},
                ],
            },
            'error': None,
            'event_type': 'terminal_settlement',
            'event_payload': {'updateKind': 'aborted', 'cause': 'server_restart'},
            'now': now_ms,
            'projection_patch': {
                'version': 1,
                'baseRevision': base_rev,
                'targetRevision': base_rev + 1,
                'operations': [{'op': 'set', 'path': [], 'value': source_turn['projection']}],
            },
            'task_event': {
                'task_id': source_task_id,
                'sequence': next_seq,
                'event': {
                    'type': 'aborted',
                    'reason': 'server_restart',
                    'taskId': source_task_id,
                    'attemptId': source_attempt_id,
                },
                'user_id': owner,
            },
        }, f'py-retire-{source_attempt_id}')
        if not retire_ack.get('applied'):
            raise RuntimeError(f'failed to retire dead source attempt: {retire_ack}')

        retired_turn = get_turn(conv_id, turn_id, user_id=owner)
        retired_rev = int(retired_turn['projectionRevision'])
        pinned = read_resume_source_snapshot(
            user_id=owner, conversation_id=conv_id, turn_id=turn_id,
            attempt_id=source_attempt_id, projection_revision=retired_rev)
        if isinstance(pinned, str):
            raise RuntimeError(f'turn.resume.plan.read refused source pin: {pinned}')

        # 3. Create accepted successor Attempt, dispatch & claim durable worker fence.
        created = client.command('turn.attempt.create', {
            'conversation_id': conv_id,
            'turn_id': turn_id,
            'user_id': owner,
            'command_id': f'restart-resume:{source_attempt_id}',
            'operation': 'continue',
            'dispatch_mode': 'conversation_executor',
            'expected_projection_revision': retired_rev,
            'config': {
                'model': primary,
                'webSearchEnabled': False,
                'plugins': [],
                'disableModelFallback': not bool(fallback),
            },
        }, f'restart-resume:{source_attempt_id}')
        succ_attempt = created['attempt']
        succ_attempt_id = succ_attempt['attemptId']
        succ_task_id = f'conversation-attempt:{succ_attempt_id}'
        principal = PrincipalContext.user(subject_id=f'user:{owner}', owner_user_id=owner)
        dispatch_attempt_to_worker(principal, succ_attempt_id)
        job_store = StorageWorkerJobStore()
        worker_id = f'py-resume-worker-{os.getpid()}'
        claimed_doc = job_store.claim_next(
            worker_id=worker_id, task_kinds=('conversation-attempt',),
            now_ms=int(time.time() * 1000), lease_ms=60_000)
        if not claimed_doc or claimed_doc.get('taskId') != succ_task_id:
            raise RuntimeError(f'worker claim mismatch: {claimed_doc}')
        claim = WorkerJobClaim.from_document(claimed_doc, expected_worker_id=worker_id)
        worker_context = WorkerExecutionContext(claim)
        started = mark_task_started(
            succ_attempt_id, succ_task_id, user_id=owner,
            worker_claim=worker_context.publication_claim(), worker_process=None)
        if not started or started.get('status') != 'running':
            raise RuntimeError(f'successor attempt start refused: {started}')

        # 4. Validate accepted lineage via real dispatch_contract + checkpoint readback.
        succ_turn = get_turn(conv_id, turn_id, user_id=owner)
        full_succ_attempt = get_attempt(
            succ_attempt_id, user_id=owner, include_execution_config=True)
        config = restore_accepted_attempt_config(
            succ_turn, full_succ_attempt, user_id=owner,
            accepted_config=full_succ_attempt.get('config'))
        config.update({
            'model': primary,
            'webSearchEnabled': False,
            'plugins': [],
            'tools': schemas,
            'disableModelFallback': not bool(fallback),
            '_projectDispatchWorkspaceTaskId': succ_task_id,
        })
        task = create_task(conv_id, [{'role': 'user', 'content': str(case_input.get('user') or '')}],
                           config, user_id=owner, principal=principal,
                           worker_context=worker_context)
        record_worker_entry(task, started)
        lineage = read_accepted_resume_lineage(task)
        if lineage.source_attempt_id != source_attempt_id:
            raise RuntimeError('accepted resume lineage disagrees with dead source attempt')

        archive_resp = client.query('compaction_archive.get', {
            'conversation_id': conv_id,
            'user_id': owner,
            'archive_scope': '',
            'archive_id': archive_id,
            'include_messages': False,
            'include_post_messages': True,
        })
        if (not isinstance(archive_resp, dict)
                or (archive_resp.get('archive') or {}).get('resultStatus') != 'completed'):
            raise RuntimeError('checkpoint archive is missing or incomplete')
        receipt = archive_resp['archive']['receipt']
        witness = receipt['resumeWitness']
        committed_content = (succ_turn.get('projection') or {}).get('content') or ''
        if witness.get('executionDigest') != _resume_execution_digest(committed_content, ''):
            raise RuntimeError('checkpoint executionDigest disagrees with durable projection')
        post_messages = archive_resp['postMessages']

        # 5. Continue real Python root agent loop from adopted checkpoint & durable presentation.
        task['config']['autoTurnRetryMax'] = 1
        task['content'] = committed_content
        mcfg = resolve_and_seed_model_config(task['config'], task)
        tool_list, _ = assemble_round_tools(task['config'], task, mcfg)
        task['_toolContractDocumentsByName'] = documents
        task['config']['_toolContractDocumentsByName'] = documents
        state = RoundState(model=mcfg['model'], preset=mcfg['preset'],
                           thinking_enabled=bool(mcfg['thinking_enabled']))
        system_prompt = ('You are Tofu, a coding assistant running an engine '
                         'session parity case. Answer the user directly and '
                         'use the available tools when asked.')
        messages = [{'role': 'system', 'content': system_prompt}, *post_messages]
        original_messages = [dict(m) for m in messages]
        request = root_loop.RootLoopRequest(
            task=task, state=state, messages=messages, tool_list=tool_list,
            all_search_results_text=[], cfg=task['config'],
            tid=task['id'][:8], thinking_depth=mcfg['thinking_depth'],
            temperature=mcfg['temperature'], max_tokens=4096,
            response_format=None, project_path=None, project_enabled=False,
            search_enabled=False)

        all_rows, after, errors = reference._synthesise_script(case_input)
        remaining_rows = all_rows[consumed_steps:]
        shifted_after = {k - consumed_steps: v for k, v in after.items() if k >= consumed_steps}
        shifted_errors = {k - consumed_steps: v for k, v in errors.items() if k >= consumed_steps}
        script_path = data_root / 'script_resume.jsonl'
        script_path.write_text(
            ''.join(_canonical(row) + '\n' for row in remaining_rows), encoding='utf-8')
        session = reference._CaseReplaySession(
            script_path, cwd=str(data_root), after_event=None,
            after=shifted_after, errors=shifted_errors)
        session.install(monkeypatch)

        loop_result = root_loop.run_root_agent_loop(request)
        finalize_after_loop(
            task, cfg=task['config'], tid=request.tid, model=state.model,
            preset=state.preset, thinking_depth=mcfg['thinking_depth'],
            thinking_enabled=state.thinking_enabled,
            temperature=mcfg['temperature'], max_tokens=4096,
            messages=messages, original_messages=original_messages,
            tool_list=tool_list, assistant_msg=state.assistant_msg,
            round_num=loop_result.last_round_num,
            accumulated_usage=state.accumulated_usage,
            api_rounds=state.api_rounds,
            last_finish_reason=state.last_finish_reason,
            last_usage=state.last_usage,
            last_stream_result=state.last_stream_result,
            tool_call_happened=state.tool_call_happened,
            all_search_results_text=[], project_path=None,
            project_enabled=False, loop_exit_reason=state.exit_reason,
            abort_detected_phase=state.abort_phase)
        reference._stop_event_workers()

        final_turn = get_turn(conv_id, turn_id, user_id=owner)
        durable_rounds = (final_turn.get('projection') or {}).get('toolRounds') or []
        succ_events_rows = read_events(succ_task_id, raise_on_error=True) or []
        operations = reference._operation_ids(task, durable_rounds)

        # Combine source + successor events matching the canonical boundary.
        src_types = [
            ev.get('type') for row in source_events
            for ev in (row.get('payload'),)
            if isinstance(ev, dict) and ev.get('type') in reference._EVENT_PART_TYPES
            and ev.get('type') != 'aborted'
        ]
        if not src_types or src_types[-1] != 'round_end':
            src_types.append('round_end')
        succ_types = [
            ev.get('type') for row in succ_events_rows
            for ev in (row.get('payload'),)
            if isinstance(ev, dict) and ev.get('type') in reference._EVENT_PART_TYPES
        ]
        all_types = src_types + succ_types

        # Project tools (durable settled rounds + announced-without-entry cut calls).
        _, _, succ_tools_part, fallbacks_part, _ = (
            dict(reference._project_parts(
                task, state, session.requests, True, durable_rounds, messages))[k]
            for k in ('outcome', 'requests', 'tools', 'fallbacks', 'events')
        )
        seen_ids = {t['id'] for t in succ_tools_part}
        tools = list(succ_tools_part)
        for cut in handoff.get('cutAnnouncedCalls') or []:
            if cut['id'] not in seen_ids:
                tools.append({
                    'id': cut['id'],
                    'name': cut['name'],
                    'effect': 'not_started',
                    'isError': True,
                    'result': '',
                })

        requests = (
            list(handoff.get('requestsBeforeCrash') or [])
            + reference._project_requests(session.requests, operations)
        )
        outcome = {
            'status': 'done',
            'content': task.get('content') or '',
            'finishReason': task.get('finishReason') or state.last_finish_reason,
            'errorKind': None,
        }
        parts = reference._parts([
            ('outcome', outcome),
            ('requests', requests),
            ('tools', tools),
            ('fallbacks', fallbacks_part),
            ('events', all_types),
        ])
        return {
            'id': request_id,
            'parts': parts,
            'recovery': {
                'storageAuthority': authority_id,
                'checkpoint': {
                    'archiveId': archive_id,
                    'turnId': turn_id,
                    'attemptId': source_attempt_id,
                    'resumeWitness': witness,
                },
            },
        }
    finally:
        reference._stop_event_workers()
        monkeypatch.undo()
        try:
            from lib.llm_dispatch import reset_dispatcher
            reset_dispatcher()
        except Exception:
            pass
        install_runtime_for_test(None)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--storage-config', type=Path, required=True)
    parser.add_argument('--data-root', type=Path, required=True)
    args = parser.parse_args(argv)

    real_stdout = sys.stdout
    sys.stdout = sys.stderr
    os.environ.setdefault('TOFU_DEPLOYMENT_MODE', 'personal')
    os.environ.setdefault('TOFU_PROCESS_ROLE', 'all')
    os.environ.setdefault('LLM_API_KEY', 'test-key-placeholder')
    os.environ.setdefault('LLM_API_KEYS', 'test-key-placeholder')
    os.environ.setdefault('TOFU_AUTH_MODE', 'open')

    raw_line = sys.stdin.readline().strip()
    if not raw_line:
        return 1
    request = json.loads(raw_line)
    request_id = request.get('id')
    storage_cfg = json.loads(args.storage_config.read_text(encoding='utf-8'))
    phase = (request.get('process') or {}).get('phase')
    try:
        if phase == 'initial':
            _run_initial(storage_cfg, args.data_root, request_id,
                         request['input'], real_stdout)
            return 1
        if phase == 'resume':
            answer = _run_resume(storage_cfg, args.data_root, request_id,
                                 request['input'])
            real_stdout.write(_canonical(answer) + '\n')
            real_stdout.flush()
            return 0
        answer = {'id': request_id, 'error': f'unknown process phase: {phase!r}'}
        real_stdout.write(_canonical(answer) + '\n')
        real_stdout.flush()
        return 1
    except Exception as exc:  # noqa: BLE001 - protocol boundary
        traceback.print_exc(file=sys.stderr)
        answer = {'id': request_id, 'error': f'{type(exc).__name__}: {exc}'}
        real_stdout.write(_canonical(answer) + '\n')
        real_stdout.flush()
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
